//! Scenes: a recording of several sources at once, composed on the GPU. Each source has its own capture thread with a
//! GL context that shares textures with the compositor's: it copies its newest frame into one of three textures of its
//! own and marks it with a fence. The compositor, at the recording's frame rate and in the context the encoder works
//! in, waits for those fences on the GPU, draws every layer onto the canvas (placed, cropped, with an opacity; bottom
//! to top) and hands the canvas to the encoder as a frame. No frame goes through the CPU.

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{mpsc, Arc, Mutex, MutexGuard};
use std::thread::JoinHandle;
use std::time::Duration;

use cast_capture::video::{StreamFormat, VideoCapture, VideoSink};
use cast_capture::ScreenCast;
use cast_core::clock::monotonic_ns;
use cast_core::{fourcc, tr, trf, Rect, Source, TextureFrame, VideoFrame};
use cast_encode::{Fence, GlContext, ShareRoot};
use serde::{Deserialize, Serialize};

/// At most this many layers in a scene (each is a capture of its own).
pub const MAX_LAYERS: usize = 8;

/// One source of a scene and where it goes.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Layer {
    pub source: Source,
    /// Where it goes on the canvas (stretched to it; it may stick out: the canvas cuts it).
    pub place: Rect,
    /// The part of the source it shows (the whole when none).
    #[serde(default)]
    pub crop: Option<Rect>,
    /// 0 (invisible) to 1 (opaque).
    #[serde(default = "opaque")]
    pub opacity: f32,
}

fn opaque() -> f32 {
    1.0
}

/// What a recording shows when it is more than one source: a canvas of the recording's size and its layers.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Scene {
    pub width: u32,
    pub height: u32,
    /// Bottom to top.
    pub layers: Vec<Layer>,
}

impl Scene {
    /// Refuses a scene the compositor cannot draw (sizes, counts, opacities), with a reason for people.
    pub fn check(&self) -> Result<(), String> {
        if !(16..=7680).contains(&self.width) || !(16..=4320).contains(&self.height) || self.width % 2 != 0 || self.height % 2 != 0 {
            return Err(tr("The scene's size must be even, from 16 × 16 to 7680 × 4320").into());
        }
        if self.layers.is_empty() || self.layers.len() > MAX_LAYERS {
            return Err(trf("A scene has from 1 to {n} layers", &[("n", MAX_LAYERS.to_string())]));
        }
        for l in &self.layers {
            let p = l.place;
            if p.width == 0 || p.height == 0 || p.width > 4 * self.width || p.height > 4 * self.height || p.x >= self.width || p.y >= self.height {
                return Err(tr("A layer's place must be on the canvas and not empty").into());
            }
            if l.crop.is_some_and(|c| c.width == 0 || c.height == 0) {
                return Err(tr("A layer's crop must not be empty").into());
            }
            if !(0.0..=1.0).contains(&l.opacity) {
                return Err(tr("A layer's opacity goes from 0 to 1").into());
            }
        }
        Ok(())
    }
}

/// What the compositor draws into: the encoder's side of a scene (the recording's video state). Runs on the
/// compositor's thread.
pub trait SceneSink: VideoSink {
    /// The GL context the canvas is drawn in (the encoder's, once it is open), current on this thread.
    fn gl(&mut self) -> Option<&mut GlContext>;
}

/// A texture of one layer, in the share group.
#[derive(Clone, Copy, Debug)]
struct Buf {
    tex: u32,
    width: u32,
    height: u32,
}

