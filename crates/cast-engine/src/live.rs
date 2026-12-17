//! The live output: the recording's frames and sound go, as they are made, to one or more RTMP destinations.
//!
//! The hub thread mixes the sound tracks (20 ms frames by media time) into one stereo stream, encodes it to AAC once
//! and hands the same FLV bodies (shared, not copied) to each destination's thread. A destination that cannot keep up
//! drops video up to the next keyframe; one that loses its connection reconnects (1, 2, 4… up to 30 s), and one whose
//! server refuses the stream (a wrong key) stops trying and says so. Neither ever slows the recording: everything here
//! is fed with `try_send`.
//!
//! What a destination says it sent is what its server confirmed (the kernel's `TCP_INFO`), not what was written into
//! the socket: on a network slower than the live, the rate is the network's, how late the live goes out is said, and
//! past a few seconds the media waiting is dropped up to the next keyframe (counted as lost) so the delay never grows
//! without bound.

use std::collections::{BTreeMap, VecDeque};
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, SyncSender, TrySendError};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use cast_mux::flv;
use serde::{Deserialize, Serialize};

use crate::rtmp::{self, Publisher, Target};
use crate::stats::lock;

/// A place to send the live to. The key is a secret: never in a status, a log or an error.
#[derive(Clone, Deserialize)]
pub struct Destination {
    pub name: String,
    pub url: String,
    pub key: String,
}

impl std::fmt::Debug for Destination {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Destination").field("name", &self.name).field("url", &self.url).finish_non_exhaustive()
    }
}

/// What the recording hands the live.
pub enum LiveIn {
    /// The video track (H.264 `avcC`), its size, frame rate and bit rate: sent on every (re)connection.
    Header { avcc: Vec<u8>, width: u32, height: u32, fps: u32, kbps: u32 },
    /// An FLV video body (made by the recorder from its MP4 sample: [`video_body_into`]).
    Video { body: Vec<u8>, pts_ns: u64, key: bool },
    /// 20 ms of one sound track (960 stereo frames, interleaved), at its media time.
    Pcm { track: usize, pts_ns: u64, pcm: Vec<f32> },
    /// A live caption for the separate captions track (CEA-608 in the video's SEI, [`cast_mux::cea608`]), at the
    /// bottom of the picture or at its top; `hushes`: how many times the captions had been hushed when it was let through
    /// ([`Live::hush`]: hushed since, it is dropped).
    Caption { text: String, top: bool, hushes: u64 },
    /// The live's own encoder (the quality governor's, [`crate::live_encoder`]): its video track at each new encoder
    /// or rate; `recycle` takes its frames' buffers back.
    OwnHeader { avcc: Vec<u8>, width: u32, height: u32, fps: u32, kbps: u32, recycle: SyncSender<Vec<u8>> },
    /// A frame of the live's own encoder (an FLV video body).
    OwnVideo { body: Vec<u8>, pts_ns: u64, key: bool },
    /// The live's own encoder could not run: the live goes on with the recording's own video.
    OwnFailed { why: String },
}

/// The FLV video body of an MP4 sample, into a reused buffer.
pub fn video_body_into(sample: &[u8], key: bool, out: &mut Vec<u8>) {
    out.clear();
    out.extend_from_slice(&[if key { 0x17 } else { 0x27 }, 0x01, 0, 0, 0]);
    out.extend_from_slice(sample);
}

/// What a destination's thread is doing.
#[derive(Clone, Debug, Default, Serialize)]
pub struct DestStatus {
    pub name: String,
    /// "connecting", "live", "reconnecting", "stopped".
    pub state: &'static str,
    pub error: Option<String>,
    /// Bytes the server confirmed it received (all connections), where the system says it (Linux); else the bytes
    /// written into the connection.
    pub sent_bytes: u64,
    /// What the server confirmed per second lately (the network's rate when it is slower than the live).
    pub kbps: u32,
    /// Frames left out because the connection could not keep up (the queue full, or media dropped up to the next
    /// keyframe because the live went out too late).
    pub dropped: u64,
    /// Sound frames (AAC) left out the same way.
    pub dropped_audio: u64,
    /// Video frames written into the connection.
    pub frames: u64,
    /// Bytes waiting in the connection: written, not yet confirmed by the server.
    pub queued_bytes: u64,
    /// How late the live goes out: the media waiting in the queue and in the connection, ms.
    pub delay_ms: u32,
    /// The network is slower than the live (it goes out late, or frames are being left out): said in `warning`.
    pub slow: bool,
    /// Times it lost the air and tried again: counted only once it was on the air (a first connect that fails is a
    /// try, not a reconnection: "never off the air" stays true for a live that started a second late).
    pub reconnects: u32,
    /// Connects that failed, before the first time on the air and after (each one waits longer: 1, 2, 4… s).
    pub tries: u32,
    /// Seconds on the air (since the last connection).
    pub live_s: f64,
    /// Something wrong that does not stop the live (no sound: the AAC encoder is missing; a network slower than the
    /// live).
    pub warning: Option<String>,
}

struct DestShared {
    /// The connection's socket while there is one: shut down to end a blocked send or connect.
    sock: Mutex<Option<std::net::TcpStream>>,
    /// Something wrong that does not stop the live (the sound encoder missing).
    warning: Mutex<Option<String>>,
    /// The network slower than the live, in words (the hub's look; None when it keeps up).
    slow: Mutex<Option<String>>,
    state: Mutex<(&'static str, Option<String>, Option<Instant>)>,
    /// Media bytes written into the connections (what is said where the system does not say what was confirmed).
    sent: AtomicU64,
    /// What the server confirmed of the connections before this one, and of this one since it went on the air.
    acked_before: AtomicU64,
    acked_now: AtomicU64,
    /// The kernel's count of confirmed bytes when this connection went on the air (the handshake's).
    acked_base: AtomicU64,
    /// The system said what was confirmed at least once (Linux): `sent_bytes` and the rate are the confirmed ones.
    measured: AtomicBool,
    kbps: AtomicU32,
    /// Bytes written and not yet confirmed (the socket's send queue), and how late the live goes out (ms).
    queued: AtomicU64,
    delay_ms: AtomicU32,
    /// The rate the live is made at (kbit/s, video and sound): sizes the socket's unsent bytes, and says how long
    /// the bytes waiting take when nothing was confirmed lately.
    nominal_kbps: AtomicU32,
    dropped: AtomicU64,
    /// The frames of `dropped` that were left out by a flush (stale media dropped at the destination): the governor
    /// counts only the others (its own step down flushes).
    stale: AtomicU64,
    dropped_audio: AtomicU64,
    frames: AtomicU64,
    reconnects: AtomicU32,
    tries: AtomicU32,
    /// The media time (ms) of the last frame sent on the connection ([`NOTHING_SENT`] before any): what waits is the
    /// media between it and the last frame offered.
    sent_ms: AtomicU32,
    /// Media before this time (ms) is stale: not sent (the governor stepped down, or the live went out too late; 0:
    /// none).
    flush_before_ms: AtomicU32,
}

/// [`DestShared::sent_ms`] before anything was sent.
const NOTHING_SENT: u32 = u32::MAX;
/// What the kernel may hold unsent (TCP_NOTSENT_LOWAT): a quarter of a second of the live, within these bounds. What
/// waits beyond it stays in the destination's queue, where it is measured and can be dropped (the kernel's cannot).
const NOTSENT_MIN: u64 = 16 << 10;
const NOTSENT_MAX: u64 = 128 << 10;
/// The live is late when this much media waits (said), and the media waiting is dropped up to the next keyframe
/// when it is this late (ms).
pub const SLOW_MS: u32 = 2000;
pub const FLUSH_MS: u32 = 4000;
/// The live keeps up again once it is this little late and nothing was left out for [`DROPS_WINDOW`].
const CAUGHT_UP_MS: u32 = 1000;
/// The time the rate is measured over, and the time the frames left out are said for.
const RATE_WINDOW: Duration = Duration::from_secs(2);
const DROPS_WINDOW: Duration = Duration::from_secs(10);
/// A server that closes the connection before taking the stream this many times in a row is taken for a no.
pub const REFUSALS: u32 = 3;

impl Default for DestShared {
    fn default() -> DestShared {
        DestShared {
            sock: Mutex::new(None),
            warning: Mutex::new(None),
            slow: Mutex::new(None),
            state: Mutex::new(("connecting", None, None)),
            sent: AtomicU64::new(0),
            acked_before: AtomicU64::new(0),
            acked_now: AtomicU64::new(0),
            acked_base: AtomicU64::new(0),
            measured: AtomicBool::new(false),
            kbps: AtomicU32::new(0),
            queued: AtomicU64::new(0),
            delay_ms: AtomicU32::new(0),
            nominal_kbps: AtomicU32::new(0),
            dropped: AtomicU64::new(0),
            stale: AtomicU64::new(0),
            dropped_audio: AtomicU64::new(0),
            frames: AtomicU64::new(0),
            reconnects: AtomicU32::new(0),
            tries: AtomicU32::new(0),
            sent_ms: AtomicU32::new(NOTHING_SENT),
            flush_before_ms: AtomicU32::new(0),
        }
    }
}

impl DestShared {
    /// The rate lately (what the server confirmed per second; 0 when nothing went out: a send blocked on the server).
    fn kbps_now(&self) -> u32 {
        self.kbps.load(Ordering::Relaxed)
    }

    /// What went out: what the server confirmed, where the system says it; else what was written.
    fn sent_bytes(&self) -> u64 {
        if self.measured.load(Ordering::Relaxed) {
            self.acked_before.load(Ordering::Relaxed) + self.acked_now.load(Ordering::Relaxed)
        } else {
            self.sent.load(Ordering::Relaxed)
        }
    }

    /// A look at the connection's socket (with its lock held, as the destination takes it away): what the server
    /// confirmed since the connection went on the air, and what waits in the socket. Nothing while there is none.
    fn sample(&self, sock: &std::net::TcpStream) {
        if let Some(i) = rtmp::tcp_info(sock) {
            self.measured.store(true, Ordering::Relaxed);
            self.acked_now.store(i.bytes_acked.saturating_sub(self.acked_base.load(Ordering::Relaxed)), Ordering::Relaxed);
        }
        self.queued.store(rtmp::send_queue(sock).unwrap_or(0), Ordering::Relaxed);
    }

    /// The connection went on the air: what its handshake took is not the live's.
    fn on_the_air(&self) {
        if let Some(sock) = lock(&self.sock).as_ref() {
            if let Some(i) = rtmp::tcp_info(sock) {
                self.acked_base.store(i.bytes_acked, Ordering::Relaxed);
            }
            self.acked_now.store(0, Ordering::Relaxed);
            set_send_buffer(sock, self.nominal_kbps.load(Ordering::Relaxed));
        }
    }

