//! The live output: the recording's frames and sound go, as they are made, to one or more RTMP destinations.
//!
//! The hub thread mixes the sound tracks (20 ms frames by media time) into one stereo stream, encodes it to AAC once
//! and hands the same FLV bodies (shared, not copied) to each destination's thread. A destination that cannot keep up
//! drops video up to the next keyframe; one that loses its connection reconnects (1, 2, 4… up to 30 s). Neither ever
//! slows the recording: everything here is fed with `try_send`.

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender, SyncSender, TrySendError};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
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
}

/// The FLV video body of an MP4 sample, into a reused buffer.
pub fn video_body_into(sample: &[u8], key: bool, out: &mut Vec<u8>) {
    out.clear();
    out.extend_from_slice(&[if key { 0x17 } else { 0x27 }, 0x01, 0, 0, 0]);
    out.extend_from_slice(sample);
}

/// What a destination's thread is doing.
#[derive(Clone, Debug, Serialize)]
pub struct DestStatus {
    pub name: String,
    /// "connecting", "live", "reconnecting", "stopped".
    pub state: &'static str,
    pub error: Option<String>,
    pub sent_bytes: u64,
    pub kbps: u32,
    /// Frames left out because the connection could not keep up.
    pub dropped: u64,
    pub reconnects: u32,
    /// Seconds on the air (since the last connection).
    pub live_s: f64,
}

#[derive(Default)]
struct DestShared {
    state: Mutex<(&'static str, Option<String>, Option<Instant>)>,
    sent: AtomicU64,
    kbps: AtomicU32,
    dropped: AtomicU64,
    reconnects: AtomicU32,
}

/// A body shared by the destinations; whoever drops it last gives the buffer back.
struct Body {
    data: Option<Vec<u8>>,
    recycle: Option<Sender<Vec<u8>>>,
}

impl Drop for Body {
    fn drop(&mut self) {
        if let (Some(d), Some(r)) = (self.data.take(), self.recycle.as_ref()) {
            let _ = r.send(d);
        }
    }
}

impl Body {
    fn bytes(&self) -> &[u8] {
        self.data.as_deref().unwrap_or(&[])
    }
}

enum Out {
    Header { meta: Arc<Vec<u8>>, video: Arc<Vec<u8>>, audio: Option<Arc<Vec<u8>>> },
    Video { ms: u32, key: bool, body: Arc<Body> },
    Audio { ms: u32, body: Arc<Body> },
}

/// Messages a destination may hold (about 4 s at 60 frames and 47 AAC frames a second).
const DEST_QUEUE: usize = 512;
/// Messages the hub may hold from the recorder.
pub const HUB_QUEUE: usize = 1024;

pub struct Live {
    tx: SyncSender<LiveIn>,
    hub: Option<JoinHandle<()>>,
    names: Vec<String>,
    dests: Vec<Arc<DestShared>>,
    stop: Arc<AtomicBool>,
}

impl Live {
    /// Starts the hub and one thread per destination. `tracks`: the recording's sound tracks (0: no sound in the live).
    /// `recycle_video`/`recycle_pcm` give the buffers back to the recorder's pools.
    pub fn start(dests: Vec<Destination>, tracks: usize, recycle_video: Sender<Vec<u8>>, recycle_pcm: Sender<Vec<f32>>) -> Result<Live, String> {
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
            *lock(&s.state) = ("connecting", None, None);
            let (s2, stop2, key) = (s.clone(), stop.clone(), d.key.clone());
            threads.push(
                std::thread::Builder::new()
                    .name("cast-live-dest".into())
                    .spawn(move || destination(target, key, rx, s2, stop2))
                    .map_err(|e| e.to_string())?,
            );
            outs.push(DestOut { tx, skip_to_key: false, shared: s.clone() });
            shared.push(s);
        }
        let (tx, rx) = mpsc::sync_channel::<LiveIn>(HUB_QUEUE);
        let stop_hub = stop.clone();
        let hub = std::thread::Builder::new()
            .name("cast-live".into())
            .spawn(move || {
                hub(rx, outs, tracks, recycle_video, recycle_pcm, stop_hub);
                for t in threads {
                    let _ = t.join();
                }
            })
            .map_err(|e| e.to_string())?;
        Ok(Live { tx, hub: Some(hub), names: dests.into_iter().map(|d| d.name).collect(), dests: shared, stop })
    }

    /// Where the recorder hands frames and sound (never blocks: `try_send`).
    pub fn tap(&self) -> SyncSender<LiveIn> {
        self.tx.clone()
    }

    pub fn status(&self) -> Vec<DestStatus> {
        self.names
            .iter()
            .zip(&self.dests)
            .map(|(name, s)| {
                let (state, error, since) = lock(&s.state).clone();
                DestStatus {
                    name: name.clone(),
                    state,
                    error,
                    sent_bytes: s.sent.load(Ordering::Relaxed),
                    kbps: s.kbps.load(Ordering::Relaxed),
                    dropped: s.dropped.load(Ordering::Relaxed),
                    reconnects: s.reconnects.load(Ordering::Relaxed),
                    live_s: since.map(|t| t.elapsed().as_secs_f64()).unwrap_or(0.0),
                }
            })
            .collect()
    }

