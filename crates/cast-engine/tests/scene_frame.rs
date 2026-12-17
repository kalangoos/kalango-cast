//! The scene compositor's frame, on the GPU (skipped where there is none), with no screen at all: eight picture layers
//! of 1920 × 1080 over a 1920 × 1080 canvas. A steady frame allocates nothing on the compositor's thread, nor does a
//! frame of a transition (the house rule: no allocation per frame in the hot path), with one format or three (16:9,
//! 9:16, 1:1, each its own layout of the eight layers; `frame_cost` adds the GPU's time per frame). The same with the background
//! blur on: a program's test camera of 1920 × 1080 (a gst `videotestsrc` as a PipeWire node; skipped without gst or
//! PipeWire; never a real camera), its layer blurred, the person masks coming in. By hand
//! (`cargo test --release -p cast-engine --test scene_frame -- --ignored --nocapture`): what a frame costs the
//! compositor's thread in CPU, and the segmentation's pace and time.

use std::alloc::{GlobalAlloc, Layout, System};
use std::cell::Cell;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use cast_capture::video::{StreamFormat, VideoSink};
use cast_core::{Format, FormatPlaces, FormatSet, Rect, Source, VideoFrame};
use cast_encode::GlContext;
use cast_engine::scene::{Approved, BackgroundBlur, BlurStatus, Layer, LostSources, Scene, SceneCapture, SceneSink, Transition};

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

/// Frames as the compositor's thread lived them: (allocations, CPU ns) since the frame before, and the GPU's time for
/// the frame's draws (ns; 0 when not measured).
type Frames = Vec<(u64, u64, u64)>;
type Ticks = Arc<Mutex<Frames>>;

/// The compositor's side of the test: notes what each frame cost its thread (and, when `gpu`, the GPU), nothing else.
struct Probe {
    gl: GlContext,
    last: Option<(u64, u64)>,
    ticks: Ticks,
    /// GPU time stamps at the start of the tick being drawn, and of the tick before (start, end), read a tick late so
    /// nothing waits for the GPU.
    gpu: bool,
    began: Option<u32>,
    pending: Option<(u32, u32)>,
}

impl VideoSink for Probe {
    fn format(&mut self, _f: &StreamFormat) {}

    fn frame(&mut self, _frame: &VideoFrame, _received_ns: u64) -> Option<u64> {
        None
    }
}

impl SceneSink for Probe {
    fn gl(&mut self) -> Option<&mut GlContext> {
        Some(&mut self.gl)
    }

    fn tick_begins(&mut self) {
        if self.gpu {
            self.began = Some(self.gl.timestamp());
            // submitted now: the stamp is the tick's start, not whenever the driver sends its commands
            self.gl.flush();
        }
    }