    /// The connection ends (`was_live`: it was on the air): what its server confirmed is kept, and its socket goes now
    /// (the server sees the end at once, not at the next try).
    fn end_connection(&self, was_live: bool) {
        let mut sock = lock(&self.sock);
        if was_live {
            if let Some(s) = sock.as_ref() {
                self.sample(s);
            }
            self.acked_before.fetch_add(self.acked_now.swap(0, Ordering::Relaxed), Ordering::Relaxed);
        }
        *sock = None;
        self.queued.store(0, Ordering::Relaxed);
    }
}

/// The hub's look at one destination's rate and losses: a few recent samples (no allocation after the start).
struct Gauge {
    /// (when, bytes that went out) over the last [`RATE_WINDOW`]; (when, frames lost) over the last [`DROPS_WINDOW`].
    rate: VecDeque<(Instant, u64)>,
    drops: VecDeque<(Instant, u64)>,
    /// (when, bytes that went out) over the last [`DROPS_WINDOW`], and the rate over it (kbit/s; over what there is
    /// from one second on): how fast what waits in the socket drains, steadier than the rate lately (a server that
    /// stalls for a moment does not make the live seem half a minute late).
    long: VecDeque<(Instant, u64)>,
    drain_kbps: u32,
    /// Looks in a row the live was late.
    late: u32,
    /// What the words said last (seconds late, frames lost lately).
    said: Option<(u32, u64)>,
}

impl Default for Gauge {
    fn default() -> Gauge {
        Gauge {
            rate: VecDeque::with_capacity(16),
            drops: VecDeque::with_capacity(48),
            long: VecDeque::with_capacity(48),
            drain_kbps: 0,
            late: 0,
            said: None,
        }
    }
}

impl Gauge {
    /// Takes a sample at `now` of the bytes that went out and the frames lost so far: the rate over the window (kbit/s)
    /// and the frames lost over theirs.
    fn look(&mut self, now: Instant, bytes: u64, lost: u64) -> (u32, u64) {
        let keep = |q: &mut VecDeque<(Instant, u64)>, window: Duration, v: u64| {
            while q.len() > 1 && q.get(1).is_some_and(|(t, _)| now.duration_since(*t) >= window) {
                q.pop_front();
            }
            q.push_back((now, v));
        };
        keep(&mut self.rate, RATE_WINDOW, bytes);
        keep(&mut self.drops, DROPS_WINDOW, lost);
        keep(&mut self.long, DROPS_WINDOW, bytes);
        let (l0, lb) = self.long.front().copied().unwrap_or((now, bytes));
        let long_ms = now.duration_since(l0).as_millis() as u64;
        self.drain_kbps = if long_ms >= 1000 { (bytes.saturating_sub(lb) * 8 / long_ms).min(u64::from(u32::MAX)) as u32 } else { 0 };
        let (t0, b0) = self.rate.front().copied().unwrap_or((now, bytes));
        let ms = now.duration_since(t0).as_millis() as u64;
        // half the window at least: a rate from one look is noise
        let kbps =
            if ms * 2 >= RATE_WINDOW.as_millis() as u64 { (bytes.saturating_sub(b0) * 8 / ms.max(1)).min(u64::from(u32::MAX)) as u32 } else { 0 };
        let lost_lately = lost.saturating_sub(self.drops.front().map_or(lost, |(_, l)| *l));
        (kbps, lost_lately)
    }
}

/// Keeps a connection's unsent bytes to a quarter of a second of the live (TCP_NOTSENT_LOWAT, within
/// [`NOTSENT_MIN`]..[`NOTSENT_MAX`]): a send waits once that much is unsent, and what waits beyond it stays in the
/// destination's queue (measured, and dropped when stale), never in the kernel's.
fn set_send_buffer(sock: &std::net::TcpStream, kbps: u32) {
    use std::os::fd::AsRawFd;
    let bytes = (u64::from(kbps) * 1000 / 8 / 4).clamp(NOTSENT_MIN, NOTSENT_MAX) as libc::c_int;
    // SAFETY: a plain int option on the connection's own socket, open while borrowed.
    unsafe {
        libc::setsockopt(
            sock.as_raw_fd(),
            libc::IPPROTO_TCP,
            libc::TCP_NOTSENT_LOWAT,
            (&bytes as *const libc::c_int).cast(),
            std::mem::size_of::<libc::c_int>() as libc::socklen_t,
        )
    };
}

/// The words for a network slower than the live: how late it goes out, or the frames it left out lately.
fn slow_words(delay_ms: u32, lost_lately: u64) -> String {
    if lost_lately > 0 {
        cast_core::trf("The network is slower than the live: {n} frames left out in the last 10 s", &[("n", lost_lately.to_string())])
    } else {
        cast_core::trf("The network is slower than the live: it goes out {s} s late", &[("s", format!("{:.0}", f64::from(delay_ms) / 1000.0))])
    }
}

/// The bodies the destinations share, used again once no destination holds one any more: once the pool holds as many
/// as the queues do, a frame costs no allocation (the oldest are free first: the destinations send in order).
#[derive(Default)]
struct Bodies {
    all: VecDeque<Arc<Vec<u8>>>,
    /// The room a new body gets: the pool's own, or the most any body took so far. A body made in a burst only as big
    /// as its frame grew again for the next bigger one: an allocation per frame under load, the pool not growing
    /// (round 22: 4 in 1000 frames).
    capacity: usize,
}

impl Bodies {
    /// A pool with `n` bodies of `capacity` bytes ready (the encoder may hand several sound frames at once).
    fn with(n: usize, capacity: usize) -> Bodies {
        Bodies { all: (0..n).map(|_| Arc::new(Vec::with_capacity(capacity))).collect(), capacity }
    }

    /// How many bodies the pool has (it grows when a burst needs more than it had; it never shrinks).
    #[cfg(test)]
    fn len(&self) -> usize {
        self.all.len()
    }

    /// How many bodies the pool's own list has room for (it grows by doubling).
    #[cfg(test)]
    fn room(&self) -> usize {
        self.all.capacity()
    }

    /// A body filled by `fill`: one only the pool holds (no destination can see it change), or a new one.
    fn take(&mut self, fill: impl FnOnce(&mut Vec<u8>)) -> Arc<Vec<u8>> {
        let free = self.all.iter().position(|b| Arc::strong_count(b) == 1);
        let capacity = self.capacity;
        let mut body = free.and_then(|i| self.all.remove(i)).unwrap_or_else(|| Arc::new(Vec::with_capacity(capacity)));
        if let Some(v) = Arc::get_mut(&mut body) {
            v.clear();
            fill(v);
            self.capacity = self.capacity.max(v.capacity());
        }
        self.all.push_back(body.clone());
        body
    }
}

enum Out {
    Header { meta: Arc<Vec<u8>>, video: Arc<Vec<u8>>, audio: Option<Arc<Vec<u8>>> },
    Video { ms: u32, key: bool, body: Arc<Vec<u8>> },
    Audio { ms: u32, body: Arc<Vec<u8>> },
}

/// Messages a destination may hold (about 4 s at 60 frames and 47 AAC frames a second).
const DEST_QUEUE: usize = 512;
/// Messages the hub may hold from the recorder.
pub const HUB_QUEUE: usize = 1024;

/// The longest the live's end waits for its threads.
pub const STOP_WAIT: Duration = Duration::from_secs(2);

pub struct Live {
    tx: SyncSender<LiveIn>,
    /// Says when the hub and every destination's thread are done.
    ended: Receiver<()>,
    names: Vec<String>,
    dests: Vec<Arc<DestShared>>,
    stop: Arc<AtomicBool>,
    /// How many times the captions were hushed (the hub reads it at each frame: never lost on a full queue).
    hushes: Arc<AtomicU64>,
    /// The quality governor, when the live has its own encoder.
    gov: Option<Arc<crate::live_encoder::GovShared>>,
    /// Where the capture's thread was asked for the live's own encoder's frames (cleared when the live ends).
    feed: Option<Arc<crate::live_encoder::FeedSlot>>,
}

impl Live {
    /// Starts the hub and one thread per destination. `tracks`: the recording's sound tracks (0: no sound in the live).
    /// `recycle_video`/`recycle_pcm` give the buffers back to the recorder's pools.
    pub fn start(
        dests: Vec<Destination>,
        tracks: usize,
        recycle_video: SyncSender<Vec<u8>>,
        recycle_pcm: SyncSender<Vec<f32>>,
    ) -> Result<Live, String> {
        Self::start_governed(dests, tracks, recycle_video, recycle_pcm, None)
    }

    /// [`Live::start`] with the quality governor when `gov` is given: the live's video comes from its own encoder
    /// ([`LiveIn::OwnVideo`], made at the rung the governor chooses), the recording's only if that encoder cannot run.
    pub fn start_governed(
        dests: Vec<Destination>,
        tracks: usize,
        recycle_video: SyncSender<Vec<u8>>,
        recycle_pcm: SyncSender<Vec<f32>>,
        gov: Option<Arc<crate::live_encoder::GovShared>>,
    ) -> Result<Live, String> {
        if dests.is_empty() {
            return Err(cast_core::tr("No destination").into());
        }
        let mut targets = Vec::new();
        for d in &dests {
            if d.key.is_empty() || d.key.len() > 512 || d.key.chars().any(|c| c.is_control() || c.is_whitespace()) {
                return Err(format!("{}: {}", d.name, cast_core::tr("the stream key is not valid")));
            }
            targets.push(rtmp::parse_url(d.url.trim()).map_err(|e| format!("{}: {e}", d.name))?);
        }
        let stop = Arc::new(AtomicBool::new(false));
        let mut outs = Vec::new();
        let mut shared = Vec::new();
        let mut threads = Vec::new();
        for (d, target) in dests.iter().zip(targets) {
            let (tx, rx) = mpsc::sync_channel::<Out>(DEST_QUEUE);
            let s = Arc::new(DestShared::default());
            let (s2, stop2, key) = (s.clone(), stop.clone(), d.key.clone());
            threads.push(
                std::thread::Builder::new()
                    .name("cast-live-dest".into())
                    .spawn(move || destination(target, key, rx, s2, stop2))
                    .map_err(|e| e.to_string())?,
            );
            outs.push(DestOut::new(tx, s.clone()));
            shared.push(s);
        }
        let (tx, rx) = mpsc::sync_channel::<LiveIn>(HUB_QUEUE);
        let stop_hub = stop.clone();
        let hushes = Arc::new(AtomicU64::new(0));
        let hushes_hub = hushes.clone();
        let (ended_tx, ended) = mpsc::channel::<()>();
        let governed = gov.clone().map(Governed::new);
        std::thread::Builder::new()
            .name("cast-live".into())
            .spawn(move || {
                hub(rx, outs, tracks, recycle_video, recycle_pcm, stop_hub, hushes_hub, governed);
                for t in threads {
                    let _ = t.join();
                }
                let _ = ended_tx.send(());
            })
            .map_err(|e| e.to_string())?;
        Ok(Live { tx, ended, names: dests.into_iter().map(|d| d.name).collect(), dests: shared, stop, hushes, gov, feed: None })
    }

    /// Asks the capture's thread (through `slot`) for the live's own encoder's frames; the live's end takes the ask back.
    pub fn set_feed(&mut self, slot: Arc<crate::live_encoder::FeedSlot>, request: Arc<crate::live_encoder::FeedRequest>) {
        slot.set(Some(request));
        self.feed = Some(slot);
    }

    /// The governor's state (None without one): the ladder, the rung in use, what the encoder makes, its changes.
    pub fn governor(&self) -> Option<serde_json::Value> {
        let g = self.gov.as_ref()?;
        let st = lock(&g.state).clone();
        Some(serde_json::json!({
            "rungs": g.rungs,
            "at": st.at,
            "applied": st.applied,
            "encoder": st.encoder,
            "opened": st.opened,
            "error": st.error,
            "changes": st.changes.iter().map(|(t, from, to)| serde_json::json!({"t": t, "from": from, "to": to})).collect::<Vec<_>>(),
            "frames": st.frames,
            "skipped": g.skipped.load(Ordering::Relaxed),
            "short": st.short,
            // what the copy for the live costs the capture's thread (the CPU side of a GPU blit and a fence)
            "copy_ms_avg": g.copy_ns_sum.load(Ordering::Relaxed) as f64 / g.copies.load(Ordering::Relaxed).max(1) as f64 / 1e6,
            "copy_ms_max": g.copy_ns_max.load(Ordering::Relaxed) as f64 / 1e6,
        }))
    }

    /// Where the recorder hands frames and sound (never blocks: `try_send`).
    pub fn tap(&self) -> SyncSender<LiveIn> {
        self.tx.clone()
    }

