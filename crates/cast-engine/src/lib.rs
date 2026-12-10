//! Kalango Cast's recording engine: one recording at a time, from a screencast source (monitor, window or area)
//! and the sound (desktop, microphone) to a crash-safe fragmented MP4, on one media clock.
//!
//! Threads: the video capture thread (PipeWire `process` → GPU import/blit → hardware encode → MP4 sample), the
//! audio thread (PipeWire → Opus), and the mux thread (writes fragments, syncs them). The hot path does not
//! allocate per frame: encoder output, MP4 samples and packets reuse their buffers (a small pool cycles between the
//! encode and mux threads).
//!
//! The daemon (`kalango-castd`) serves it over JSON-RPC on a Unix socket ([`rpc`]); the CLI (`kalango-cast`) can
//! run it in-process.

pub mod bandwidth;
pub mod blur;
mod burned;
pub mod focus;
pub mod governor;
pub mod grants;
pub mod live;
pub mod live_encoder;
#[cfg(all(test, target_os = "linux", target_arch = "x86_64"))]
mod lockwatch;
mod mixdown;
pub mod privacy;
pub mod recorder;
pub mod replay;
pub mod rpc;
pub mod rtmp;
pub mod scene;
pub mod speech;
pub mod stats;

pub use recorder::{AudioChoice, RecordOptions, Recorder};
pub use stats::Status;

/// The process's resident memory now, KiB: all of it, and its anonymous part (heap, driver allocations) — the rest is
/// libraries mapped from files (the GPU driver's, shared and given back under pressure). None where /proc is not there.
pub fn resident_kib() -> Option<(u64, u64)> {
    let status = std::fs::read_to_string("/proc/self/status").ok()?;
    let field =
        |name: &str| status.lines().find_map(|l| l.strip_prefix(name)).and_then(|v| v.trim().trim_end_matches("kB").trim().parse::<u64>().ok());
    Some((field("VmRSS:")?, field("RssAnon:")?))
}

/// Gives the heap's free memory back to the system once a recording or a preview is over: what a recording freed (its
/// frame queues, the encoder's buffers, the mux's fragments, the segmentation's model) stays in the allocator's arenas
/// otherwise (glibc keeps up to 64 MiB per arena of the threads that ran), and the daemon sat at ~180 MiB idle. Says
/// the resident memory before and after (KiB) when `KALANGO_CASTD_TIMING` is set. Not on a hot path: once per end.
pub fn give_back_memory(what: &str) {
    // (the memory is read only when it is to be said: never a filesystem call otherwise, on a path that must not wait
    // for a disk)
    let timing = std::env::var_os("KALANGO_CASTD_TIMING").is_some();
    let before = if timing { resident_kib() } else { None };
    #[cfg(all(target_os = "linux", target_env = "gnu"))]
    // SAFETY: malloc_trim only walks glibc's own arenas under their locks; any thread may call it at any time.
    unsafe {
        libc::malloc_trim(0);
    }
    if timing {
        if let (Some((b, ba)), Some((a, aa))) = (before, resident_kib()) {
            eprintln!("castd memory after {what}: {b} KiB resident ({ba} anonymous) -> {a} KiB ({aa} anonymous)");
        }
    }
}

/// Counts the allocations each thread makes, for the tests that prove a hot path makes none per frame.
#[cfg(test)]
pub(crate) mod counting {
    use std::alloc::{GlobalAlloc, Layout, System};
    use std::cell::Cell;

    thread_local! {
        static COUNT: Cell<u64> = const { Cell::new(0) };
    }

    struct Counting;

    fn count() {
        // a thread being torn down may not reach its counter: not counted, never a panic in the allocator
        let _ = COUNT.try_with(|c| c.set(c.get() + 1));
    }

    // SAFETY: every call is passed on to the system allocator unchanged; counting touches only a thread-local Cell that
    // needs no allocation (const-initialised, no destructor).
    unsafe impl GlobalAlloc for Counting {
        unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
            count();
            // SAFETY: the caller's layout, as GlobalAlloc::alloc requires.
            unsafe { System.alloc(layout) }
        }
        unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
            count();
            // SAFETY: as above.
            unsafe { System.alloc_zeroed(layout) }
        }
        unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
            count();
            // SAFETY: ptr and layout come from this allocator (which is the system's), as GlobalAlloc::realloc requires.
            unsafe { System.realloc(ptr, layout, new_size) }
        }
        unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
            // SAFETY: ptr and layout come from this allocator, as GlobalAlloc::dealloc requires.
            unsafe { System.dealloc(ptr, layout) }
        }
    }

    #[global_allocator]
    static ALLOCATOR: Counting = Counting;

    /// The allocations this thread made so far.
    pub fn allocations() -> u64 {
        COUNT.with(Cell::get)
    }
}

#[cfg(test)]
mod memory_tests {
    /// What a recording freed goes back to the system: 64 MiB in small blocks (as frame queues and packets are), every
    /// 64th kept so the heap's top cannot shrink by itself; once freed, the free pages stay resident until
    /// [`give_back_memory`](super::give_back_memory), which hands them back.
    #[test]
    fn freed_heap_goes_back_to_the_system() {
        // (the resident size is the whole process's: the tests running at once free and give back memory of their own
        // meanwhile, so it is measured again, up to 5 times, until one measure is alone enough to tell)
        let mut last = String::new();
        for _ in 0..5 {
            match measure() {
                Ok(()) => return,
                Err(e) => last = e,
            }
        }
        panic!("{last}");
    }

    fn measure() -> Result<(), String> {
        let Some((_, start)) = super::resident_kib() else { return Ok(()) };
        let mut blocks: Vec<Vec<u8>> = (0..64 * 1024).map(|i| vec![(i % 251) as u8; 1024]).collect();
        let kept: Vec<Vec<u8>> = blocks.iter_mut().step_by(64).map(std::mem::take).collect();
        let (_, full) = super::resident_kib().unwrap();
        drop(blocks);
        let (_, freed) = super::resident_kib().unwrap();
        super::give_back_memory("a test");
        let (_, after) = super::resident_kib().unwrap();
        assert_eq!(kept.len(), 1024);
        if full <= start + 50 * 1024 {
            return Err(format!("the blocks were resident: {start} -> {full} KiB"));
        }
        if freed + 1024 <= full - 8 * 1024 {
            return Err(format!("freeing alone keeps them resident: {full} -> {freed} KiB"));
        }
        if after + 40 * 1024 >= freed {
            return Err(format!("given back: {freed} -> {after} KiB"));
        }
        Ok(())
    }
}
