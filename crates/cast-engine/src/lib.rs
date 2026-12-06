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

pub mod grants;
pub mod live;
#[cfg(all(test, target_os = "linux", target_arch = "x86_64"))]
mod lockwatch;
pub mod recorder;
pub mod replay;
pub mod rpc;
pub mod rtmp;
pub mod stats;

pub use recorder::{AudioChoice, RecordOptions, Recorder};
pub use stats::Status;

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