    /// A caption for the live's captions track (from the next frames on); false when the hub had no room for it.
    pub fn caption(&self, text: &str, top: bool) -> bool {
        self.tx.try_send(LiveIn::Caption { text: text.to_string(), top, hushes: self.hushes.load(Ordering::Acquire) }).is_ok()
    }

    /// Hushes the captions track: no caption handed over before goes out from the next frame on, and the one the audience
    /// reads is erased.
    pub fn hush(&self) {
        self.hushes.fetch_add(1, Ordering::AcqRel);
    }

    pub fn status(&self) -> Vec<DestStatus> {
        self.names
            .iter()
            .zip(&self.dests)
            .map(|(name, s)| {
                let (state, error, since) = lock(&s.state).clone();
                let on = state == "live";
                let slow = if on { lock(&s.slow).clone() } else { None };
                let warning = match (lock(&s.warning).clone(), slow.clone()) {
                    (Some(a), Some(b)) => Some(format!("{a} · {b}")),
                    (a, b) => a.or(b),
                };
                DestStatus {
                    name: name.clone(),
                    state,
                    error,
                    sent_bytes: s.sent_bytes(),
                    kbps: if on { s.kbps_now() } else { 0 },
                    dropped: s.dropped.load(Ordering::Relaxed),
                    dropped_audio: s.dropped_audio.load(Ordering::Relaxed),
                    frames: s.frames.load(Ordering::Relaxed),
                    queued_bytes: if on { s.queued.load(Ordering::Relaxed) } else { 0 },
                    delay_ms: if on { s.delay_ms.load(Ordering::Relaxed) } else { 0 },
                    slow: slow.is_some(),
                    reconnects: s.reconnects.load(Ordering::Relaxed),
                    tries: s.tries.load(Ordering::Relaxed),
                    live_s: since.map(|t| t.elapsed().as_secs_f64()).unwrap_or(0.0),
                    warning,
                }
            })
            .collect()
    }

    /// Ends the live and waits for its threads: each destination's connection is shut down (a send or a connect
    /// blocked on the server ends at once) and what is still queued is not sent. Bounded by a TCP connect still under
    /// way (5 s per address).
    pub fn stop(mut self) -> Vec<DestStatus> {
        self.stop.store(true, Ordering::Release);
        if let Some(g) = &self.gov {
            g.stop.store(true, Ordering::Release);
        }
        if let Some(f) = self.feed.take() {
            f.set(None);
        }
        // a send or a connect blocked on a slow or hostile server ends now (it never holds the recording's end)
        for d in &self.dests {
            if let Some(sock) = lock(&d.sock).as_ref() {
                let _ = sock.shutdown(std::net::Shutdown::Both);
            }
        }
        let (dead, _) = mpsc::sync_channel(1);
        drop(std::mem::replace(&mut self.tx, dead));
        // the threads end on their own (a TCP connect still being made takes at most its 5 s, then sees the stop): the
        // live's end never waits for them more than 2 s
        let _ = self.ended.recv_timeout(STOP_WAIT);
        self.status()
    }
}

impl Drop for Live {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        if let Some(g) = &self.gov {
            g.stop.store(true, Ordering::Release);
        }
        if let Some(f) = self.feed.take() {
            f.set(None);
        }
    }
}

struct DestOut {
    tx: SyncSender<Out>,
    /// The queue was full: video waits for the next keyframe (the frames after a lost one could not be decoded).
    skip_to_key: bool,
    shared: Arc<DestShared>,
    /// The hub's look at its rate and losses.
    gauge: Gauge,
    /// A new video track that found the queue full: it goes before anything else (the frames after it could not be
    /// decoded without it).
    header: Option<Out>,
}

impl DestOut {
    fn new(tx: SyncSender<Out>, shared: Arc<DestShared>) -> DestOut {
        DestOut { tx, skip_to_key: false, shared, gauge: Gauge::default(), header: None }
    }

    /// Counts `out` as left out (the connection could not keep up).
    fn lost(&mut self, out: &Out) {
        match out {
            Out::Video { .. } => {
                self.shared.dropped.fetch_add(1, Ordering::Relaxed);
                self.skip_to_key = true;
            }
            Out::Audio { .. } => {
                self.shared.dropped_audio.fetch_add(1, Ordering::Relaxed);
            }
            Out::Header { .. } => {}
        }
    }

    fn offer(&mut self, out: Out) {
        if let Some(h) = self.header.take() {
            match self.tx.try_send(h) {
                Ok(()) => {}
                Err(TrySendError::Full(h)) => {
                    match out {
                        // a newer track replaces it
                        Out::Header { .. } => self.header = Some(out),
                        _ => {
                            self.header = Some(h);
                            self.lost(&out);
                        }
                    }
                    return;
                }
                Err(TrySendError::Disconnected(_)) => return,
            }
        }
        let video_key = match &out {
            Out::Video { key, .. } => Some(*key),
            _ => None,
        };
        if let Some(key) = video_key {
            if self.skip_to_key && !key {
                self.shared.dropped.fetch_add(1, Ordering::Relaxed);
                return;
            }
        }
        match self.tx.try_send(out) {
            Ok(()) => {
                if video_key.is_some() {
                    self.skip_to_key = false;
                }
            }
            Err(TrySendError::Full(o @ Out::Header { .. })) => {
                self.header = Some(o);
                self.skip_to_key = true;
            }
            Err(TrySendError::Full(o)) => self.lost(&o),
            Err(TrySendError::Disconnected(_)) => {}
        }
    }
}

/// 20 ms of stereo sound at 48 kHz.
const SLOT_NS: u64 = 20_000_000;
const SLOT_SAMPLES: usize = 960 * 2;
/// A slot waits this many newer slots for the tracks that have not delivered it yet (then they count as silence).
const MIX_LAG: u64 = 10;

/// Sums the tracks' 20 ms frames by media time into one stream, in order and without holes.
struct Mixer {
    tracks: usize,
    slots: BTreeMap<u64, (Vec<f32>, usize)>,
    next: Option<u64>,
    free: Vec<Vec<f32>>,
}

impl Mixer {
    fn new(tracks: usize) -> Mixer {
        Mixer { tracks, slots: BTreeMap::new(), next: None, free: Vec::new() }
    }

    fn add(&mut self, pts_ns: u64, pcm: &[f32]) {
        let slot = pts_ns / SLOT_NS;
        if self.next.is_some_and(|n| slot < n) {
            // too late: that moment already went out
            return;
        }
        let free = &mut self.free;
        let (sum, n) = self.slots.entry(slot).or_insert_with(|| {
            let mut v = free.pop().unwrap_or_default();
            v.clear();
            v.resize(SLOT_SAMPLES, 0.0);
            (v, 0)
        });
        for (s, v) in sum.iter_mut().zip(pcm) {
            *s += v;
        }
        *n += 1;
    }

    /// The slots that are complete (or waited long enough), in order: (pts in ns, samples). Holes become silence.
    fn ready(&mut self, out: &mut impl FnMut(u64, &[f32])) {
        let silence = [0.0f32; SLOT_SAMPLES];
        while let Some((&first, &(_, n))) = self.slots.first_key_value() {
            let newest = *self.slots.keys().next_back().unwrap_or(&first);
            if n < self.tracks && newest < first + MIX_LAG {
                return;
            }
            if let Some(next) = self.next {
                // a hole (a track that stopped delivering, a lost packet): silence, so the AAC time stays right; a
                // long one (a pause) just starts again
                if first > next && first - next <= 50 {
                    for k in next..first {
                        out(k * SLOT_NS, &silence);
                    }
                }
            }
            let (mut v, _) = self.slots.remove(&first).unwrap_or_default();
            for s in v.iter_mut() {
                *s = s.clamp(-1.0, 1.0);
            }
            out(first * SLOT_NS, &v);
            self.free.push(v);
            self.next = Some(first + 1);
        }
    }
}

/// The live's hub: every frame and every 20 ms of sound go to each destination. Per frame it allocates nothing: the
/// bodies come from [`Bodies`], the sound's AAC from a reused buffer, the recorder's buffers go back at once.
struct Hub {
    outs: Vec<DestOut>,
    tracks: usize,
    recycle_video: SyncSender<Vec<u8>>,
    recycle_pcm: SyncSender<Vec<f32>>,
    mixer: Mixer,
    aac: Option<cast_encode::aac::AacEncoder>,
    /// Media time of the AAC encoder's first sample.
    audio_base_ns: Option<u64>,
    /// Video bodies and sound bodies apart (one of each size: a reused body never has to grow).
    video_bodies: Bodies,
    audio_bodies: Bodies,
    aac_frame: Vec<u8>,
    /// The captions track: its encoder, the frame rate and NAL length size of the video (from the header), and the
    /// SEI of a frame (reused).
    captions: cast_mux::cea608::Encoder,
    /// How many times the captions were hushed, and the last of them seen here.
    hushes: Arc<AtomicU64>,
    hushed: u64,
    fps: u32,
    nal_len: usize,
    sei: Vec<u8>,
    /// The quality governor, when the live has its own encoder.
    governed: Option<Governed>,
    /// The media time (ms) of the last frame offered to the destinations.
    last_video_ms: u32,
    /// When the destinations were last looked at ([`Hub::watch`]).
    last_watch: Instant,
    /// The allocations made inside the AAC encoder's calls (push, pull): the encoder's, not the hub's (for the test).
    #[cfg(test)]
    encoder_allocations: u64,
}

/// A video track's metadata and header, as the destinations send them.
type TrackHeader = (Arc<Vec<u8>>, Arc<Vec<u8>>);

/// The hub's side of the quality governor.
struct Governed {
    shared: Arc<crate::live_encoder::GovShared>,
    governor: crate::governor::Governor,
    /// Where the live's own frames' buffers go back (from its encoder's header).
    recycle: Option<SyncSender<Vec<u8>>>,
    /// The live's own encoder could not run: the recording's video goes instead.
    failed: bool,
    /// The recording's own header (for the destinations, if the live's own encoder fails).
    rec_header: Option<TrackHeader>,
    /// The recording's frame rate and NAL length size, with it.
    rec_track: (u32, usize),
    last_tick: Instant,
    /// Each destination's frames lost, at the last look.
    dropped: Vec<u64>,
}

/// How often the governor looks at the destinations.
const GOVERN_EVERY: Duration = Duration::from_millis(250);

impl Governed {
    fn new(shared: Arc<crate::live_encoder::GovShared>) -> Governed {
        let governor = crate::governor::Governor::new(shared.rungs.clone());
        Governed {
            shared,
            governor,
            recycle: None,
            failed: false,
            rec_header: None,
            rec_track: (30, 4),
            last_tick: Instant::now(),
            dropped: Vec::new(),
        }
    }
}

impl Hub {
    fn new(outs: Vec<DestOut>, tracks: usize, recycle_video: SyncSender<Vec<u8>>, recycle_pcm: SyncSender<Vec<f32>>) -> Hub {
        let aac = if tracks > 0 {
            match cast_encode::aac::AacEncoder::new(128_000) {
                Ok(a) => Some(a),
                Err(e) => {
                    for o in &outs {
                        *lock(&o.shared.warning) = Some(e.0.clone());
                    }
                    None
                }
            }
        } else {
            None
        };
        Hub {
            outs,
            tracks,
            recycle_video,
            recycle_pcm,
            mixer: Mixer::new(tracks),
            aac,
            audio_base_ns: None,
            video_bodies: Bodies::default(),
            // AAC frames are at most 1536 bytes (6144 bits a channel) and come a few at a time
            audio_bodies: Bodies::with(32, 1600),
            aac_frame: Vec::with_capacity(1600),
            captions: cast_mux::cea608::Encoder::default(),
            hushes: Arc::default(),
            hushed: 0,
            fps: 30,
            nal_len: 4,
            sei: Vec::with_capacity(160),
            governed: None,
            last_video_ms: 0,
            last_watch: Instant::now(),
            #[cfg(test)]
            encoder_allocations: 0,
        }
    }

