//! The live's own encoder, for the quality governor ([`crate::governor`]): the live gets a copy of the picture the
//! recording encodes, scaled on the GPU, and encodes it on a thread of its own at the rung the governor chose (bitrate,
//! size, frames a second). The recording's encoder and file are never touched, and nothing on the capture's thread
//! waits for the live: a copy for which no texture is free is simply not made.
//!
//! The capture's thread ([`Feed::offer`]): one GPU blit of the frame into a free texture of a ring of three, a fence,
//! a message. The live encoder's thread ([`run`]): a context sharing those textures, it waits for the fence on the GPU,
//! encodes, hands the texture back with a fence of its own, and gives the frame to the live's hub. A rung's size, frames a
//! second and rate are changed in the running encoder ([`cast_encode::VideoEncoder::reconfigure`]): opening an encoder,
//! even on this thread, holds the GPU's driver and makes a frame or two of the recording late, so it is done once, when
//! the live starts (at the top rung, the largest). An encoder that cannot change (OpenH264) is opened again: it has no
//! driver to hold.

use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, SyncSender, TrySendError};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use cast_core::{tr, EncoderKind, Rect, TextureFrame, VideoCodec, VideoFrame};
use cast_encode::{EncodedFrame, Fence, GlContext, Settings, ShareRoot, VideoEncoder};
use cast_mux::avc;
use serde::Serialize;

use crate::governor::Rung;
use crate::live::LiveIn;
use crate::stats::lock;

/// What the governor and the live's own encoder share: the rung to make (and a count of its changes), what was made.
pub struct GovShared {
    pub rungs: Vec<Rung>,
    target: Mutex<Rung>,
    generation: AtomicU64,
    /// Frames a second the capture hands over (the target's: frames above it are not copied).
    pub fps: AtomicU32,
    pub state: Mutex<GovState>,
    /// What the copies on the capture's thread cost (ns, summed and the most), and how many: the recording's price.
    pub copy_ns_sum: AtomicU64,
    pub copy_ns_max: AtomicU64,
    pub copies: AtomicU64,
    /// Frames the capture had no free texture for (the live's encoder behind): left out of the live.
    pub skipped: AtomicU64,
    pub born: Instant,
    /// The live ended: the encoder's thread ends.
    pub stop: AtomicBool,
}

/// What the live's own encoder did, for the status.
#[derive(Clone, Debug, Default, Serialize)]
pub struct GovState {
    /// The rung in use (its index in the ladder).
    pub at: usize,
    /// The rung the encoder makes now (None until it opened).
    pub applied: Option<Rung>,
    /// The encoder ("NVENC", "OpenH264").
    pub encoder: Option<String>,
    /// Why the live's own encoder could not run (the live then carries the recording's own video).
    pub error: Option<String>,
    /// The latest changes: (seconds since the live started, from, to).
    pub changes: Vec<(f64, usize, usize)>,
    /// Encoders opened (one, when the encoder changes its size and rate in place).
    pub opened: u32,
    /// Frames encoded for the live.
    pub frames: u64,
    /// At the ladder's last step and the connection still short: the live loses frames (the person is told).
    pub short: bool,
}

impl GovShared {
    pub fn new(rungs: Vec<Rung>) -> Arc<GovShared> {
        let top = rungs.first().copied().unwrap_or(Rung { width: 1280, height: 720, fps: 30, kbps: 2500 });
        Arc::new(GovShared {
            fps: AtomicU32::new(top.fps),
            target: Mutex::new(top),
            generation: AtomicU64::new(1),
            rungs,
            state: Mutex::new(GovState::default()),
            copy_ns_sum: AtomicU64::new(0),
            copy_ns_max: AtomicU64::new(0),
            copies: AtomicU64::new(0),
            skipped: AtomicU64::new(0),
            born: Instant::now(),
            stop: AtomicBool::new(false),
        })
    }

    /// The rung to make from now on (the encoder's thread sees it at its next frame).
    pub fn set(&self, at: usize, from: usize) {
        let Some(r) = self.rungs.get(at).copied() else { return };
        *lock(&self.target) = r;
        self.fps.store(r.fps, Ordering::Release);
        self.generation.fetch_add(1, Ordering::AcqRel);
        let mut st = lock(&self.state);
        st.at = at;
        st.changes.push((self.born.elapsed().as_secs_f64(), from, at));
        let n = st.changes.len();
        if n > 32 {
            st.changes.drain(..n - 32);
        }
    }

    pub fn target(&self) -> (Rung, u64) {
        (*lock(&self.target), self.generation.load(Ordering::Acquire))
    }
}