    /// Ends the live (each destination says goodbye to its server) and waits for its threads (bounded: the sockets'
    /// timeouts).
    pub fn stop(mut self) -> Vec<DestStatus> {
        self.stop.store(true, Ordering::Release);
        let (dead, _) = mpsc::sync_channel(1);
        drop(std::mem::replace(&mut self.tx, dead));
        if let Some(h) = self.hub.take() {
            let _ = h.join();
        }
        self.status()
    }
}

impl Drop for Live {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
    }
}

struct DestOut {
    tx: SyncSender<Out>,
    /// The queue was full: video waits for the next keyframe (the frames after a lost one could not be decoded).
    skip_to_key: bool,
    shared: Arc<DestShared>,
}

impl DestOut {
    fn offer(&mut self, out: Out) {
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
            Err(TrySendError::Full(o)) => {
                if matches!(o, Out::Video { .. }) {
                    self.shared.dropped.fetch_add(1, Ordering::Relaxed);
                    self.skip_to_key = true;
                }
            }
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

fn hub(
    rx: Receiver<LiveIn>,
    mut outs: Vec<DestOut>,
    tracks: usize,
    recycle_video: Sender<Vec<u8>>,
    recycle_pcm: Sender<Vec<f32>>,
    stop: Arc<AtomicBool>,
) {
    let mut mixer = Mixer::new(tracks);
    let mut aac = if tracks > 0 {
        match cast_encode::aac::AacEncoder::new(128_000) {
            Ok(a) => Some(a),
            Err(e) => {
                for o in &outs {
                    lock(&o.shared.state).1 = Some(e.0.clone());
                }
                None
            }
        }
    } else {
        None
    };
    // media time of the AAC encoder's first sample
    let mut audio_base_ns: Option<u64> = None;
    let mut audio_frames: Vec<(u64, Vec<u8>)> = Vec::new();
    fn pcm_in(mixer: &mut Mixer, aac: &mut Option<cast_encode::aac::AacEncoder>, base: &mut Option<u64>, frames: &mut Vec<(u64, Vec<u8>)>) {
        let Some(enc) = aac.as_mut() else { return };
        mixer.ready(&mut |pts, pcm| {
            base.get_or_insert(pts);
            let _ = enc.push(pcm);
        });
        while let Some((frame, pts)) = enc.pull() {
            frames.push((base.unwrap_or(0) + pts, frame));
        }
    }
    loop {
        let msg = match rx.recv_timeout(Duration::from_millis(250)) {
            Ok(m) => m,
            Err(RecvTimeoutError::Timeout) if !stop.load(Ordering::Acquire) => continue,
            Err(_) => break,
        };
        match msg {
            LiveIn::Header { avcc, width, height, fps, kbps } => {
                let meta = Arc::new(flv::metadata(width, height, f64::from(fps), f64::from(kbps), aac.is_some()));
                let video = Arc::new(flv::video_header(&avcc));
                let audio = aac.as_ref().map(|_| Arc::new(flv::audio_header(&flv::aac_lc_config(48_000, 2))));
                for o in &mut outs {
                    o.offer(Out::Header { meta: meta.clone(), video: video.clone(), audio: audio.clone() });
                }
            }
            LiveIn::Video { body, pts_ns, key } => {
                let body = Arc::new(Body { data: Some(body), recycle: Some(recycle_video.clone()) });
                let ms = (pts_ns / 1_000_000) as u32;
                for o in &mut outs {
                    o.offer(Out::Video { ms, key, body: body.clone() });
                }
            }
            LiveIn::Pcm { track, pts_ns, pcm } => {
                if track < tracks {
                    mixer.add(pts_ns, &pcm);
                }
                let _ = recycle_pcm.send(pcm);
                pcm_in(&mut mixer, &mut aac, &mut audio_base_ns, &mut audio_frames);
                for (pts, frame) in audio_frames.drain(..) {
                    let body = Arc::new(Body { data: Some(flv::audio_frame(&frame)), recycle: None });
                    let ms = (pts / 1_000_000) as u32;
                    for o in &mut outs {
                        o.offer(Out::Audio { ms, body: body.clone() });
                    }
                }
            }
        }
    }
    // the destinations see their queues close and say goodbye
    drop(outs);
}

/// The metadata, the video header and the audio header (sent first on every connection).
type Headers = (Arc<Vec<u8>>, Arc<Vec<u8>>, Option<Arc<Vec<u8>>>);

/// One destination: connect, send the headers, wait for a keyframe, then forward; on an error, reconnect.
fn destination(target: Target, key: String, rx: Receiver<Out>, s: Arc<DestShared>, stop: Arc<AtomicBool>) {
    let mut header: Option<Headers> = None;
    let mut backoff = Duration::from_secs(1);
    let set = |state: &'static str, error: Option<String>, since: Option<Instant>| *lock(&s.state) = (state, error, since);
    'connect: loop {
        if stop.load(Ordering::Acquire) {
            break;
        }
        let mut p = match Publisher::connect(&target, &key, Duration::from_secs(5)) {
            Ok(p) => p,
            Err(e) => {
                set("reconnecting", Some(cast_core::text::escape_unsafe(&e.to_string())), None);
                // wait, draining (the frames meanwhile are lost for this destination)
                let until = Instant::now() + backoff;
                while Instant::now() < until {
                    match rx.recv_timeout(Duration::from_millis(200)) {
                        Ok(Out::Header { meta, video, audio }) => header = Some((meta, video, audio)),
                        Ok(_) => {}
                        Err(RecvTimeoutError::Timeout) if !stop.load(Ordering::Acquire) => {}
                        Err(_) => break 'connect,
                    }
                }
                backoff = (backoff * 2).min(Duration::from_secs(30));
                s.reconnects.fetch_add(1, Ordering::Relaxed);
                continue;
            }
        };
        backoff = Duration::from_secs(1);
        set("live", None, Some(Instant::now()));
        let mut sent_headers = false;
        let mut base_ms: Option<u32> = None;
        let (mut window_start, mut window_bytes) = (Instant::now(), 0u64);
        let result: std::io::Result<()> = (|| {
            loop {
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
                    Err(RecvTimeoutError::Timeout) if !stop.load(Ordering::Acquire) => continue,
                    Err(_) => return Ok(()),
                };
                let n = match out {
                    Out::Header { meta, video, audio } => {
                        header = Some((meta, video, audio));
                        sent_headers = false;
                        0
                    }
                    // the live starts at a keyframe, at time 0 on this connection
                    Out::Video { ms, key, body } if sent_headers && (base_ms.is_some() || key) => {
                        let base = *base_ms.get_or_insert(ms);
                        p.video(ms.saturating_sub(base), body.bytes())?;
                        body.bytes().len()
                    }
                    Out::Audio { ms, body } if base_ms.is_some_and(|b| ms >= b) => {
                        p.audio(ms - base_ms.unwrap_or(0), body.bytes())?;
                        body.bytes().len()
                    }
                    _ => 0,
                };
                s.sent.fetch_add(n as u64, Ordering::Relaxed);
                window_bytes += n as u64;
                let el = window_start.elapsed();
                if el >= Duration::from_secs(1) {
                    s.kbps.store((window_bytes * 8 / el.as_millis().max(1) as u64) as u32, Ordering::Relaxed);
                    (window_start, window_bytes) = (Instant::now(), 0);
                }
            }
        })();
        match result {
            Ok(()) => {
                p.close();
                break;
            }
            Err(e) => {
                set("reconnecting", Some(cast_core::text::escape_unsafe(&e.to_string())), None);
                s.kbps.store(0, Ordering::Relaxed);
                s.reconnects.fetch_add(1, Ordering::Relaxed);
            }
        }
    }
    let error = lock(&s.state).1.clone();
    *lock(&s.state) = ("stopped", error, None);
    s.kbps.store(0, Ordering::Relaxed);
}