    /// Takes the captions hushed since the last look off the track.
    fn take_hushes(&mut self) -> u64 {
        let now = self.hushes.load(Ordering::Acquire);
        if now != self.hushed {
            self.hushed = now;
            self.captions.clear();
        }
        now
    }

    /// The headers a destination sends for a video track (`avcc` at `width` × `height`): metadata, the video's, the
    /// sound's.
    fn headers(&self, avcc: &[u8], width: u32, height: u32, fps: u32, kbps: u32) -> Out {
        let meta = Arc::new(flv::metadata(width, height, f64::from(fps), f64::from(kbps), self.aac.is_some()));
        let video = Arc::new(flv::video_header(avcc));
        let audio = self.aac.as_ref().map(|_| Arc::new(flv::audio_header(&flv::aac_lc_config(48_000, 2))));
        Out::Header { meta, video, audio }
    }

    /// A new video track for every destination (their frames before its next keyframe could not be decoded with it).
    fn offer_header(&mut self, h: Out) {
        if let Out::Header { meta, video, audio } = h {
            for o in &mut self.outs {
                o.skip_to_key = true;
                o.offer(Out::Header { meta: meta.clone(), video: video.clone(), audio: audio.clone() });
            }
        }
    }

    /// A frame for every destination, from whichever encoder the live's video comes (the recording's, or the live's own at
    /// any of its rungs), with a caption's next pair when one goes out with it: in an SEI before its first slice.
    fn offer_video(&mut self, body: &[u8], pts_ns: u64, key: bool) {
        self.take_hushes();
        let pair = self.captions.next(pts_ns);
        if let Some(p) = pair {
            cast_mux::cea608::sei_into(p, self.fps, &mut self.sei);
        }
        let (sei, nal_len) = (&self.sei, self.nal_len);
        let shared = self.video_bodies.take(|v| match pair {
            Some(_) => cast_mux::cea608::insert_sei_into(body, sei, nal_len, v),
            None => v.extend_from_slice(body),
        });
        let ms = (pts_ns / 1_000_000) as u32;
        self.last_video_ms = ms;
        for o in &mut self.outs {
            o.offer(Out::Video { ms, key, body: shared.clone() });
        }
    }

    /// What the destinations saw since the last look (the worst one's backlog and rate, the frames all lost).
    fn health(&mut self) -> crate::governor::Health {
        let mut h = crate::governor::Health::default();
        let Some(g) = self.governed.as_mut() else { return h };
        let rate = u64::from(g.governor.rung().kbps + crate::governor::OVERHEAD_KBPS).max(1);
        g.dropped.resize(self.outs.len(), 0);
        for (o, was) in self.outs.iter().zip(g.dropped.iter_mut()) {
            let s = &o.shared;
            // (not the stale media a flush dropped: the governor's own step down makes that)
            let dropped = s.dropped.load(Ordering::Relaxed).saturating_sub(s.stale.load(Ordering::Relaxed));
            h.dropped += dropped.saturating_sub(*was);
            *was = dropped;
            if lock(&s.state).0 != "live" {
                continue;
            }
            h.connected = true;
            let sent = s.sent_ms.load(Ordering::Relaxed);
            let media = if sent == NOTHING_SENT { 0 } else { self.last_video_ms.saturating_sub(sent) };
            let unsent = lock(&s.sock).as_ref().and_then(crate::rtmp::tcp_info).map_or(0, |i| u64::from(i.notsent));
            let backlog = media.saturating_add((unsent * 8 / rate).min(u64::from(u32::MAX)) as u32);
            if backlog >= h.backlog_ms {
                h.backlog_ms = backlog;
                h.send_kbps = s.kbps_now();
            }
        }
        h
    }

    /// The look at every destination (4 a second, governed or not): what its server confirmed and the rate lately, what
    /// waits in its socket, how late the live goes out there. A live [`FLUSH_MS`] late has the media waiting dropped up
    /// to the next keyframe (counted as lost: the delay never grows without bound), and a network slower than the live
    /// is said ([`DestStatus::warning`]).
    fn watch(&mut self, now: Instant) {
        if now.duration_since(self.last_watch) < GOVERN_EVERY {
            return;
        }
        self.last_watch = now;
        let last = self.last_video_ms;
        for o in &mut self.outs {
            let s = &o.shared;
            let live = lock(&s.state).0 == "live";
            if live {
                if let Some(sock) = lock(&s.sock).as_ref() {
                    s.sample(sock);
                }
            }
            let (kbps, lost_lately) = o.gauge.look(now, s.sent_bytes(), s.dropped.load(Ordering::Relaxed));
            s.kbps.store(kbps, Ordering::Relaxed);
            if !live {
                s.delay_ms.store(0, Ordering::Relaxed);
                o.gauge.late = 0;
                o.gauge.said = None;
                *lock(&s.slow) = None;
                continue;
            }
            // how late: the media waiting in the queue, and the bytes waiting in the socket at the rate they drain (the
            // last 10 s; the rate lately before that, the live's own rate while nothing was confirmed)
            let sent = s.sent_ms.load(Ordering::Relaxed);
            let media = if sent == NOTHING_SENT { 0 } else { last.saturating_sub(sent) };
            let drain = [o.gauge.drain_kbps, kbps].into_iter().find(|k| *k > 0);
            let rate = u64::from(drain.unwrap_or_else(|| s.nominal_kbps.load(Ordering::Relaxed).max(1)));
            let in_socket = (s.queued.load(Ordering::Relaxed) * 8 / rate).min(u64::from(u32::MAX)) as u32;
            let delay = media.saturating_add(in_socket);
            s.delay_ms.store(delay, Ordering::Relaxed);
            // too late: what waits in the queue is dropped up to the next keyframe (once: a flush the destination has
            // not gone past yet is not made again)
            if delay >= FLUSH_MS && media > 0 && sent >= s.flush_before_ms.load(Ordering::Relaxed) {
                s.flush_before_ms.store(last.saturating_add(1), Ordering::Relaxed);
                o.skip_to_key = true;
            }
            // said once late for two looks in a row, or frames were left out lately; quiet again once caught up
            o.gauge.late = if delay >= SLOW_MS { o.gauge.late + 1 } else { 0 };
            let mut slow = lock(&s.slow);
            if lost_lately > 0 || o.gauge.late >= 2 || (slow.is_some() && delay >= CAUGHT_UP_MS) {
                // (the words are made again only when what they say changes)
                let what = (if lost_lately > 0 { 0 } else { delay / 1000 }, lost_lately);
                if o.gauge.said != Some(what) || slow.is_none() {
                    *slow = Some(slow_words(delay, lost_lately));
                    o.gauge.said = Some(what);
                }
            } else {
                *slow = None;
                o.gauge.said = None;
            }
        }
    }

    /// The rate the live is made at from now on (video `kbps`, and the sound and the protocol): for the destinations'
    /// socket buffers and their delay while nothing was confirmed.
    fn set_nominal(&self, kbps: u32) {
        for o in &self.outs {
            o.shared.nominal_kbps.store(kbps.saturating_add(crate::governor::OVERHEAD_KBPS), Ordering::Relaxed);
        }
    }

    /// The governor's look: a new rung for the live's own encoder when the destinations say so; a step down drops the
    /// video already queued (stale: the next frame is a keyframe).
    fn govern(&mut self, now: Instant) {
        let due = self.governed.as_ref().is_some_and(|g| !g.failed && now.duration_since(g.last_tick) >= GOVERN_EVERY);
        if !due {
            return;
        }
        let h = self.health();
        let last = self.last_video_ms;
        let Some(g) = self.governed.as_mut() else { return };
        g.last_tick = now;
        let change = g.governor.tick(now, &h);
        // at the last step with the connection still short: said (the live loses frames; nothing else is left)
        let short = g.governor.at + 1 >= g.governor.rungs.len() && h.connected && (h.backlog_ms > crate::governor::CONGESTED_MS || h.dropped > 0);
        lock(&g.shared.state).short = short;
        if let Some(c) = change {
            g.shared.set(c.to, c.from);
            if c.flush {
                for o in &mut self.outs {
                    o.shared.flush_before_ms.store(last.saturating_add(1), Ordering::Relaxed);
                    o.skip_to_key = true;
                }
            }
        }
    }

    fn handle(&mut self, msg: LiveIn) {
        match msg {
            LiveIn::Header { avcc, width, height, fps, kbps } => {
                let track = (fps.max(1), cast_mux::cea608::nal_length_size(&avcc));
                let h = self.headers(&avcc, width, height, fps, kbps);
                if let (Some(g), Out::Header { meta, video, .. }) = (self.governed.as_mut(), &h) {
                    // kept for the destinations if the live's own encoder fails
                    g.rec_header = Some((meta.clone(), video.clone()));
                    g.rec_track = track;
                    if !g.failed {
                        return;
                    }
                }
                (self.fps, self.nal_len) = track;
                self.set_nominal(kbps);
                if let Out::Header { meta, video, audio } = h {
                    for o in &mut self.outs {
                        o.offer(Out::Header { meta: meta.clone(), video: video.clone(), audio: audio.clone() });
                    }
                }
            }
            LiveIn::Video { body, pts_ns, key } => {
                // a governed live sends its own encoder's frames, the recording's only if that encoder failed
                if self.governed.as_ref().is_none_or(|g| g.failed) {
                    self.offer_video(&body, pts_ns, key);
                }
                // the recorder's buffer goes back at once (a bounded channel: no allocation)
                let _ = self.recycle_video.try_send(body);
            }
            LiveIn::OwnHeader { avcc, width, height, fps, kbps, recycle } => {
                let Some(g) = self.governed.as_mut().filter(|g| !g.failed) else { return };
                g.recycle = Some(recycle);
                (self.fps, self.nal_len) = (fps.max(1), cast_mux::cea608::nal_length_size(&avcc));
                self.set_nominal(kbps);
                let h = self.headers(&avcc, width, height, fps, kbps);
                self.offer_header(h);
            }
            LiveIn::OwnVideo { body, pts_ns, key } => {
                if self.governed.as_ref().is_some_and(|g| !g.failed) {
                    self.offer_video(&body, pts_ns, key);
                }
                if let Some(r) = self.governed.as_ref().and_then(|g| g.recycle.as_ref()) {
                    let _ = r.try_send(body);
                }
            }
            LiveIn::OwnFailed { why } => {
                let Some(g) = self.governed.as_mut().filter(|g| !g.failed) else { return };
                g.failed = true;
                let rec = g.rec_header.clone();
                (self.fps, self.nal_len) = g.rec_track;
                for o in &self.outs {
                    *lock(&o.shared.warning) = Some(why.clone());
                }
                // the recording's own video from its next keyframe
                if let Some((meta, video)) = rec {
                    let audio = self.aac.as_ref().map(|_| Arc::new(flv::audio_header(&flv::aac_lc_config(48_000, 2))));
                    self.offer_header(Out::Header { meta, video, audio });
                }
            }
            LiveIn::Pcm { track, pts_ns, pcm } => {
                if track < self.tracks {
                    self.mixer.add(pts_ns, &pcm);
                }
                let _ = self.recycle_pcm.try_send(pcm);
                let Some(enc) = self.aac.as_mut() else { return };
                let base = &mut self.audio_base_ns;
                #[cfg(test)]
                let counted = &mut self.encoder_allocations;
                self.mixer.ready(&mut |pts, pcm| {
                    base.get_or_insert(pts);
                    #[cfg(test)]
                    let before = crate::counting::allocations();
                    let _ = enc.push(pcm);
                    #[cfg(test)]
                    {
                        *counted += crate::counting::allocations() - before;
                    }
                });
                loop {
                    #[cfg(test)]
                    let before = crate::counting::allocations();
                    let pulled = enc.pull_into(&mut self.aac_frame);
                    #[cfg(test)]
                    {
                        self.encoder_allocations += crate::counting::allocations() - before;
                    }
                    let Some(pts) = pulled else { break };
                    let frame = &self.aac_frame;
                    let body = self.audio_bodies.take(|v| flv::audio_frame_into(frame, v));
                    let ms = ((self.audio_base_ns.unwrap_or(0) + pts) / 1_000_000) as u32;
                    for o in &mut self.outs {
                        o.offer(Out::Audio { ms, body: body.clone() });
                    }
                }
            }
            LiveIn::Caption { text, top, hushes } => {
                if self.take_hushes() == hushes {
                    self.captions.caption(&text, top);
                }
            }
        }
    }
}