/// What the capture's side needs to start the live's own encoder: the shared state, where frames go (the hub).
pub struct FeedRequest {
    pub gov: Arc<GovShared>,
    pub tap: SyncSender<LiveIn>,
    /// The media time the live began: no frame of before it goes out (it may show captions of what was said then).
    pub from_ns: u64,
}

/// Where the live asks the capture's thread for a feed (or for none any more): a count of changes, read at every frame
/// without a lock, and the request.
#[derive(Default)]
pub struct FeedSlot {
    generation: AtomicU64,
    request: Mutex<Option<Arc<FeedRequest>>>,
}

impl FeedSlot {
    pub fn set(&self, r: Option<Arc<FeedRequest>>) {
        *lock(&self.request) = r;
        self.generation.fetch_add(1, Ordering::AcqRel);
    }

    pub fn generation(&self) -> u64 {
        self.generation.load(Ordering::Acquire)
    }

    pub fn request(&self) -> Option<Arc<FeedRequest>> {
        lock(&self.request).clone()
    }
}

/// Textures in the ring.
const RING: usize = 3;

/// A frame for the live's encoder: which texture of the ring, the fence of its copy, its media time.
struct Job {
    slot: usize,
    fence: Fence,
    pts_ns: u64,
}

/// The capture's side of a running feed: the ring (made in the capture's context), the thread, and the fences of the
/// textures it handed back.
pub struct Feed {
    pub request: Arc<FeedRequest>,
    textures: [u32; RING],
    size: (u32, u32),
    free: [bool; RING],
    released: [Option<Fence>; RING],
    jobs: Option<SyncSender<Job>>,
    back: Receiver<(usize, Fence)>,
    thread: Option<std::thread::JoinHandle<()>>,
    next_pts: u64,
}

impl Feed {
    /// Starts a feed on the capture's thread, `gl` its context (current): the ring at the top rung's size, and the
    /// encoder's thread with a context sharing it. `kinds`: the encoders to try, in order.
    pub fn start(gl: &GlContext, request: Arc<FeedRequest>, kinds: Vec<EncoderKind>, codec: VideoCodec) -> Feed {
        let top = request.gov.rungs.first().copied().unwrap_or(Rung { width: 1280, height: 720, fps: 30, kbps: 2500 });
        let size = (top.width, top.height);
        let textures = [0; RING].map(|_| gl.create_texture(size.0, size.1));
        let (jobs_tx, jobs_rx) = mpsc::sync_channel::<Job>(RING);
        let (back_tx, back_rx) = mpsc::sync_channel::<(usize, Fence)>(RING);
        let (root, node) = (gl.share_root(), gl.render_node.clone());
        let r2 = request.clone();
        let thread = std::thread::Builder::new()
            .name("cast-live-encode".into())
            .spawn(move || {
                let r3 = r2.clone();
                let ended = std::panic::catch_unwind(std::panic::AssertUnwindSafe(move || {
                    run(root, node, &r3, jobs_rx, back_tx, textures, size, kinds, codec)
                }));
                if let Err(p) = ended {
                    fail(&r2, format!("{}: {}", tr("The live's encoder stopped"), cast_capture::guard::panic_text(&*p)));
                }
            })
            .ok();
        if thread.is_none() {
            fail(&request, tr("The live's encoder could not start").into());
        }
        Feed { request, textures, size, free: [true; RING], released: [None, None, None], jobs: Some(jobs_tx), back: back_rx, thread, next_pts: 0 }
    }