/// One layer's three textures: the one its capture writes, the newest one ready (`front`), and the one the
/// compositor draws from (`reading`). A texture the compositor stopped reading carries a fence its capture waits on
/// before writing it again (the compositor's draw may still be running on the GPU).
#[derive(Default)]
struct LayerShared {
    bufs: [Option<Buf>; 3],
    front: Option<usize>,
    /// The fence of the newest frame, for the compositor to wait on before drawing it.
    ready: Option<Fence>,
    reading: Option<usize>,
    released: [Option<Fence>; 3],
    frames: u64,
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

/// The capture thread's side of a layer: each frame copied into a texture of the share group.
struct LayerSink {
    gl: GlContext,
    shared: Arc<Mutex<LayerShared>>,
    /// The layer's capture hands DMA-BUF frames (no copy through memory).
    dmabuf: Arc<AtomicBool>,
}

impl VideoSink for LayerSink {
    fn format(&mut self, f: &StreamFormat) {
        if f.modifier.is_some() {
            self.dmabuf.store(true, Ordering::Relaxed);
        }
        // new buffers: the old fds are gone
        self.gl.forget_imports();
    }

    fn frame(&mut self, frame: &VideoFrame, _received_ns: u64) {
        let (src, w, h) = match self.gl.frame_texture(frame) {
            Ok(t) => t,
            Err(e) => {
                eprintln!("{}: {e}", tr("scene layer"));
                return;
            }
        };
        // a texture neither ready nor being drawn (one of the three always is)
        let (idx, wait, old) = {
            let mut s = lock(&self.shared);
            let Some(idx) = (0..3).find(|i| Some(*i) != s.front && Some(*i) != s.reading) else { return };
            let wait = s.released[idx].take();
            let old = s.bufs[idx].filter(|b| b.width != w || b.height != h);
            if s.bufs[idx].is_none() || old.is_some() {
                s.bufs[idx] = None;
            }
            (idx, wait, old)
        };
        if let Some(f) = wait {
            self.gl.wait(f);
        }
        if let Some(b) = old {
            self.gl.delete_texture(b.tex);
        }
        let buf = {
            let s = lock(&self.shared);
            s.bufs[idx]
        }
        .unwrap_or_else(|| Buf { tex: self.gl.create_texture(w, h), width: w, height: h });
        if let Err(e) = self.gl.blit(src, w, h, None, buf.tex, w, h) {
            eprintln!("{}: {e}", tr("scene layer"));
            return;
        }
        let fence = self.gl.fence();
        let stale = {
            let mut s = lock(&self.shared);
            s.bufs[idx] = Some(buf);
            s.front = Some(idx);
            s.frames += 1;
            s.ready.replace(fence)
        };
        // a frame the compositor never drew: its fence goes unwaited
        if let Some(f) = stale {
            self.gl.drop_fence(f);
        }
    }