fn hub(
    rx: Receiver<LiveIn>,
    outs: Vec<DestOut>,
    tracks: usize,
    recycle_video: SyncSender<Vec<u8>>,
    recycle_pcm: SyncSender<Vec<f32>>,
    stop: Arc<AtomicBool>,
    hushes: Arc<AtomicU64>,
    governed: Option<Governed>,
) {
    let mut hub = Hub { hushes, governed, ..Hub::new(outs, tracks, recycle_video, recycle_pcm) };
    loop {
        // the end is seen at once, also while frames keep coming (a writer's last message can be lost on a full queue)
        if stop.load(Ordering::Acquire) {
            break;
        }
        let msg = match rx.recv_timeout(GOVERN_EVERY) {
            Ok(m) => Some(m),
            Err(RecvTimeoutError::Timeout) if !stop.load(Ordering::Acquire) => None,
            Err(_) => break,
        };
        if let Some(m) = msg {
            hub.handle(m);
        }
        let now = Instant::now();
        hub.watch(now);
        hub.govern(now);
    }
    // the destinations see their queues close and say goodbye
    drop(hub);
}

/// Where on this connection `out` goes (its time from the connection's first frame), or None when it is not sent: the
/// live starts at a keyframe, at time 0 (video before the first keyframe could not be decoded, and sound before it
/// would play over nothing), and only once the headers went out.
fn on_this_connection(out: &Out, sent_headers: bool, base_ms: &mut Option<u32>) -> Option<u32> {
    match *out {
        Out::Video { ms, key, .. } if sent_headers && (base_ms.is_some() || key) => Some(ms.saturating_sub(*base_ms.get_or_insert(ms))),
        Out::Audio { ms, .. } => base_ms.filter(|b| ms >= *b).map(|b| ms - b),
        _ => None,
    }
}

/// The metadata, the video header and the audio header (sent first on every connection).
type Headers = (Arc<Vec<u8>>, Arc<Vec<u8>>, Option<Arc<Vec<u8>>>);

/// The wait before the next connection: it grows (1, 2, 4… 30 s) unless the last one stayed on the air a minute (then
/// 1 s): a server that accepts and drops at once (a wrong key) is not hammered.
pub fn next_backoff(current: Duration, stayed_up: Duration) -> Duration {
    if stayed_up >= Duration::from_secs(60) {
        Duration::from_secs(1)
    } else {
        (current * 2).clamp(Duration::from_secs(1), Duration::from_secs(30))
    }
}

/// A text from or about the server, fit to show: the key taken out (a server may echo the stream's name), escaped.
pub fn redact(text: &str, key: &str) -> String {
    let t = if key.len() >= 3 { text.replace(key, "•••") } else { text.to_string() };
    cast_core::text::escape_unsafe(&t.chars().take(300).collect::<String>())
}

/// Waits `d` keeping the headers that come and dropping the rest; false when the live ends meanwhile.
fn wait_draining(rx: &Receiver<Out>, header: &mut Option<Headers>, d: Duration, stop: &AtomicBool) -> bool {
    let until = Instant::now() + d;
    while Instant::now() < until {
        if stop.load(Ordering::Acquire) {
            return false;
        }
        match rx.recv_timeout(Duration::from_millis(100)) {
            Ok(Out::Header { meta, video, audio }) => *header = Some((meta, video, audio)),
            Ok(_) | Err(RecvTimeoutError::Timeout) => {}
            Err(_) => return false,
        }
    }
    !stop.load(Ordering::Acquire)
}

/// What the server's refusals so far say: None to try again, or the words a destination stops with. A sure no (the
/// server said so) stops at once; a connection closed before the stream was taken stops at the [`REFUSALS`]th in a
/// row (a network that drops just then looks the same once, not every time); anything else is the network's.
fn refused_for_good(e: &std::io::Error, in_a_row: &mut u32) -> Option<String> {
    match rtmp::refusal(e) {
        Some(r) if r.sure => Some(r.to_string()),
        Some(_) => {
            *in_a_row += 1;
            (*in_a_row >= REFUSALS).then(|| {
                cast_core::trf(
                    "key refused: the server closed the connection {n} times before taking the stream (check the stream key)",
                    &[("n", in_a_row.to_string())],
                )
            })
        }
        None => {
            *in_a_row = 0;
            None
        }
    }
}

/// One destination: connect, send the headers, wait for a keyframe, then forward; on an error, wait and reconnect
/// (a server that refuses the stream ends the destination: trying again would not help). Ending the live shuts its
/// socket down (see [`Live::stop`]): a send or a connect blocked on the server ends at once, and what is still queued
/// is not sent.
fn destination(target: Target, key: String, rx: Receiver<Out>, s: Arc<DestShared>, stop: Arc<AtomicBool>) {
    let mut header: Option<Headers> = None;
    let mut backoff = Duration::from_millis(500);
    // the server closed the connection before taking the stream, this many times in a row
    let mut refusals = 0u32;
    // on the air once already: a failed connect from then on is a reconnection
    let mut been_live = false;
    let set = |state: &'static str, error: Option<String>, since: Option<Instant>| *lock(&s.state) = (state, error, since);
    loop {
        if stop.load(Ordering::Acquire) {
            break;
        }
        let tls = if target.tls {
            match crate::rtmp::system_tls() {
                Ok(c) => Some(c),
                Err(e) => {
                    s.tries.fetch_add(1, Ordering::Relaxed);
                    if been_live {
                        s.reconnects.fetch_add(1, Ordering::Relaxed);
                    }
                    set("reconnecting", Some(redact(&e, &key)), None);
                    backoff = next_backoff(backoff, Duration::ZERO);
                    if !wait_draining(&rx, &mut header, backoff, &stop) {
                        break;
                    }
                    continue;
                }
            }
        } else {
            None
        };
        let p = match Publisher::connect_stoppable(&target, &key, Duration::from_secs(5), tls, Some(&s.sock), Some(&stop)) {
            Ok(p) => p,
            Err(e) => {
                // that connection's socket goes now (the server sees the end at once, not at the next try)
                s.end_connection(false);
                if stop.load(Ordering::Acquire) {
                    break;
                }
                // the server said no: said, and not tried again (no reconnection counted)
                if let Some(why) = refused_for_good(&e, &mut refusals) {
                    set("stopped", Some(redact(&why, &key)), None);
                    break;
                }
                s.tries.fetch_add(1, Ordering::Relaxed);
                let why = redact(&crate::rtmp::said(&e), &key);
                if been_live {
                    s.reconnects.fetch_add(1, Ordering::Relaxed);
                    eprintln!("live: reconnecting to {}: {why}", target.host);
                }
                set("reconnecting", Some(why), None);
                backoff = next_backoff(backoff, Duration::ZERO);
                if !wait_draining(&rx, &mut header, backoff, &stop) {
                    break;
                }
                continue;
            }
        };
        refusals = 0;
        let up = Instant::now();
        // what the server confirmed counts from here (not the handshake), and the socket holds little unsent: what
        // waits stays in the queue, where it is measured and dropped when stale, not in the kernel's
        s.on_the_air();
        s.sent_ms.store(NOTHING_SENT, Ordering::Relaxed);
        set("live", None, Some(up));
        been_live = true;
        let mut sent_headers = false;
        let mut base_ms: Option<u32> = None;
        // the time (on this connection) of the last frame or sound sent
        let mut last_ms = 0u32;
        // the connection lives in this block only: whatever ends it, it is closed before any wait (the platform sees
        // the end at once)
        let result: std::io::Result<()> = {
            let mut p = p;
            let r = (|| loop {
                if stop.load(Ordering::Acquire) {
                    return Ok(());
                }
                if !sent_headers {
                    if let Some((meta, video, audio)) = &header {
                        p.metadata(meta)?;
                        p.video(0, video)?;
                        if let Some(a) = audio {
                            p.audio(0, a)?;
                        }
                        sent_headers = true;
                    }
                }
                let out = match rx.recv_timeout(Duration::from_millis(250)) {
                    Ok(o) => o,
                    Err(RecvTimeoutError::Timeout) => continue,
                    Err(_) => return Ok(()),
                };
                if stop.load(Ordering::Acquire) {
                    return Ok(());
                }
                // media made stale (the governor stepped down, or the live went out too late): not sent, and counted as
                // lost; the next frame sent is a keyframe
                match &out {
                    Out::Video { ms, .. } if *ms < s.flush_before_ms.load(Ordering::Relaxed) => {
                        s.dropped.fetch_add(1, Ordering::Relaxed);
                        s.stale.fetch_add(1, Ordering::Relaxed);
                        continue;
                    }
                    Out::Audio { ms, .. } if *ms < s.flush_before_ms.load(Ordering::Relaxed) => {
                        s.dropped_audio.fetch_add(1, Ordering::Relaxed);
                        continue;
                    }
                    _ => {}
                }
                // (the video's time only: the sound comes out of the mixer and the AAC encoder a little later, and the
                // wait is measured against the frames offered)
                let media_ms = match &out {
                    Out::Video { ms, .. } => Some(*ms),
                    Out::Audio { .. } | Out::Header { .. } => None,
                };
                let at = on_this_connection(&out, sent_headers, &mut base_ms);
                let n = match (out, at) {
                    // a new video track while on the air (the governor's live: another size or rate): its header
                    // goes now, at this moment of the connection (the sound's stays), and the socket's unsent bytes
                    // follow the new rate
                    (Out::Header { meta, video, audio }, _) if sent_headers && base_ms.is_some() => {
                        p.video(last_ms, &video)?;
                        header = Some((meta, video, audio));
                        if let Some(sock) = lock(&s.sock).as_ref() {
                            set_send_buffer(sock, s.nominal_kbps.load(Ordering::Relaxed));
                        }
                        0
                    }
                    (Out::Header { meta, video, audio }, _) => {
                        header = Some((meta, video, audio));
                        sent_headers = false;
                        0
                    }
                    (Out::Video { body, .. }, Some(ms)) => {
                        p.video(ms, body.as_slice())?;
                        last_ms = ms;
                        s.frames.fetch_add(1, Ordering::Relaxed);
                        body.as_slice().len()
                    }
                    (Out::Audio { body, .. }, Some(ms)) => {
                        p.audio(ms, body.as_slice())?;
                        last_ms = last_ms.max(ms);
                        body.as_slice().len()
                    }
                    _ => 0,
                };
                if n > 0 {
                    s.sent.fetch_add(n as u64, Ordering::Relaxed);
                    if let Some(m) = media_ms {
                        s.sent_ms.store(m, Ordering::Relaxed);
                    }
                }
            })();
            if r.is_ok() && !stop.load(Ordering::Acquire) {
                p.close();
            }
            r
        };
        // what this connection's server confirmed is kept; its socket goes
        s.end_connection(true);
        match result {
            Ok(()) => break,
            Err(e) if stop.load(Ordering::Acquire) => {
                let _ = e;
                break;
            }
            Err(e) => {
                let why = redact(&crate::rtmp::said(&e), &key);
                eprintln!("live: lost the air at {}, reconnecting: {why}", target.host);
                // (counted before the state says it: whoever sees "reconnecting" sees the count too)
                s.reconnects.fetch_add(1, Ordering::Relaxed);
                set("reconnecting", Some(why), None);
                backoff = next_backoff(backoff, up.elapsed());
                if !wait_draining(&rx, &mut header, backoff, &stop) {
                    break;
                }
            }
        }
    }
    s.end_connection(false);
    let error = lock(&s.state).1.clone();
    *lock(&s.state) = ("stopped", error, None);
    s.kbps.store(0, Ordering::Relaxed);
}