    /// Hands the frame of media time `pts_ns` to the live's encoder: `src` (a texture of `gl`'s, `src_w` × `src_h`,
    /// `crop` of it) copied into a free texture of the ring. Never waits: no free texture (the encoder is behind), or a
    /// frame above the rung's frames a second, and it is not copied.
    pub fn offer(&mut self, gl: &GlContext, src: (u32, u32, u32), crop: Option<Rect>, pts_ns: u64) {
        let Some(jobs) = self.jobs.as_ref().filter(|_| pts_ns >= self.request.from_ns) else { return };
        // the rung's pace (a little early is fine: a frame of a 60 fps capture for a 30 fps rung is every other one)
        let fps = u64::from(self.request.gov.fps.load(Ordering::Acquire).max(1));
        let step = 1_000_000_000 / fps;
        if pts_ns + step / 4 < self.next_pts {
            return;
        }
        while let Ok((slot, fence)) = self.back.try_recv() {
            if let Some(old) = self.released[slot].replace(fence) {
                gl.drop_fence(old);
            }
            self.free[slot] = true;
        }
        let Some(slot) = (0..RING).find(|i| self.free[*i]) else {
            self.request.gov.skipped.fetch_add(1, Ordering::Relaxed);
            return;
        };
        let t0 = Instant::now();
        // the live's encoder may still be reading it on the GPU: its copy waits for that (on the GPU)
        if let Some(f) = self.released[slot].take() {
            gl.wait(f);
        }
        if gl.blit(src.0, src.1, src.2, crop, self.textures[slot], self.size.0, self.size.1).is_err() {
            return;
        }
        let fence = gl.fence();
        let took = t0.elapsed().as_nanos() as u64;
        let g = &self.request.gov;
        g.copy_ns_sum.fetch_add(took, Ordering::Relaxed);
        g.copy_ns_max.fetch_max(took, Ordering::Relaxed);
        g.copies.fetch_add(1, Ordering::Relaxed);
        match jobs.try_send(Job { slot, fence, pts_ns }) {
            Ok(()) => {
                self.free[slot] = false;
                // on the rung's grid (a 30 fps capture for a 20 fps rung: two frames of three), anew after a gap
                self.next_pts = if pts_ns > self.next_pts + step { pts_ns + step } else { self.next_pts + step };
            }
            Err(TrySendError::Full(j) | TrySendError::Disconnected(j)) => gl.drop_fence(j.fence),
        }
    }

    /// Asks the encoder's thread to end (it ends after its frame); the textures stay until it did ([`Feed::finish`]).
    pub fn stop(&mut self) {
        self.request.gov.stop.store(true, Ordering::Release);
        self.jobs = None;
    }

    /// Whether the encoder's thread is gone.
    pub fn ended(&self) -> bool {
        self.thread.as_ref().is_none_or(|t| t.is_finished())
    }

    /// Waits for the encoder's thread, then frees the ring (its context gone, nothing reads the textures any more).
    pub fn finish(mut self, gl: &GlContext) {
        self.stop();
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
        while let Ok((_, f)) = self.back.try_recv() {
            gl.drop_fence(f);
        }
        for f in self.released.iter_mut().filter_map(Option::take) {
            gl.drop_fence(f);
        }
        for t in self.textures {
            gl.delete_texture(t);
        }
    }
}

/// The live's own encoder cannot run here (no GPU context on the capture's thread): said, and the live carries the
/// recording's own video.
pub fn unavailable(r: &FeedRequest, why: &str) {
    fail(r, why.to_string());
}

/// The live's own encoder could not run: said in the status and to the hub (the live goes on with the recording's video).
fn fail(r: &FeedRequest, why: String) {
    eprintln!("{why}");
    lock(&r.gov.state).error = Some(why.clone());
    let _ = r.tap.try_send(LiveIn::OwnFailed { why });
}

/// A keyframe every 2 s of media time, as the recording's (a destination that connects starts at one).
const KEY_EVERY_NS: u64 = 2_000_000_000;

