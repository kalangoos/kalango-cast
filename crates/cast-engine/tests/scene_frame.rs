//! The scene compositor's frame, on the GPU (skipped where there is none), with no screen at all: eight picture layers
//! of 1920 × 1080 over a 1920 × 1080 canvas. A steady frame allocates nothing on the compositor's thread, nor does a
//! frame of a transition (the house rule: no allocation per frame in the hot path). By hand
//! (`cargo test --release -p cast-engine --test scene_frame -- --ignored --nocapture`): what a frame costs the
//! compositor's thread in CPU.

use std::alloc::{GlobalAlloc, Layout, System};
use std::cell::Cell;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use cast_capture::video::{StreamFormat, VideoSink};
use cast_core::{Rect, Source, VideoFrame};
use cast_encode::GlContext;
use cast_engine::scene::{Approved, Layer, LostSources, Scene, SceneCapture, SceneSink, Transition};

/// Counts the allocations each thread makes (the compositor's are read from its own sink, on its thread).
struct Counting;

thread_local! {
    static ALLOCS: Cell<u64> = const { Cell::new(0) };
}

fn counted() {
    let _ = ALLOCS.try_with(|n| n.set(n.get() + 1));
}

// SAFETY: every call is forwarded as it came to the system allocator, which keeps the `GlobalAlloc` contract; counting
// touches a thread-local `Cell` only (no allocation, no lock).
unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        counted();
        // SAFETY: the caller's layout, as `GlobalAlloc::alloc` requires.
        unsafe { System.alloc(layout) }
    }

    unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
        counted();
        // SAFETY: as above.
        unsafe { System.alloc_zeroed(layout) }
    }

    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        counted();
        // SAFETY: `ptr` came from this allocator (the system's) with `layout`, as the caller guarantees.
        unsafe { System.realloc(ptr, layout, new_size) }
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        // SAFETY: as above.
        unsafe { System.dealloc(ptr, layout) }
    }
}

#[global_allocator]
static ALLOCATOR: Counting = Counting;

/// The CPU time this thread has used, ns.
fn thread_cpu_ns() -> u64 {
    let mut ts = libc::timespec { tv_sec: 0, tv_nsec: 0 };
    // SAFETY: `ts` is a valid timespec for the call to fill; the clock id is a constant the kernel knows.
    unsafe { libc::clock_gettime(libc::CLOCK_THREAD_CPUTIME_ID, &mut ts) };
    ts.tv_sec as u64 * 1_000_000_000 + ts.tv_nsec as u64
}

/// Frames as the compositor's thread lived them: (allocations, CPU ns) since the frame before.
type Frames = Vec<(u64, u64)>;
type Ticks = Arc<Mutex<Frames>>;

/// The compositor's side of the test: notes what each frame cost its thread, nothing else.
struct Probe {
    gl: GlContext,
    last: Option<(u64, u64)>,
    ticks: Ticks,
}

impl VideoSink for Probe {
    fn format(&mut self, _f: &StreamFormat) {}

    fn frame(&mut self, _frame: &VideoFrame, _received_ns: u64) {
        let (allocs, cpu) = (ALLOCS.with(Cell::get), thread_cpu_ns());
        if let Some((a, c)) = self.last {
            // room for every frame was made up front: the push itself allocates nothing
            self.ticks.lock().unwrap().push((allocs - a, cpu - c));
        }
        self.last = Some((ALLOCS.with(Cell::get), thread_cpu_ns()));
    }
}

impl SceneSink for Probe {
    fn gl(&mut self) -> Option<&mut GlContext> {
        Some(&mut self.gl)
    }
}

/// Eight pictures of 1920 × 1080 in a folder of their own (owned by us, 0600, as the engine wants them).
fn pictures(dir: &Path) -> Vec<PathBuf> {
    let _ = std::fs::remove_dir_all(dir);
    std::fs::create_dir_all(dir).unwrap();
    (0..8u8)
        .map(|i| {
            let p = dir.join(format!("p{i}.kci"));
            let rgba = [i * 30, 255 - i * 30, 128, 200].repeat(1920 * 1080);
            std::fs::write(&p, cast_core::picture::encode(1920, 1080, &rgba)).unwrap();
            std::fs::set_permissions(&p, std::os::unix::fs::PermissionsExt::from_mode(0o600)).unwrap();
            p
        })
        .collect()
}