#[cfg(test)]
mod tests {
    /// The hub sees the end of the live at once, also while frames keep coming (its last message can be lost on a full
    /// queue).
    #[test]
    fn the_hub_ends_while_frames_keep_coming() {
        let (rv, _) = mpsc::sync_channel(1);
        let (rp, _) = mpsc::sync_channel(1);
        let dest = Destination { name: "Nada".into(), url: "rtmp://127.0.0.1:1/live".into(), key: "k".into() };
        let live = Live::start(vec![dest], 0, rv, rp).unwrap();
        let tap = live.tap();
        let feeding = Arc::new(AtomicBool::new(true));
        let f2 = feeding.clone();
        let feeder = std::thread::spawn(move || {
            let mut pts = 0;
            while f2.load(Ordering::Acquire) {
                let _ = tap.try_send(LiveIn::Video { body: vec![1; 64], pts_ns: pts, key: pts == 0 });
                pts += 5_000_000;
                std::thread::sleep(Duration::from_millis(5));
            }
        });
        std::thread::sleep(Duration::from_millis(300));
        let t0 = Instant::now();
        live.stop();
        let took = t0.elapsed();
        feeding.store(false, Ordering::Release);
        let _ = feeder.join();
        assert!(took < Duration::from_millis(1500), "the hub ended at once, not at the end of the wait: {took:?}");
    }

    /// The wait between tries is only its own length, however much keeps coming meanwhile (the newest header is kept);
    /// the end of the live ends it at once.
    #[test]
    fn the_wait_between_tries_is_only_what_is_left() {
        let (tx, rx) = mpsc::sync_channel::<Out>(64);
        let feeder = std::thread::spawn(move || {
            for i in 0..80u8 {
                let h = Out::Header { meta: Arc::new(vec![i]), video: Arc::new(vec![]), audio: None };
                if tx.send(h).is_err() {
                    return;
                }
                std::thread::sleep(Duration::from_millis(20));
            }
        });
        let (stop, mut header) = (AtomicBool::new(false), None);
        let t0 = Instant::now();
        assert!(wait_draining(&rx, &mut header, Duration::from_millis(300), &stop), "not stopped");
        let took = t0.elapsed();
        assert!(took >= Duration::from_millis(290) && took < Duration::from_millis(600), "waited {took:?}");
        assert!(header.is_some_and(|(m, _, _)| m[0] > 0), "the newest header is kept");
        stop.store(true, Ordering::Release);
        let t0 = Instant::now();
        assert!(!wait_draining(&rx, &mut None, Duration::from_secs(5), &stop));
        assert!(t0.elapsed() < Duration::from_millis(200), "the end of the live ends the wait");
        drop(rx);
        let _ = feeder.join();
    }

    use super::*;

    fn tone(v: f32) -> Vec<f32> {
        vec![v; SLOT_SAMPLES]
    }

    #[test]
    fn the_mixer_sums_tracks_by_time_and_fills_holes() {
        let mut m = Mixer::new(2);
        let mut got: Vec<(u64, f32)> = Vec::new();
        m.add(0, &tone(0.25));
        m.ready(&mut |p, s| got.push((p, s[0])));
        assert!(got.is_empty(), "waits for the other track");
        m.add(0, &tone(0.5));
        m.ready(&mut |p, s| got.push((p, s[0])));
        assert_eq!(got, [(0, 0.75)]);
        // the second track stops: after the lag the first one's slots go alone; a hole becomes silence
        got.clear();
        for k in 2..14u64 {
            m.add(k * SLOT_NS, &tone(0.1));
        }
        m.ready(&mut |p, s| got.push((p / SLOT_NS, s[0])));
        assert_eq!(got.first(), Some(&(1, 0.0)), "the missing 20 ms is silence");
        assert_eq!(got.get(1), Some(&(2, 0.1)));
        assert!(got.windows(2).all(|w| w[1].0 == w[0].0 + 1), "in order, no holes: {got:?}");
        // a loud sum is clamped
        let mut m = Mixer::new(2);
        m.add(0, &tone(0.9));
        m.add(0, &tone(0.9));
        let mut peak = 0.0;
        m.ready(&mut |_, s| peak = s[0]);
        assert_eq!(peak, 1.0);
        // late sound (its moment went out) is left out
        m.add(0, &tone(0.3));
        assert!(m.slots.is_empty());
    }

    #[test]
    fn the_wait_grows_unless_the_live_stayed_up() {
        let s = Duration::from_secs;
        assert_eq!(next_backoff(Duration::from_millis(500), Duration::ZERO), s(1));
        assert_eq!(next_backoff(s(1), Duration::ZERO), s(2));
        assert_eq!(next_backoff(s(16), s(5)), s(30), "a connection that dropped at once does not reset it");
        assert_eq!(next_backoff(s(30), Duration::ZERO), s(30));
        assert_eq!(next_backoff(s(30), s(61)), s(1), "a minute on the air starts over");
    }

    #[test]
    fn the_key_is_taken_out_of_what_the_server_says() {
        assert_eq!(redact("publish live/abc-123 refused", "abc-123"), "publish live/••• refused");
        assert!(!redact(&"x".repeat(1000), "k").is_empty());
        assert!(redact(&"y".repeat(1000), "key").chars().count() <= 300);
        assert_eq!(redact("a b", ""), "a b");
    }

    /// The rate is what went out over the last 2 s (none from a single look), and a send blocked on the server shows
    /// none; the frames lost are said for the last 10 s.
    #[test]
    fn the_rate_is_what_went_out_lately_and_a_blocked_send_shows_none() {
        let mut g = Gauge::default();
        let t0 = Instant::now();
        let at = |ms: u64| t0 + Duration::from_millis(ms);
        assert_eq!(g.look(at(0), 0, 0), (0, 0));
        assert_eq!(g.look(at(250), 3_750, 0).0, 0, "a quarter of a second is not a rate yet");
        // 15 kB a second: 120 kbit/s
        let mut kbps = 0;
        for k in 2..=12u64 {
            kbps = g.look(at(k * 250), k * 3_750, 0).0;
        }
        assert!((115..=125).contains(&kbps), "{kbps}");
        assert!((115..=125).contains(&g.drain_kbps), "the drain over what there is: {}", g.drain_kbps);
        // nothing more goes out (a send blocked on the server): the rate falls to nothing within the window
        let mut last = (0, 0);
        for k in 13..=24u64 {
            last = g.look(at(k * 250), 12 * 3_750, 5);
        }
        assert_eq!(last, (0, 5), "no rate, and the 5 frames lost lately");
        assert!(g.drain_kbps > 0, "a stall of 3 s: what waits still drains at the rate of the last 10 s");
        for k in 25..=70u64 {
            last = g.look(at(k * 250), 12 * 3_750, 5);
        }
        assert_eq!(last.1, 0, "frames lost more than 10 s ago are not said");
    }

    /// The words for a slow network: the frames left out lately, or how late it goes out.
    #[test]
    fn a_slow_network_is_said_in_words() {
        assert_eq!(slow_words(3400, 0), cast_core::trf("The network is slower than the live: it goes out {s} s late", &[("s", "3".into())]));
        assert_eq!(
            slow_words(9000, 42),
            cast_core::trf("The network is slower than the live: {n} frames left out in the last 10 s", &[("n", "42".into())])
        );
    }

    /// A server's refusal: a sure one stops at once, a connection closed before the stream was taken stops at the
    /// third in a row, the network's errors never (and they start the count over).
    #[test]
    fn a_refused_stream_stops_and_a_network_that_drops_does_not() {
        use crate::rtmp::{Refused, Stage};
        use std::io::{Error, ErrorKind};
        let closed = || Error::new(ErrorKind::UnexpectedEof, Refused { stage: Stage::Publish, sure: false, said: String::new() });
        let sure = Error::new(ErrorKind::PermissionDenied, Refused { stage: Stage::Publish, sure: true, said: "NetStream.Publish.BadName".into() });
        let mut n = 0;
        assert!(refused_for_good(&sure, &mut n).is_some_and(|w| w.contains("NetStream.Publish.BadName")));
        assert!(refused_for_good(&closed(), &mut n).is_none());
        assert!(refused_for_good(&closed(), &mut n).is_none());
        assert!(refused_for_good(&Error::from(ErrorKind::ConnectionRefused), &mut n).is_none(), "the network's");
        assert_eq!(n, 0, "starts the count over");
        assert!(refused_for_good(&closed(), &mut n).is_none());
        assert!(refused_for_good(&closed(), &mut n).is_none());
        let said = refused_for_good(&closed(), &mut n).expect("the third in a row");
        assert_eq!(
            said,
            cast_core::trf(
                "key refused: the server closed the connection {n} times before taking the stream (check the stream key)",
                &[("n", "3".into())]
            )
        );
        for _ in 0..50 {
            assert!(refused_for_good(&Error::from(ErrorKind::TimedOut), &mut n).is_none(), "a network that drops is tried for ever");
        }
    }

    #[test]
    fn keys_and_addresses_are_checked_and_the_key_is_never_shown() {
        let (rv, _) = mpsc::sync_channel(1);
        let (rp, _) = mpsc::sync_channel(1);
        let d = |url: &str, key: &str| Destination { name: "YouTube".into(), url: url.into(), key: key.into() };
        assert!(Live::start(vec![d("rtmp://a/live", "")], 0, rv.clone(), rp.clone()).is_err());
        assert!(Live::start(vec![d("rtmp://a/live", "a b")], 0, rv.clone(), rp.clone()).is_err());
        assert!(Live::start(vec![d("https://a/live", "k")], 0, rv.clone(), rp.clone()).is_err());
        assert!(Live::start(Vec::new(), 0, rv, rp).is_err());
        assert!(!format!("{:?}", d("rtmp://a/live", "secret-key")).contains("secret-key"));
    }

    /// Per frame of video and 20 ms of sound, once warm, the hub allocates nothing — except to grow a pool when a burst
    /// needs more bodies than it ever had: an AAC encoder starved by a busy machine hands many frames at once (seen with
    /// a load of 25: 58 allocations, the sound pool going past its 32). Counted exactly: a new body is its Arc and its
    /// Vec (made with room for any frame, [`a_body_made_in_a_burst_holds_any_later_frame`]), and the pool's list may
    /// double. The pool keeps those bodies: the next burst of that size allocates nothing. The AAC encoder's own calls
    /// are counted apart: their buffers are GStreamer's, and the one thing they allocate is the encoder's setup the
    /// first time a frame comes out (its AudioSpecificConfig), inside the window only when a busy machine kept the
    /// encoder from answering during the warm-up ([`an_encoder_answering_late_allocates_only_its_setup`]).
    #[test]
    fn the_hub_allocates_nothing_per_frame() {
        for tracks in [0, 1] {
            let w = hub_allocations(tracks, false);
            assert!(w.got >= 2000, "every frame reached both destinations: {}", w.got);
            assert_eq!(
                w.made - w.encoder,
                2 * w.grown + w.doubled,
                "the hub's allocations in 1000 frames of video and {tracks} sound tracks (AAC encoder there: {}): pools grew by \
                 {} bodies, their lists doubled {} times; the encoder's: {} (its first frame in the window: {})",
                w.aac,
                w.grown,
                w.doubled,
                w.encoder,
                w.first_frame_inside
            );
            assert_eq!(w.encoder, u64::from(w.first_frame_inside), "the encoder's allocations once warm");
        }
    }