/// The encoder's thread: a context sharing the ring's textures, an encoder at the target rung (a new one when the size
/// changes), each frame encoded and handed to the hub, its texture handed back.
#[allow(clippy::too_many_arguments)]
fn run(
    root: ShareRoot,
    node: String,
    r: &FeedRequest,
    jobs: Receiver<Job>,
    back: SyncSender<(usize, Fence)>,
    textures: [u32; RING],
    size: (u32, u32),
    kinds: Vec<EncoderKind>,
    codec: VideoCodec,
) {
    let ctx = match GlContext::new_shared(root, node) {
        Ok(c) => c,
        Err(e) => return fail(r, format!("{}: {e}", tr("The live's encoder has no GPU context"))),
    };
    // the frames' buffers, given back by the hub (a frame costs no allocation once warm)
    let (recycle, pool) = mpsc::sync_channel::<Vec<u8>>(64);
    let mut enc: Option<(Box<dyn VideoEncoder>, Rung)> = None;
    let mut seen = 0u64;
    let mut out = EncodedFrame { data: Vec::with_capacity(1 << 20), keyframe: false };
    let mut sample = Vec::with_capacity(1 << 20);
    let mut last_key: Option<u64> = None;
    let mut want_key = true;
    loop {
        let job = match jobs.recv_timeout(Duration::from_millis(250)) {
            Ok(j) => j,
            Err(RecvTimeoutError::Timeout) if !r.gov.stop.load(Ordering::Acquire) => continue,
            Err(_) => break,
        };
        let (target, generation) = r.gov.target();
        if generation != seen {
            seen = generation;
            want_key = true;
            // the running encoder is changed in place (a new session would hold the driver, and the recording with it);
            // only one that cannot gives way to a new one
            let in_place = enc.as_mut().is_some_and(|(e, _)| e.reconfigure(&settings_of(codec, target)).is_ok());
            if in_place {
                if let Some((_, cur)) = enc.as_mut() {
                    *cur = target;
                }
                send_header(r, &enc, &recycle);
            } else {
                // the old one first (its NVENC session), then the new one on another handle of this context
                drop(enc.take());
                match open(&ctx, &kinds, codec, target) {
                    Ok(e) => {
                        let mut st = lock(&r.gov.state);
                        st.encoder = Some(e.info().kind.name().to_string());
                        st.opened += 1;
                        drop(st);
                        enc = Some((e, target));
                        send_header(r, &enc, &recycle);
                    }
                    Err(why) => {
                        ctx.wait(job.fence);
                        let _ = back.try_send((job.slot, ctx.fence()));
                        return fail(r, why);
                    }
                }
            }
            lock(&r.gov.state).applied = Some(target);
        }
        ctx.wait(job.fence);
        let Some((e, _)) = enc.as_mut() else { break };
        if std::mem::take(&mut want_key) || last_key.is_none_or(|k| job.pts_ns >= k + KEY_EVERY_NS) {
            e.force_keyframe();
        }
        let tex = VideoFrame::Texture(TextureFrame { id: textures[job.slot], width: size.0, height: size.1 });
        let encoded = e.encode(&tex, None, job.pts_ns, &mut out);
        // the texture is free once this context's reading of it is done (on the GPU)
        let _ = back.try_send((job.slot, ctx.fence()));
        if encoded.is_err() {
            want_key = true;
            continue;
        }
        if out.data.is_empty() {
            continue;
        }
        let key = avc::annexb_to_sample(codec, &out.data, &mut sample) || out.keyframe;
        if key {
            last_key = Some(job.pts_ns);
        }
        let mut body = pool.try_recv().unwrap_or_else(|_| Vec::with_capacity(sample.len() + 16));
        crate::live::video_body_into(&sample, key, &mut body);
        match r.tap.try_send(LiveIn::OwnVideo { body, pts_ns: job.pts_ns, key }) {
            Ok(()) => lock(&r.gov.state).frames += 1,
            // the hub is behind: this frame is lost for the live, the next starts again at a keyframe
            Err(TrySendError::Full(LiveIn::OwnVideo { body, .. }) | TrySendError::Disconnected(LiveIn::OwnVideo { body, .. })) => {
                let _ = recycle.try_send(body);
                want_key = true;
            }
            Err(_) => want_key = true,
        }
    }
    // the encoder (its session, an alias of the context) before the context
    drop(enc);
    drop(ctx);
}

/// The hub learns the live's own track (its size, rate, frames a second): sent at each new encoder or rate.
fn send_header(r: &FeedRequest, enc: &Option<(Box<dyn VideoEncoder>, Rung)>, recycle: &SyncSender<Vec<u8>>) {
    let Some((e, rung)) = enc else { return };
    if let Some(avcc) = avc::codec_config(e.info().codec, e.parameter_sets()) {
        let _ = r.tap.try_send(LiveIn::OwnHeader {
            avcc,
            width: rung.width,
            height: rung.height,
            fps: rung.fps,
            kbps: rung.kbps,
            recycle: recycle.clone(),
        });
    }
}

fn settings_of(codec: VideoCodec, rung: Rung) -> Settings {
    Settings { codec, width: rung.width, height: rung.height, fps: rung.fps, bitrate_kbps: rung.kbps, keyframe_interval_s: 2 }
}

/// An encoder for `rung` on a handle of `ctx`, the first of `kinds` that opens.
fn open(ctx: &GlContext, kinds: &[EncoderKind], codec: VideoCodec, rung: Rung) -> Result<Box<dyn VideoEncoder>, String> {
    let settings = settings_of(codec, rung);
    let mut why = Vec::new();
    for k in kinds {
        let gl = match ctx.alias() {
            Ok(g) => g,
            Err(e) => return Err(e.0),
        };
        match cast_encode::open(*k, &settings, Some(gl)) {
            Ok(e) if avc::codec_config(codec, e.parameter_sets()).is_some() => return Ok(e),
            Ok(_) => why.push(format!("{}: {}", k.name(), tr("The encoder gave no parameter sets"))),
            Err(e) => why.push(format!("{}: {e}", k.name())),
        }
    }
    Err(format!("{}: {}", tr("The live's encoder could not open"), why.join("; ")))
}