fn scene(pics: &[PathBuf], shift: u32) -> Scene {
    let layers = pics
        .iter()
        .enumerate()
        .map(|(i, p)| {
            let place = Rect { x: (i as u32 * 8 + shift) % 64, y: 0, width: 1920, height: 1080 };
            Layer { opacity: 0.9, ..Layer::plain(Source::Image { path: p.clone() }, place) }
        })
        .collect();
    Scene { width: 1920, height: 1080, layers }
}

/// Runs the compositor at `fps` over the eight layers: (the steady frames, the frames of a fade to another
/// arrangement of them). None where there is no GPU.
fn run(fps: u32, steady: usize, name: &str) -> Option<(Frames, Frames)> {
    let dir = std::env::temp_dir().join(format!("kalango-cast-scene-frame-{}-{name}", std::process::id()));
    let pics = pictures(&dir);
    let ticks: Ticks = Arc::new(Mutex::new(Vec::with_capacity(100_000)));
    let t2 = ticks.clone();
    let start = SceneCapture::start(scene(&pics, 0), None, Approved::default(), 0, fps, LostSources::default(), move |gl| {
        Ok(Box::new(Probe { gl, last: None, ticks: t2 }) as Box<dyn SceneSink>)
    });
    let mut capture = match start {
        Ok(c) => c,
        Err(e) => {
            eprintln!("no GPU here ({e}): skipped");
            let _ = std::fs::remove_dir_all(&dir);
            return None;
        }
    };
    let wait_for = |n: usize| {
        let t = Instant::now();
        while ticks.lock().unwrap().len() < n && t.elapsed() < Duration::from_secs(60) {
            std::thread::sleep(Duration::from_millis(5));
        }
        assert!(ticks.lock().unwrap().len() >= n, "the compositor drew {n} frames");
    };
    // the pictures are uploaded on the first frames: what comes after them is the steady state
    let warm = 30;
    wait_for(warm + steady);
    let steady_ticks: Frames = ticks.lock().unwrap()[warm..warm + steady].to_vec();
    // a fade of a second to the same pictures placed elsewhere: the frames while it runs
    let before = ticks.lock().unwrap().len();
    capture.switch(&scene(&pics, 4), Transition::Fade { ms: 1000 }).unwrap();
    let during = (fps as usize * 3 / 4).max(2);
    wait_for(before + during);
    let fade_ticks: Frames = ticks.lock().unwrap()[before + 1..before + during].to_vec();
    capture.stop();
    std::fs::remove_dir_all(&dir).unwrap();
    Some((steady_ticks, fade_ticks))
}

#[test]
fn a_steady_frame_and_a_transitions_frame_allocate_nothing() {
    let Some((steady, fade)) = run(120, 240, "alloc") else { return };
    let allocs: Vec<u64> = steady.iter().map(|(a, _)| *a).collect();
    assert!(allocs.iter().all(|a| *a == 0), "allocations per steady frame: {allocs:?}");
    let allocs: Vec<u64> = fade.iter().map(|(a, _)| *a).collect();
    assert!(allocs.iter().all(|a| *a == 0), "allocations per frame of a fade: {allocs:?}");
}

#[test]
#[ignore]
fn frame_cost() {
    let Some((steady, fade)) = run(240, 2400, "cost") else { return };
    for (what, t) in [("steady", &steady), ("fade", &fade)] {
        let n = t.len() as f64;
        let allocs: u64 = t.iter().map(|(a, _)| a).sum();
        let mut cpu: Vec<u64> = t.iter().map(|(_, c)| *c).collect();
        cpu.sort_unstable();
        let avg = cpu.iter().sum::<u64>() as f64 / n / 1e3;
        let p50 = cpu[cpu.len() / 2] as f64 / 1e3;
        let p99 = cpu[cpu.len() * 99 / 100] as f64 / 1e3;
        eprintln!(
            "8 picture layers 1080p, {what}, {} frames: {:.2} allocations per frame, compositor CPU {avg:.1} µs avg, {p50:.1} µs p50, {p99:.1} µs p99 per frame",
            t.len(),
            allocs as f64 / n,
        );
    }
}