    fn canvases(&mut self, _canvases: &[cast_core::TextureFrame], _now_ns: u64) {
        let gpu_ns = match (self.pending.take(), self.began.take()) {
            (last, Some(b)) => {
                let end = self.gl.timestamp();
                self.gl.flush();
                self.pending = Some((b, end));
                last.map_or(0, |(s, e)| {
                    let (s, e) = (self.gl.timestamp_ns(s), self.gl.timestamp_ns(e));
                    e.saturating_sub(s)
                })
            }
            _ => 0,
        };
        let (allocs, cpu) = (ALLOCS.with(Cell::get), thread_cpu_ns());
        if let Some((a, c)) = self.last {
            // room for every frame was made up front: the push itself allocates nothing
            self.ticks.lock().unwrap().push((allocs - a, cpu - c, gpu_ns));
        }
        self.last = Some((ALLOCS.with(Cell::get), thread_cpu_ns()));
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

/// The eight pictures, a little apart; in 9:16 and 1:1 each also has a place of its own (stacked down the canvas), so
/// every format draws all eight at a size of its own.
fn scene(pics: &[PathBuf], shift: u32) -> Scene {
    let layers = pics
        .iter()
        .enumerate()
        .map(|(i, p)| {
            let i = i as u32;
            let place = Rect { x: (i * 8 + shift) % 64, y: 0, width: 1920, height: 1080 };
            let places = FormatPlaces {
                vertical: Some(Rect { x: shift % 64, y: i * 240, width: 1080, height: 608 }.into()),
                square: Some(Rect { x: i * 8 + shift % 64, y: i * 135, width: 960, height: 540 }.into()),
            };
            Layer { opacity: 0.9, places, ..Layer::plain(Source::Image { path: p.clone() }, place) }
        })
        .collect();
    Scene { width: 1920, height: 1080, layers }
}

/// Runs the compositor at `fps` over the eight layers in `formats` (with the GPU's time measured when `gpu`): (the
/// steady frames, the frames of a fade to another arrangement of them). None where there is no GPU.
fn run(fps: u32, steady: usize, name: &str, formats: FormatSet, gpu: bool) -> Option<(Frames, Frames)> {
    let dir = std::env::temp_dir().join(format!("kalango-cast-scene-frame-{}-{name}", std::process::id()));
    let pics = pictures(&dir);
    let ticks: Ticks = Arc::new(Mutex::new(Vec::with_capacity(100_000)));
    let t2 = ticks.clone();
    let start = SceneCapture::start_formats(scene(&pics, 0), formats, None, Approved::default(), 0, fps, LostSources::default(), move |gl| {
        Ok(Box::new(Probe { gl, last: None, ticks: t2, gpu, began: None, pending: None }) as Box<dyn SceneSink>)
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

const ALL_FORMATS: FormatSet = 0b111;

#[test]
fn a_steady_frame_and_a_transitions_frame_allocate_nothing() {
    let Some((steady, fade)) = run(120, 240, "alloc", Format::Landscape.bit(), false) else { return };
    let allocs: Vec<u64> = steady.iter().map(|(a, _, _)| *a).collect();
    assert!(allocs.iter().all(|a| *a == 0), "allocations per steady frame: {allocs:?}");
    let allocs: Vec<u64> = fade.iter().map(|(a, _, _)| *a).collect();
    assert!(allocs.iter().all(|a| *a == 0), "allocations per frame of a fade: {allocs:?}");
}

/// The three formats at once (16:9, 9:16 and 1:1, each with its own layout of the eight layers): no allocation either.
#[test]
fn three_formats_a_frame_allocate_nothing() {
    let Some((steady, fade)) = run(120, 240, "alloc-formats", ALL_FORMATS, false) else { return };
    let allocs: Vec<u64> = steady.iter().map(|(a, _, _)| *a).collect();
    assert!(allocs.iter().all(|a| *a == 0), "allocations per steady frame of three formats: {allocs:?}");
    let allocs: Vec<u64> = fade.iter().map(|(a, _, _)| *a).collect();
    assert!(allocs.iter().all(|a| *a == 0), "allocations per frame of a fade in three formats: {allocs:?}");
}

/// What a frame costs with 1, 2 and 3 formats (8 layers of 1080p): the compositor thread's CPU and the GPU's time for
/// its draws, both as percentiles.
#[test]
#[ignore]
fn frame_cost() {
    let v = Format::Landscape.bit() | Format::Vertical.bit();
    for (formats, name) in [(Format::Landscape.bit(), "16:9"), (v, "16:9 + 9:16"), (ALL_FORMATS, "16:9 + 9:16 + 1:1")] {
        let Some((steady, fade)) = run(60, 1200, "cost", formats, true) else { return };
        for (what, t) in [("steady", &steady), ("fade", &fade)] {
            let n = t.len() as f64;
            let allocs: u64 = t.iter().map(|(a, _, _)| a).sum();
            let pct = |mut v: Vec<u64>| {
                v.sort_unstable();
                (v.iter().sum::<u64>() as f64 / n / 1e3, v[v.len() / 2] as f64 / 1e3, v[v.len() * 99 / 100] as f64 / 1e3)
            };
            let (avg, p50, p99) = pct(t.iter().map(|(_, c, _)| *c).collect());
            let (gavg, g50, g99) = pct(t.iter().map(|(_, _, g)| *g).collect());
            eprintln!(
                "{name}, 8 picture layers 1080p, {what}, {} frames: {:.2} allocations per frame, compositor CPU {avg:.1} µs avg, {p50:.1} µs p50, {p99:.1} µs p99; GPU {:.3} ms avg, {:.3} ms p50, {:.3} ms p99 per frame",
                t.len(),
                allocs as f64 / n,
                gavg / 1e3,
                g50 / 1e3,
                g99 / 1e3,
            );
        }
    }
}

/// A program's camera for the tests: a gst `videotestsrc` as a PipeWire Video/Source node that says it is a camera
/// (never a real camera: nothing of a device is opened), stopped when dropped.
struct TestCamera {
    child: Child,
    node: String,
    serial: u64,
}

impl Drop for TestCamera {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// A `w` × `h` test camera at 30 frames a second, once PipeWire lists it; None where gst's `pipewiresink` or PipeWire
/// is missing.
fn test_camera(w: u32, h: u32, name: &str) -> Option<TestCamera> {
    let have = Command::new("gst-inspect-1.0").arg("pipewiresink").stdout(Stdio::null()).stderr(Stdio::null()).status();
    if !have.is_ok_and(|s| s.success()) {
        eprintln!("no gst pipewiresink here: skipped");
        return None;
    }
    let node = format!("{name}-{}", std::process::id());
    let child = Command::new("gst-launch-1.0")
        .args(["-q", "videotestsrc", "is-live=true", "pattern=smpte", "!"])
        .arg(format!("video/x-raw,format=BGRx,width={w},height={h},framerate=30/1"))
        .args(["!", "pipewiresink", "mode=provide"])
        .arg(format!("client-name={node}"))
        .arg(format!("stream-properties=p,node.name={node},media.class=Video/Source,media.role=Camera"))
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .ok()?;
    let mut cam = TestCamera { child, node, serial: 0 };
    let t = Instant::now();
    while t.elapsed() < Duration::from_secs(10) {
        // the registry only: no node is opened to be listed
        if let Some(c) = cast_capture::cameras::list().ok()?.into_iter().find(|c| c.node == cam.node) {
            assert!(c.program, "a gst node is a program's camera");
            cam.serial = c.serial;
            return Some(cam);
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    eprintln!("the test camera never showed in PipeWire: skipped");
    None
}

/// `layers` layers of the test camera over a 1920 × 1080 canvas (each a little apart), their background blurred when
/// `blur`.
fn camera_scene(cam: &TestCamera, layers: usize, blur: bool) -> Scene {
    let layers = (0..layers)
        .map(|i| Layer {
            opacity: 0.9,
            background_blur: blur.then_some(BackgroundBlur { on: true, strength: 0.6 }),
            ..Layer::plain(Source::Camera { node: cam.node.clone() }, Rect { x: (i as u32 * 8) % 64, y: 0, width: 1920, height: 1080 })
        })
        .collect();
    Scene { width: 1920, height: 1080, layers }
}

/// Runs the compositor at `fps` over `layers` layers of a 1080p test camera (blurred when `blur`): the steady frames
/// (after the first person masks came, when blurred) and how the segmentation went. None where there is no GPU or no
/// test camera.
fn run_camera(fps: u32, steady: usize, layers: usize, blur: bool) -> Option<(Frames, Vec<BlurStatus>)> {
    let cam = test_camera(1920, 1080, "kalango-test-blur")?;
    let ticks: Ticks = Arc::new(Mutex::new(Vec::with_capacity(100_000)));
    let t2 = ticks.clone();
    let approved = Approved { windows: vec![], cameras: vec![(cam.node.clone(), cam.serial)] };
    let start = SceneCapture::start(camera_scene(&cam, layers, blur), None, approved, 0, fps, LostSources::default(), move |gl| {
        Ok(Box::new(Probe { gl, last: None, ticks: t2, gpu: false, began: None, pending: None }) as Box<dyn SceneSink>)
    });
    let mut capture = match start {
        Ok(c) => c,
        Err(e) => {
            eprintln!("no GPU or no camera capture here ({e}): skipped");
            return None;
        }
    };
    let t = Instant::now();
    // the masks are coming (the model loaded, the capture feeds it): what comes after is the steady state
    while blur && capture.blur_status().first().is_none_or(|b| b.stats.masks < 10) {
        assert!(t.elapsed() < Duration::from_secs(60), "no person masks came: {:?}", capture.blur_status());
        std::thread::sleep(Duration::from_millis(10));
    }
    let from = ticks.lock().unwrap().len() + 30;
    while ticks.lock().unwrap().len() < from + steady {
        assert!(t.elapsed() < Duration::from_secs(120), "the compositor drew {} frames", ticks.lock().unwrap().len());
        std::thread::sleep(Duration::from_millis(5));
    }
    let frames: Frames = ticks.lock().unwrap()[from..from + steady].to_vec();
    let status = capture.blur_status();
    capture.stop();
    drop(cam);
    Some((frames, status))
}

#[test]
fn a_blurred_cameras_steady_frame_allocates_nothing() {
    let Some((steady, status)) = run_camera(60, 180, 1, true) else { return };
    let allocs: Vec<u64> = steady.iter().map(|(a, _, _)| *a).collect();
    assert!(allocs.iter().all(|a| *a == 0), "allocations per steady frame with the blur on: {allocs:?}");
    // one source, one segmentation, at its pace
    assert_eq!(status.len(), 1, "{status:?}");
    let st = status[0].stats;
    assert!(st.masks >= 10 && st.mask_ms > 0.0 && st.masks_per_s <= 31.0, "{st:?}");
}

#[test]
#[ignore]
fn blur_frame_cost() {
    for (layers, blur) in [(1, false), (1, true), (8, false), (8, true), (1, false), (1, true), (8, false), (8, true)] {
        let Some((t, status)) = run_camera(120, 1200, layers, blur) else { return };
        let n = t.len() as f64;
        let allocs: u64 = t.iter().map(|(a, _, _)| a).sum();
        let mut cpu: Vec<u64> = t.iter().map(|(_, c, _)| *c).collect();
        cpu.sort_unstable();
        let avg = cpu.iter().sum::<u64>() as f64 / n / 1e3;
        let p50 = cpu[cpu.len() / 2] as f64 / 1e3;
        let p99 = cpu[cpu.len() * 99 / 100] as f64 / 1e3;
        eprintln!(
            "{layers} camera layer(s) 1080p, blur {}, {} frames: {:.2} allocations per frame, compositor CPU {avg:.1} µs avg, {p50:.1} µs p50, {p99:.1} µs p99; segmentation {:?}",
            if blur { "on" } else { "off" },
            t.len(),
            allocs as f64 / n,
            status.iter().map(|b| b.stats).collect::<Vec<_>>(),
        );
    }
}