    fn failed(&mut self, why: &str) {
        eprintln!("{}: {why}", tr("scene layer"));
    }
}

/// A scene's capture: a capture per layer and the compositor that draws them for the encoder.
pub struct SceneCapture {
    layers: Vec<(VideoCapture, cast_capture::Stream)>,
    stop: Arc<AtomicBool>,
    compositor: Option<JoinHandle<()>>,
    dmabuf: Arc<AtomicBool>,
    /// Canvases handed to the encoder.
    pub frames: Arc<AtomicU64>,
}

impl SceneCapture {
    /// Starts the compositor (its context; `make_sink` builds the encoder's side on its thread with it), then a
    /// capture of every layer's source through `cast` (with the cursor when `cursor` says so), drawn at `fps`.
    pub fn start<F>(scene: Scene, cast: &ScreenCast, cursor: u32, fps: u32, make_sink: F) -> Result<SceneCapture, String>
    where
        F: FnOnce(GlContext) -> Result<Box<dyn SceneSink>, String> + Send + 'static,
    {
        scene.check()?;
        let stop = Arc::new(AtomicBool::new(false));
        let frames = Arc::new(AtomicU64::new(0));
        let shared: Vec<Arc<Mutex<LayerShared>>> = scene.layers.iter().map(|_| Arc::new(Mutex::new(LayerShared::default()))).collect();
        let (root_tx, root_rx) = mpsc::channel::<Result<(ShareRoot, String), String>>();
        let compositor = {
            let (stop, frames, shared, scene) = (stop.clone(), frames.clone(), shared.clone(), scene.clone());
            std::thread::Builder::new()
                .name("cast-scene".into())
                .spawn(move || {
                    let gl = match GlContext::new(None) {
                        Ok(g) => g,
                        Err(e) => {
                            let _ = root_tx.send(Err(format!("{}: {e}", tr("The scene needs the GPU's OpenGL context"))));
                            return;
                        }
                    };
                    let _ = root_tx.send(Ok((gl.share_root(), gl.render_node.clone())));
                    let mut sink = match make_sink(gl) {
                        Ok(s) => s,
                        Err(e) => {
                            eprintln!("{}: {e}", tr("scene"));
                            return;
                        }
                    };
                    compose(&scene, &shared, &mut *sink, fps, &stop, &frames);
                })
                .map_err(|e| e.to_string())?
        };
        let (root, node) = match root_rx.recv_timeout(Duration::from_secs(10)) {
            Ok(Ok(r)) => r,
            Ok(Err(e)) => {
                let _ = compositor.join();
                return Err(e);
            }
            Err(_) => {
                stop.store(true, Ordering::Release);
                return Err(tr("The scene's compositor did not start").into());
            }
        };
        let dmabuf = Arc::new(AtomicBool::new(false));
        let mut out = SceneCapture { layers: Vec::new(), stop, compositor: Some(compositor), dmabuf: dmabuf.clone(), frames };
        for (layer, sh) in scene.layers.iter().zip(&shared) {
            let stream = match &layer.source {
                Source::Monitor { connector } | Source::Area { connector, .. } => cast.record_monitor(connector, cursor),
                Source::Window { id } => cast.record_window(*id, cursor),
            };
            let stream = match stream {
                Ok(s) => s,
                Err(e) => {
                    out.stop();
                    return Err(e.0);
                }
            };
            let (sh, node, dmabuf) = (sh.clone(), node.clone(), dmabuf.clone());
            let started = VideoCapture::start(stream.node_id, move || {
                let gl = GlContext::new_shared(root, node).map_err(|e| e.0)?;
                let mut modifiers = gl.dmabuf_modifiers(fourcc::XRGB8888);
                modifiers.dedup();
                Ok((Box::new(LayerSink { gl, shared: sh, dmabuf }) as Box<dyn VideoSink>, modifiers))
            });
            match started {
                Ok(v) => out.layers.push((v, stream)),
                Err(e) => {
                    stream.stop();
                    out.stop();
                    return Err(e.0);
                }
            }
        }
        Ok(out)
    }

    /// Whether a layer's capture hands DMA-BUF frames.
    pub fn dmabuf(&self) -> bool {
        self.dmabuf.load(Ordering::Relaxed)
    }