    /// A machine so busy the AAC encoder had not answered during the warm-up: its first frame comes out inside the
    /// window. Made certain here (a warm hub gets a new encoder that has not answered yet, and the window lasts until it
    /// does): the hub's allocations are still only its pools growing, and the encoder's exactly its setup (one).
    #[test]
    fn an_encoder_answering_late_allocates_only_its_setup() {
        let w = hub_allocations(1, true);
        assert!(w.aac && w.first_frame_inside, "the new encoder answered inside the window");
        assert_eq!(w.made - w.encoder, 2 * w.grown + w.doubled, "the hub's (pools grew by {}, doubled {})", w.grown, w.doubled);
        assert_eq!(w.encoder, 1, "the encoder's setup");
    }

    /// A body made while a burst held every other one is made with room for any frame the pool has carried or is made
    /// for: used again for a bigger frame it never grows (it used to be only as big as its first frame: under load, a
    /// burst of small AAC frames grew the sound pool during the warm-up, and those bodies grew again for bigger frames,
    /// 4 allocations in 1000 frames with the pool not growing, round 22).
    #[test]
    fn a_body_made_in_a_burst_holds_any_later_frame() {
        // the sound's pool (room for the biggest AAC frame from the start) and the video's (none: as big as a frame got)
        for (pool, small, big) in [(Bodies::with(2, 1600), 10, 1538), (Bodies::default(), 20_000, 60_000)] {
            let mut pool = pool;
            // a big frame once (a keyframe), then a burst: three bodies held at once, the third new, all small frames
            drop(pool.take(|v| v.resize(big, 0)));
            let mut held = Vec::with_capacity(3);
            for _ in 0..3 {
                held.push(pool.take(|v| v.resize(small, 1)));
            }
            held.clear();
            assert_eq!(pool.len(), 3);
            // then every body again, for big frames
            let before = crate::counting::allocations();
            for _ in 0..3 {
                held.push(pool.take(|v| v.resize(big, 2)));
            }
            assert_eq!(crate::counting::allocations() - before, 0, "a body grew again ({small} then {big} bytes)");
            assert!(held.iter().all(|b| b.len() == big));
        }
    }

    /// A caption goes out as CEA-608 pairs in an SEI before the first slice of the frames that follow, one pair each
    /// 1/30 s (every other frame at 60), the same body for every destination; once it is queued, no frame allocates.
    #[test]
    fn a_caption_goes_in_the_frames_that_follow_without_allocating() {
        let (rv, back_v) = mpsc::sync_channel(64);
        let (rp, _back_p) = mpsc::sync_channel(64);
        let (tx, rx) = mpsc::sync_channel::<Out>(DEST_QUEUE);
        let mut hub = Hub::new(vec![DestOut::new(tx, Arc::new(DestShared::default()))], 0, rv, rp);
        // an avcC with 4-byte lengths, 60 frames a second
        hub.handle(LiveIn::Header { avcc: vec![1, 0x64, 0, 0x1F, 0xFF, 0xE1], width: 1280, height: 720, fps: 60, kbps: 4000 });
        let _ = rx.try_iter().count();
        let slice = [&[0x27u8, 1, 0, 0, 0][..], &[0, 0, 0, 4, 0x41, 1, 2, 3]].concat();
        let mut video = slice.clone();
        let mut frame = |hub: &mut Hub, k: u64| -> Option<bool> {
            video.clear();
            video.extend_from_slice(&slice);
            hub.handle(LiveIn::Video { body: std::mem::take(&mut video), pts_ns: k * 16_666_667, key: false });
            video = back_v.try_recv().expect("the buffer came back");
            let out = rx.try_iter().next()?;
            let Out::Video { body, .. } = out else { return None };
            let sei = body.windows(4).position(|w| w == b"GA94");
            // the SEI's length prefix and header right after the FLV header, the slice whole after it
            Some(sei.is_some_and(|i| body[9] == 0x06 && body.ends_with(&slice[5..]) && i > 9))
        };
        assert_eq!(frame(&mut hub, 0), Some(false), "no caption: the frame as it was");
        hub.handle(LiveIn::Caption { text: "Que porra é essa, o jogo travou bem na hora do gol. ".repeat(3), top: false, hushes: 0 });
        let waiting = hub.captions.waiting();
        let with: Vec<bool> = (1..=40).map(|k| frame(&mut hub, k).unwrap()).collect();
        assert_eq!(with.iter().filter(|w| **w).count(), 20, "every other frame at 60 a second: {with:?}");
        let before = crate::counting::allocations();
        for k in 41..=140 {
            frame(&mut hub, k);
        }
        assert_eq!(crate::counting::allocations() - before, 0, "a frame with a caption's pair allocates nothing");
        assert_eq!(hub.captions.waiting(), waiting - 70);
    }

    /// A governed live's captions go in its own encoder's frames, at every rung (a new header each time), never spent on the
    /// recording's frames, which it does not send; and in the recording's if its own encoder fails.
    #[test]
    fn a_caption_goes_in_the_frames_of_the_lives_own_encoder() {
        let (rv, back_v) = mpsc::sync_channel(64);
        let (rp, _back_p) = mpsc::sync_channel(64);
        let (tx, rx) = mpsc::sync_channel::<Out>(DEST_QUEUE);
        let gov = crate::live_encoder::GovShared::new(crate::governor::ladder(1280, 720, 60, 4000, crate::governor::Keep::Sharpness));
        let outs = vec![DestOut::new(tx, Arc::new(DestShared::default()))];
        let mut hub = Hub { governed: Some(Governed::new(gov)), ..Hub::new(outs, 0, rv, rp) };
        let avcc = || vec![1, 0x64, 0, 0x1F, 0xFF, 0xE1];
        hub.handle(LiveIn::Header { avcc: avcc(), width: 1280, height: 720, fps: 60, kbps: 4000 });
        let slice = [&[0x17u8, 1, 0, 0, 0][..], &[0, 0, 0, 4, 0x65, 1, 2, 3]].concat();
        let (own_tx, _own_rx) = mpsc::sync_channel(64);
        hub.handle(LiveIn::Caption { text: "uma legenda comprida o bastante para todos os degraus ".repeat(4), top: false, hushes: 0 });
        let mut ns = 0;
        // (the frames sent that carry a pair, of those sent) after a second of each encoder's frames
        let mut second = |hub: &mut Hub, fps: u64| {
            for _ in 0..fps {
                ns += 1_000_000_000 / fps;
                hub.handle(LiveIn::Video { body: slice.clone(), pts_ns: ns, key: true });
                let _ = back_v.try_recv();
                hub.handle(LiveIn::OwnVideo { body: slice.clone(), pts_ns: ns, key: true });
            }
            let sent: Vec<bool> = rx
                .try_iter()
                .filter_map(|o| if let Out::Video { body, .. } = o { Some(body.windows(4).any(|w| w == b"GA94")) } else { None })
                .collect();
            (sent.iter().filter(|s| **s).count() as u64, sent.len() as u64)
        };
        for (fps, height) in [(60u32, 720u32), (30, 720), (20, 480), (15, 360)] {
            let before = hub.captions.waiting() as u64;
            hub.handle(LiveIn::OwnHeader { avcc: avcc(), width: 640, height, fps, kbps: 1000, recycle: own_tx.clone() });
            let (with, sent) = second(&mut hub, u64::from(fps));
            assert_eq!(sent, u64::from(fps), "one frame each, its own encoder's");
            assert!(with >= u64::from(fps.min(30)) - 1, "{fps} frames a second: a pair in {with}");
            assert_eq!(before - hub.captions.waiting() as u64, with, "every pair taken went out");
        }
        hub.handle(LiveIn::OwnFailed { why: "o codificador parou".into() });
        let (with, sent) = second(&mut hub, 30);
        assert!(with >= 29 && sent == 30, "the recording's frames carry them now: {with} of {sent}");
    }

    /// Hushed (a pause, a live beginning): the caption going out stops and is erased, one let through before and still on
    /// its way is dropped; the next one goes out.
    #[test]
    fn hushed_the_captions_said_before_do_not_go_out() {
        let (rv, back_v) = mpsc::sync_channel(64);
        let (rp, _back_p) = mpsc::sync_channel(64);
        let mut hub = Hub::new(Vec::new(), 0, rv, rp);
        let slice = [&[0x27u8, 1, 0, 0, 0][..], &[0, 0, 0, 4, 0x41, 1, 2, 3]].concat();
        let mut k = 0;
        let mut frames = |hub: &mut Hub, n: u64| {
            for _ in 0..n {
                hub.handle(LiveIn::Video { body: slice.clone(), pts_ns: k * 33_366_667, key: false });
                let _ = back_v.try_recv();
                k += 1;
            }
        };
        let caption = |hushes| LiveIn::Caption { text: "dito antes da pausa".into(), top: false, hushes };
        hub.handle(caption(0));
        frames(&mut hub, 5);
        assert!(hub.captions.waiting() > 4, "going out");
        hub.hushes.fetch_add(1, Ordering::AcqRel);
        // let through before the hush, it reaches the hub after it
        hub.handle(caption(0));
        assert_eq!(hub.captions.waiting(), cast_mux::cea608::ERASE_PAIRS, "only the erasing is left to send");
        frames(&mut hub, 40);
        assert_eq!(hub.captions.waiting(), 0);
        hub.handle(caption(1));
        assert!(hub.captions.waiting() > 10, "said since: it goes out");
        // and with no caption after it, the next frame sees the hush
        hub.hushes.fetch_add(1, Ordering::AcqRel);
        frames(&mut hub, 1);
        assert_eq!(hub.captions.waiting(), cast_mux::cea608::ERASE_PAIRS - 1);
    }