#[cfg(test)]
mod tests {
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
    fn keys_and_addresses_are_checked_and_the_key_is_never_shown() {
        let (rv, _) = mpsc::channel();
        let (rp, _) = mpsc::channel();
        let d = |url: &str, key: &str| Destination { name: "YouTube".into(), url: url.into(), key: key.into() };
        assert!(Live::start(vec![d("rtmp://a/live", "")], 0, rv.clone(), rp.clone()).is_err());
        assert!(Live::start(vec![d("rtmp://a/live", "a b")], 0, rv.clone(), rp.clone()).is_err());
        assert!(Live::start(vec![d("https://a/live", "k")], 0, rv.clone(), rp.clone()).is_err());
        assert!(Live::start(Vec::new(), 0, rv, rp).is_err());
        assert!(!format!("{:?}", d("rtmp://a/live", "secret-key")).contains("secret-key"));
    }

    #[test]
    fn a_full_destination_waits_for_the_next_keyframe() {
        let (tx, rx) = mpsc::sync_channel::<Out>(2);
        let shared = Arc::new(DestShared::default());
        let mut o = DestOut { tx, skip_to_key: false, shared: shared.clone() };
        let body = || Arc::new(Body { data: Some(vec![1]), recycle: None });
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
        let (tx, rx) = mpsc::channel();
        let b = Arc::new(Body { data: Some(vec![7; 100]), recycle: Some(tx) });
        let b2 = b.clone();
        drop(b);
        assert!(rx.try_recv().is_err());
        drop(b2);
        assert_eq!(rx.try_recv().unwrap().len(), 100);
    }
}