    /// Stops the captures (their contexts go first: they share the compositor's), then the compositor. Safe to repeat.
    pub fn stop(&mut self) {
        for (v, stream) in self.layers.drain(..) {
            let _ = v.stop();
            stream.stop();
        }
        self.stop.store(true, Ordering::Release);
        if let Some(c) = self.compositor.take() {
            let _ = c.join();
        }
    }
}

impl Drop for SceneCapture {
    fn drop(&mut self) {
        self.stop();
    }
}

/// The compositor's loop: the encoder's side learns the canvas's format, then gets a canvas every frame until `stop`.
fn compose(scene: &Scene, shared: &[Arc<Mutex<LayerShared>>], sink: &mut dyn SceneSink, fps: u32, stop: &AtomicBool, frames: &AtomicU64) {
    let (w, h) = (scene.width, scene.height);
    sink.format(&StreamFormat { width: w, height: h, fourcc: fourcc::XRGB8888, modifier: None });
    let step = 1_000_000_000 / u64::from(fps.clamp(1, 240));
    let mut canvas: Option<u32> = None;
    let mut next = monotonic_ns();
    while !stop.load(Ordering::Acquire) {
        let now = monotonic_ns();
        if now < next {
            std::thread::sleep(Duration::from_nanos((next - now).min(step)));
            continue;
        }
        // a late tick goes on from now (no burst of frames to catch up)
        next = (next + step).max(now.saturating_sub(step) + step);
        let Some(gl) = sink.gl() else {
            sink.failed(tr("The scene has no GPU context"));
            return;
        };
        let tex = *canvas.get_or_insert_with(|| gl.create_texture(w, h));
        if let Err(e) = gl.clear(tex, w, h, [0.0, 0.0, 0.0, 1.0]) {
            sink.failed(&e.0);
            return;
        }
        let mut released = Vec::new();
        for (layer, sh) in scene.layers.iter().zip(shared) {
            let (buf, ready, prev) = {
                let mut s = lock(sh);
                let ready = s.ready.take();
                let front = s.front;
                let prev = if front != s.reading { std::mem::replace(&mut s.reading, front) } else { None };
                (s.reading.and_then(|i| s.bufs[i]), ready, prev)
            };
            if let Some(f) = ready {
                gl.wait(f);
            }
            if let Some(p) = prev {
                released.push((sh, p));
            }
            if let Some(b) = buf {
                if let Err(e) = gl.draw_layer(b.tex, b.width, b.height, layer.crop, tex, w, h, layer.place, layer.opacity) {
                    eprintln!("{}: {e}", tr("scene"));
                }
            }
        }
        // what the draws read is free once they ran: each texture let go carries a fence for its capture
        for (sh, p) in released {
            let f = gl.fence();
            let old = lock(sh).released[p].replace(f);
            if let Some(o) = old {
                gl.drop_fence(o);
            }
        }
        sink.frame(&VideoFrame::Texture(TextureFrame { id: tex, width: w, height: h }), now);
        frames.fetch_add(1, Ordering::Relaxed);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn layer(x: u32, y: u32, w: u32, h: u32) -> Layer {
        Layer { source: Source::Monitor { connector: "DP-1".into() }, place: Rect { x, y, width: w, height: h }, crop: None, opacity: 1.0 }
    }

    #[test]
    fn a_scene_is_checked_before_anything_starts() {
        let ok = Scene { width: 1920, height: 1080, layers: vec![layer(0, 0, 1920, 1080), layer(1440, 760, 400, 300)] };
        assert!(ok.check().is_ok());
        for (bad, why) in [
            (Scene { width: 1921, ..ok.clone() }, "odd width"),
            (Scene { width: 8, ..ok.clone() }, "too small"),
            (Scene { width: 9000, ..ok.clone() }, "too big"),
            (Scene { layers: vec![], ..ok.clone() }, "no layer"),
            (Scene { layers: vec![layer(0, 0, 10, 10); MAX_LAYERS + 1], ..ok.clone() }, "too many layers"),
            (Scene { layers: vec![layer(0, 0, 0, 10)], ..ok.clone() }, "empty place"),
            (Scene { layers: vec![layer(1920, 0, 10, 10)], ..ok.clone() }, "off the canvas"),
            (Scene { layers: vec![Layer { opacity: 1.5, ..layer(0, 0, 10, 10) }], ..ok.clone() }, "opacity over 1"),
            (Scene { layers: vec![Layer { opacity: f32::NAN, ..layer(0, 0, 10, 10) }], ..ok.clone() }, "opacity not a number"),
            (
                Scene { layers: vec![Layer { crop: Some(Rect { x: 0, y: 0, width: 0, height: 4 }), ..layer(0, 0, 10, 10) }], ..ok.clone() },
                "empty crop",
            ),
        ] {
            assert!(bad.check().is_err(), "{why}");
        }
        // a layer sticking out of the canvas is fine (the canvas cuts it)
        assert!(Scene { layers: vec![layer(1800, 1000, 400, 300)], ..ok.clone() }.check().is_ok());
        // the JSON the app sends: opacity and crop may be left out
        let s: Scene = serde_json::from_value(serde_json::json!({
            "width": 1280, "height": 720,
            "layers": [{"source": {"kind": "monitor", "connector": "DP-1"}, "place": {"x": 0, "y": 0, "width": 1280, "height": 720}}]
        }))
        .unwrap();
        assert_eq!(s.layers[0].opacity, 1.0);
        assert!(s.layers[0].crop.is_none());
    }
}