    /// The captions track read back by a real decoder: an H.264 stream made by ffmpeg (libx264) goes through the hub with
    /// two captions, the hub's output becomes an FLV file, and ffmpeg's own closed-caption decoder (`cc_dec`, through
    /// `movie=…[out+subcc]`) finds both, with their accents and swearing, in order. Run by hand (needs ffmpeg with
    /// libx264): `cargo test -p cast-engine --lib -- --ignored --nocapture ffmpeg_reads_the_captions_track`.
    #[test]
    #[ignore = "needs ffmpeg with libx264"]
    fn ffmpeg_reads_the_captions_track() {
        let dir = std::env::temp_dir().join(format!("kalango-cast-cc-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let (src, out, srt) = (dir.join("src.flv"), dir.join("cc.flv"), dir.join("cc.srt"));
        let made = std::process::Command::new("ffmpeg")
            .args(["-v", "error", "-y", "-f", "lavfi", "-i", "testsrc2=size=640x360:rate=30:duration=12"])
            .args(["-c:v", "libx264", "-preset", "ultrafast", "-bf", "0", "-g", "60", "-pix_fmt", "yuv420p"])
            .arg(&src)
            .status()
            .expect("ffmpeg");
        assert!(made.success());
        // its FLV video tags: the sequence header (avcC) and the frames, as the recorder hands them
        let flv = std::fs::read(&src).unwrap();
        let (mut avcc, mut frames) = (None, Vec::new());
        let mut i = 13;
        while i + 11 <= flv.len() {
            let n = u32::from_be_bytes([0, flv[i + 1], flv[i + 2], flv[i + 3]]) as usize;
            let ms = u32::from_be_bytes([flv[i + 7], flv[i + 4], flv[i + 5], flv[i + 6]]);
            let body = &flv[i + 11..i + 11 + n];
            if flv[i] == 9 && body.len() > 5 {
                if body[1] == 0 {
                    avcc = Some(body[5..].to_vec());
                } else {
                    frames.push((body.to_vec(), u64::from(ms) * 1_000_000, body[0] >> 4 == 1));
                }
            }
            i += 11 + n + 4;
        }
        let (rv, back_v) = mpsc::sync_channel(64);
        let (rp, _back_p) = mpsc::sync_channel(64);
        let (tx, rx) = mpsc::sync_channel::<Out>(DEST_QUEUE);
        let mut hub = Hub::new(vec![DestOut::new(tx, Arc::new(DestShared::default()))], 0, rv, rp);
        hub.handle(LiveIn::Header { avcc: avcc.expect("the avcC"), width: 640, height: 360, fps: 30, kbps: 2000 });
        let mut file = cast_mux::flv::FlvFile::new(std::fs::File::create(&out).unwrap(), false).unwrap();
        let said = ["Que porra é essa, o jogo travou bem na hora do gol!", "Ação à vista: até amanhã, pessoal."];
        for (k, (body, pts, key)) in frames.into_iter().enumerate() {
            match k {
                30 => hub.handle(LiveIn::Caption { text: said[0].into(), top: false, hushes: 0 }),
                200 => hub.handle(LiveIn::Caption { text: said[1].into(), top: true, hushes: 0 }),
                _ => {}
            }
            hub.handle(LiveIn::Video { body, pts_ns: pts, key });
            let _ = back_v.try_recv();
            for o in rx.try_iter() {
                match o {
                    Out::Header { meta, video, .. } => {
                        file.tag(18, 0, &meta).unwrap();
                        file.tag(9, 0, &video).unwrap();
                    }
                    Out::Video { ms, body, .. } => file.tag(9, ms, &body).unwrap(),
                    Out::Audio { .. } => {}
                }
            }
        }
        drop(file);
        let read = std::process::Command::new("ffmpeg")
            .args(["-v", "error", "-y", "-f", "lavfi", "-i"])
            .arg(format!("movie={}[out0+subcc]", out.display()))
            .args(["-map", "0:1"])
            .arg(&srt)
            .status()
            .expect("ffmpeg");
        assert!(read.success());
        let text = std::fs::read_to_string(&srt).unwrap();
        eprintln!("{text}");
        // the text without the decoder's own marks: the font, the place ({\an7}) and the hard spaces of the centring
        let mut plain = String::new();
        let mut skip = None;
        for c in text.replace("\\h", " ").chars() {
            match (skip, c) {
                (None, '<') => skip = Some('>'),
                (None, '{') => skip = Some('}'),
                (Some(end), c) if c == end => skip = None,
                (Some(_), _) => {}
                (None, c) => plain.push(c),
            }
        }
        let flat = plain.split_whitespace().collect::<Vec<_>>().join(" ");
        let (a, b) = (flat.find(said[0]).expect("the first caption"), flat.find(said[1]).expect("the second caption"));
        assert!(a < b, "in order");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// What [`hub_allocations`] saw in its window.
    struct Window {
        /// Allocations in the window, all of them and those inside the AAC encoder's calls.
        made: u64,
        encoder: u64,
        /// Messages the destinations got.
        got: usize,
        aac: bool,
        /// Bodies the pools grew by, and how many times their lists doubled.
        grown: u64,
        doubled: u64,
        /// The encoder's first frame came out inside the window (it had not during the warm-up).
        first_frame_inside: bool,
    }

    /// The allocations the hub makes in 1000 frames once warm (all, and inside the encoder's calls), the messages the
    /// destinations got, whether the AAC encoder was there, how its pools grew meanwhile, and whether the encoder's
    /// first frame came out inside the window. The sound changes from frame to frame (silence, quiet and loud noise), so
    /// the AAC frames do too; with `late_encoder` a new encoder takes over just before the window.
    fn hub_allocations(tracks: usize, late_encoder: bool) -> Window {
        let (rv, back_v) = mpsc::sync_channel(64);
        let (rp, back_p) = mpsc::sync_channel(64);
        let (mut queues, mut outs) = (Vec::new(), Vec::new());
        for _ in 0..2 {
            let (tx, rx) = mpsc::sync_channel::<Out>(DEST_QUEUE);
            outs.push(DestOut::new(tx, Arc::new(DestShared::default())));
            queues.push(rx);
        }
        let mut hub = Hub::new(outs, tracks, rv, rp);
        let aac = hub.aac.is_some();
        let (mut video, mut pcm) = (vec![0x27u8; 30_000], vec![0.0f32; SLOT_SAMPLES]);
        let mut seed = 0x2545_f491_u32;
        // a frame of video and 20 ms of sound; the recorder takes its buffers back (its pools), and each destination
        // sends what it got (dropping it): how many messages the destinations got
        let mut frame = |hub: &mut Hub, k: u64| {
            let loud = [0.0, 0.02, 0.3, 0.1][(k / 7 % 4) as usize];
            for v in pcm.iter_mut() {
                seed ^= seed << 13;
                seed ^= seed >> 17;
                seed ^= seed << 5;
                *v = (seed as f32 / u32::MAX as f32 * 2.0 - 1.0) * loud;
            }
            hub.handle(LiveIn::Video { body: std::mem::take(&mut video), pts_ns: k * 20_000_000, key: k.is_multiple_of(50) });
            hub.handle(LiveIn::Pcm { track: 0, pts_ns: k * 20_000_000, pcm: std::mem::take(&mut pcm) });
            video = back_v.try_recv().expect("the video buffer came back");
            pcm = back_p.try_recv().expect("the sound buffer came back");
            queues.iter().map(|q| q.try_iter().count()).sum::<usize>()
        };
        // warm: 300 frames, and the encoder's first frames out (it runs on its own thread; a busy machine may keep it
        // waiting a long while)
        let mut k = 0;
        let until = std::time::Instant::now() + Duration::from_secs(60);
        while k < 300 || (aac && hub.aac.as_ref().is_some_and(|a| a.config().is_none()) && std::time::Instant::now() < until) {
            frame(&mut hub, k);
            k += 1;
            if k >= 300 {
                std::thread::sleep(Duration::from_millis(1));
            }
        }
        let pools = |hub: &Hub| (hub.video_bodies.len() + hub.audio_bodies.len()) as u64;
        let rooms = |hub: &Hub| [hub.video_bodies.room(), hub.audio_bodies.room()];
        if late_encoder {
            hub.aac = Some(cast_encode::aac::AacEncoder::new(128_000).expect("an AAC encoder"));
        }
        let unanswered = |hub: &Hub| hub.aac.as_ref().is_some_and(|a| a.config().is_none());
        let first_frame_inside = unanswered(&hub);
        let (before, held, room, encoder) = (crate::counting::allocations(), pools(&hub), rooms(&hub), hub.encoder_allocations);
        // 1000 frames, and on until the encoder answered (when it had not yet)
        let (mut got, end) = (0, k + 1000);
        let until = std::time::Instant::now() + Duration::from_secs(60);
        while k < end || (first_frame_inside && unanswered(&hub) && std::time::Instant::now() < until) {
            got += frame(&mut hub, k);
            k += 1;
            if k >= end {
                std::thread::sleep(Duration::from_millis(1));
            }
        }
        let made = crate::counting::allocations() - before;
        // a list growing one at a time doubles (at least 4)
        let doubled = room
            .iter()
            .zip(rooms(&hub))
            .map(|(&from, to)| {
                let (mut c, mut n) = (from, 0);
                while c < to {
                    c = (c * 2).max(4);
                    n += 1;
                }
                n
            })
            .sum();
        Window { made, encoder: hub.encoder_allocations - encoder, got, aac, grown: pools(&hub) - held, doubled, first_frame_inside }
    }

    /// A connection's live starts at a keyframe (once the headers went out), at time 0 on it; the sound before that
    /// keyframe is left out, and the sound after it follows the same clock.
    #[test]
    fn a_connection_starts_at_a_keyframe() {
        let video = |ms: u32, key: bool| Out::Video { ms, key, body: Arc::new(vec![1]) };
        let audio = |ms: u32| Out::Audio { ms, body: Arc::new(vec![2]) };
        let mut base = None;
        assert_eq!(on_this_connection(&video(0, true), false, &mut base), None, "before the headers");
        assert_eq!(base, None);
        assert_eq!(on_this_connection(&video(16, false), true, &mut base), None, "not a keyframe: not the start");
        assert_eq!(on_this_connection(&audio(20), true, &mut base), None, "sound before the start");
        assert_eq!(on_this_connection(&video(33, true), true, &mut base), Some(0), "the keyframe starts it");
        assert_eq!(on_this_connection(&audio(40), true, &mut base), Some(7));
        assert_eq!(on_this_connection(&audio(30), true, &mut base), None, "sound from before the start");
        assert_eq!(on_this_connection(&video(50, false), true, &mut base), Some(17), "then every frame");
    }

    /// A hole in the sound (a track that missed a few frames) is filled with silence, so the AAC time stays right;
    /// a long one (over a second: a pause) is not, the sound just starts again.
    #[test]
    fn short_holes_in_the_sound_are_silence_long_ones_a_new_start() {
        let mut m = Mixer::new(1);
        let mut out = Vec::new();
        for slot in [0u64, 1, 2, 30, 31, 200] {
            m.add(slot * SLOT_NS, &vec![0.5; SLOT_SAMPLES]);
            m.ready(&mut |pts, pcm| out.push((pts / SLOT_NS, pcm[0])));
        }
        let silences = out.iter().filter(|(_, v)| *v == 0.0).count();
        assert_eq!(silences, 27, "slots 3 to 29 filled, nothing between 31 and 200: {out:?}");
        assert_eq!(out.iter().filter(|(_, v)| *v > 0.0).map(|(s, _)| *s).collect::<Vec<_>>(), [0, 1, 2, 30, 31, 200]);
    }

    #[test]
    fn a_full_destination_waits_for_the_next_keyframe() {
        let (tx, rx) = mpsc::sync_channel::<Out>(2);
        let shared = Arc::new(DestShared::default());
        let mut o = DestOut::new(tx, shared.clone());
        let body = || Arc::new(vec![1u8]);
        o.offer(Out::Video { ms: 0, key: true, body: body() });
        o.offer(Out::Video { ms: 16, key: false, body: body() });
        o.offer(Out::Video { ms: 33, key: false, body: body() });
        assert!(o.skip_to_key);
        drop(rx.try_recv());
        drop(rx.try_recv());
        o.offer(Out::Video { ms: 50, key: false, body: body() });
        assert!(rx.try_recv().is_err(), "a frame after a lost one is left out");
        o.offer(Out::Video { ms: 66, key: true, body: body() });
        assert!(matches!(rx.try_recv(), Ok(Out::Video { key: true, .. })));
        assert_eq!(shared.dropped.load(Ordering::Relaxed), 2);
    }

    #[test]
    fn a_shared_body_comes_back_once_everyone_is_done() {
        let mut bodies = Bodies::default();
        let first = bodies.take(|v| v.extend_from_slice(&[7; 100]));
        let held = first.clone();
        drop(first);
        let second = bodies.take(|v| v.extend_from_slice(&[8; 10]));
        assert_eq!(held.as_slice(), &[7; 100][..], "a body a destination still holds never changes");
        assert!(!Arc::ptr_eq(&held, &second));
        drop((held, second));
        let third = bodies.take(|v| v.push(9));
        assert_eq!(third.as_slice(), &[9]);
        assert_eq!(bodies.all.len(), 2, "the free one was used again, not a new one");
    }
}
