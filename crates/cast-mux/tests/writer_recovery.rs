//! The real `Writer` on a simulated clock, through every class of recording its timing model covers
//! (docs/GRAVADOR-TEMPO.md): steady sources (with jitter, slow ones), a desktop, still screens, sources that stop,
//! damage-driven ones (a change sends a few frames, then nothing), sound that starts late, stops or comes late, several
//! tracks, pauses, an encoder that hands frames late (now and then a second late), a disk whose fdatasync takes up to
//! 1.5 s (each fragment published that much later, off the mux; the mux held back only when 3 wait), and the mux's
//! ticks only when its queue is drained.
//! The source's frames go through the recording's rate (`cast_core::rate`, as the video sink does: an early frame held
//! back and handed again at its time unless a newer one came): it holds the rate, loses no frame of a source at the
//! rate or under it (jitter up to 30%), and the last state of every change goes in within 1.3 intervals.
//! Crashes (copies of the file, the fragments not yet published left with their index `free`) at many points; for each:
//! - it is recovered with exactly what its fragments play;
//! - every frame on disk is at its own time, each lasting until the next (none squeezed, no hole);
//! - no track (the picture, each sound) lost more than the stated bound.

use std::path::{Path, PathBuf};

use cast_core::rate::{Offer, Rate};
use cast_core::VideoCodec;
use cast_mux::{avc, AudioTrack, Config, VideoTrack, Writer};

/// This test binary's folder (one per run), removed when the binary ends, pass or fail (round 35: the tests left their
/// files in target/tmp).
static TEST_ROOT: std::sync::OnceLock<std::path::PathBuf> = std::sync::OnceLock::new();

fn test_root() -> &'static std::path::Path {
    TEST_ROOT.get_or_init(|| {
        extern "C" fn clean() {
            if let Some(d) = TEST_ROOT.get() {
                let _ = std::fs::remove_dir_all(d);
            }
        }
        let d = std::path::Path::new(env!("CARGO_TARGET_TMPDIR")).join(format!("{}-{}", env!("CARGO_CRATE_NAME"), std::process::id()));
        let _ = std::fs::create_dir_all(&d);
        // SAFETY: registers a plain function with no arguments, run once at the process's end
        unsafe { libc::atexit(clean) };
        d
    })
}

const PARAMS: &[u8] =
    &[0, 0, 0, 1, 0x67, 0x64, 0x00, 0x28, 0xac, 0xd9, 0x40, 0x78, 0x02, 0x27, 0xe5, 0x84, 0, 0, 0, 1, 0x68, 0xeb, 0xe3, 0xcb, 0x22, 0xc0];

const S: u64 = 1_000_000_000;
const MS: u64 = 1_000_000;
/// The mux tells the writer the time goes on when nothing came for this long.
const TICK: u64 = 250 * MS;
/// The most a crash loses of any one track, in seconds (docs/GRAVADOR-TEMPO.md: a fragment and a quarter, and a tick;
/// what the recovery card says: "at most about 3 s").
const MOST_LOST: f64 = 3.0;
/// The mux's queue (the recorder's channel): the scenarios never fill it.
const QUEUE: usize = 512;

fn dir(name: &str) -> PathBuf {
    let d = test_root().join("writer-recovery").join(name);
    let _ = std::fs::remove_dir_all(&d);
    std::fs::create_dir_all(&d).unwrap();
    d
}

/// xorshift64*: the same numbers every run.
struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 >> 12;
        self.0 ^= self.0 << 25;
        self.0 ^= self.0 >> 27;
        self.0.wrapping_mul(0x2545_f491_4f6c_dd1d)
    }

    fn below(&mut self, n: u64) -> u64 {
        self.next() % n.max(1)
    }
}

/// One sound track: when its first packet is (media time), when it stops (None: never), how late its packets reach
/// the mux.
#[derive(Clone, Copy, Debug)]
struct Sound {
    starts: u64,
    stops: Option<u64>,
    lag: u64,
}

/// How the source sends frames.
#[derive(Clone, Copy, Debug)]
enum Screen {
    /// Steady, at this rate, each frame off its place by up to this percent of the interval.
    Constant(u64, u64),
    Desktop,
    Still,
    /// Bursts of motion at 30 fps (1 to 5 s), then the source stops sending for 5 to 60 s (niri on an unchanged
    /// screen sends nothing).
    Stops,
    /// Damage-driven (niri): a change sends a frame or a few, 2 to 10 ms apart, then nothing for 0.2 to 10 s.
    Damage,
}

#[derive(Clone, Debug)]
struct Scenario {
    screen: Screen,
    sounds: Vec<Sound>,
    /// When the source sends its first frame (wall time).
    first_frame: u64,
    secs: u64,
    /// Paused (wall times, in order): nothing is recorded and the media time stands still.
    pauses: Vec<(u64, u64)>,
    /// Each fdatasync takes from 400 ms up to this (0: none): a fragment is published that much after it is written,
    /// off the mux (the writer's publisher); the mux waits only while 3 are outstanding.
    disk: u64,
    /// A frame reaches the mux up to this long after its capture (the encoder); above 1 ms, now and then a second
    /// later (a hiccup).
    encode: u64,
    /// The recording's rate (frames a second).
    rate: u32,
    /// Runs of sound packets dropped before the mux (its queue full: a stuck disk), the ones after them at their own
    /// times.
    drops: bool,
}

impl Scenario {
    fn new(screen: Screen, sounds: Vec<Sound>, first_frame: u64, secs: u64) -> Scenario {
        Scenario { screen, sounds, first_frame, secs, pauses: vec![], disk: 0, encode: MS, rate: 60, drops: false }
    }
}

/// The media time at a wall time (None while paused).
fn media(pauses: &[(u64, u64)], wall: u64) -> Option<u64> {
    let mut paused = 0;
    for &(a, b) in pauses {
        if wall >= b {
            paused += b - a;
        } else if wall >= a {
            return None;
        }
    }
    Some(wall - paused)
}

/// The media time reached by a wall time (where a pause stands while paused).
fn media_reached(pauses: &[(u64, u64)], wall: u64) -> u64 {
    let mut paused = 0;
    for &(a, b) in pauses {
        if wall >= b {
            paused += b - a;
        } else if wall >= a {
            return a - paused;
        }
    }
    wall - paused
}

/// The wall time a media time is reached.
fn wall_at(pauses: &[(u64, u64)], m: u64) -> u64 {
    let mut w = m;
    for &(a, b) in pauses {
        if w >= a {
            w += b - a;
        }
    }
    w
}

/// The source's frames (wall times).
fn source(sc: &Scenario, rng: &mut Rng) -> Vec<u64> {
    let end = sc.secs * S;
    let mut out = Vec::new();
    let (mut t, mut k) = (sc.first_frame, 0u64);
    while t < end {
        out.push(t);
        t = match sc.screen {
            Screen::Constant(fps, jitter) => {
                k += 1;
                let iv = S / fps;
                let j = iv * jitter / 100;
                (sc.first_frame + k * iv + rng.below(2 * j + 1) - j).max(t + 1)
            }
            Screen::Desktop => {
                t + match rng.below(10) {
                    0..=6 => S / 60,
                    7 | 8 => 50 * MS + rng.below(250 * MS),
                    _ => 500 * MS + rng.below(3_500 * MS),
                }
            }
            Screen::Still => t + 2 * S + rng.below(6 * S),
            Screen::Stops => t + if rng.below(90) == 0 { 5 * S + rng.below(55 * S) } else { S / 30 },
            Screen::Damage => t + if rng.below(3) == 0 { 2 * MS + rng.below(8 * MS) } else { 200 * MS + rng.below(10 * S) },
        };
    }
    out
}

/// What reaches the mux, in order: (when, what).
#[derive(Clone, Copy, Debug)]
enum Msg {
    Frame { pts: u64, key: bool },
    Sound { track: usize, pts: u64 },
}

/// The source's frames (wall times) and the ones that went in: (media time, which source frame).
struct Shown {
    source: Vec<u64>,
    shown: Vec<(u64, usize)>,
}

/// The frames the encoder hands over and the sound packets, by when they reach the mux.
fn arrivals(sc: &Scenario, rng: &mut Rng) -> (Vec<(u64, Msg)>, Shown) {
    let mut msgs = Vec::new();
    let (mut last_key, mut after_pause, mut encoder_free, mut last_pts) = (None::<u64>, false, 0u64, None::<u64>);
    let mut rate = Rate::new(sc.rate);
    let mut shown = Vec::new();
    // a frame handed to the video sink at wall time `w` (`k`: which source frame): left out, held back (when to hand it
    // again), or encoded
    let mut hand = |w: u64, k: usize, rng: &mut Rng, msgs: &mut Vec<(u64, u8, Msg)>| -> Option<u64> {
        // a paused recording leaves the frame out; the next one starts with a keyframe
        let Some(pts) = media(&sc.pauses, w) else {
            after_pause = true;
            return None;
        };
        if let Offer::Hold { until } = rate.offer(pts) {
            return Some(w + (until - pts));
        }
        if last_pts.is_some_and(|l| pts <= l) {
            return None;
        }
        last_pts = Some(pts);
        shown.push((pts, k));
        let key = std::mem::take(&mut after_pause) || last_key.is_none_or(|l| pts >= l + 2 * S);
        if key {
            last_key = Some(pts);
        }
        // the encoder hands it over a moment after its capture (never before the frame before it)
        let hiccup = if sc.encode > MS && rng.below(300) == 0 { S } else { 0 };
        encoder_free = encoder_free.max(w + MS + rng.below(sc.encode) + hiccup);
        msgs.push((encoder_free, 1, Msg::Frame { pts, key }));
        None
    };
    let source = source(sc, rng);
    // the frame held back and when it is handed again
    let mut held: Option<(u64, usize)> = None;
    for (k, &w) in source.iter().enumerate() {
        // its time came first: handed again (whatever the sink says then, its buffer goes back); else this newer one
        // stands for it
        if let Some((at, hk)) = held.take() {
            if at < w {
                let _ = hand(at, hk, rng, &mut msgs);
            }
        }
        held = hand(w, k, rng, &mut msgs).map(|at| (at, k));
    }
    if let Some((at, hk)) = held {
        if at < sc.secs * S {
            let _ = hand(at, hk, rng, &mut msgs);
        }
    }
    let end = media_reached(&sc.pauses, sc.secs * S);
    for (k, s) in sc.sounds.iter().enumerate() {
        let mut t = s.starts;
        let mut dropping = 0;
        while s.stops.is_none_or(|stop| t < stop) && t + 20 * MS <= end {
            if sc.drops && dropping == 0 && rng.below(150) == 0 {
                dropping = 1 + rng.below(300);
            }
            if dropping > 0 {
                dropping -= 1;
            } else {
                msgs.push((wall_at(&sc.pauses, t + 20 * MS) + s.lag, 0, Msg::Sound { track: k, pts: t }));
            }
            t += 20 * MS;
        }
    }
    msgs.sort_by_key(|m| (m.0, m.1));
    (msgs.into_iter().map(|(at, _, m)| (at, m)).collect(), Shown { source, shown })
}

/// The recording's rate did its part: never more than the rate; a source at the rate or under it (jitter up to 30%)
/// loses no frame and none moves; and every source frame's state (or a newer one) went in within 1.3 intervals (round
/// 31: the last keystroke of a change never showed).
fn rate_kept(name: &str, sc: &Scenario, s: &Shown) {
    let iv = 1_000_000_000 / u64::from(sc.rate);
    let end = media_reached(&sc.pauses, sc.secs * S);
    assert!(s.shown.len() as u64 <= end * u64::from(sc.rate) / S + 2, "{name}: {} frames in {} s at {} fps", s.shown.len(), end / S, sc.rate);
    let in_pause = |from: u64, to: u64| sc.pauses.iter().any(|&(a, b)| a <= to && from < b);
    // (a pause can put two frames of a steady source as close as it likes in media time: the one after it is held like
    // any early frame, so the exact check is for recordings without one)
    if let Screen::Constant(fps, jitter) = sc.screen {
        if fps <= u64::from(sc.rate) && jitter <= 30 && sc.pauses.is_empty() {
            let want: Vec<(u64, usize)> = s.source.iter().enumerate().filter_map(|(k, w)| media(&sc.pauses, *w).map(|p| (p, k))).collect();
            assert_eq!(s.shown, want, "{name}: a source at {fps} fps (±{jitter}%) at {} fps loses no frame, moves none", sc.rate);
        }
    }
    for (k, &w) in s.source.iter().enumerate() {
        let Some(p) = media(&sc.pauses, w) else { continue };
        let by = p + iv * 13 / 10;
        if by >= end || in_pause(w, w + iv * 2) {
            continue;
        }
        let first = s.shown.iter().find(|(_, c)| *c >= k);
        assert!(first.is_some_and(|(at, _)| *at <= by), "{name}: source frame {k} at {p} ns: its state went in at {first:?}");
    }
}

/// A copy of the file as a crash would leave it, and what had reached the mux by then.
struct Crash {
    at: u64,
    file: PathBuf,
    /// How long the copy plays with its fragment being synced (if any) published.
    plays: f64,
    /// The media time reached.
    media: u64,
    /// The first frame's time, if a frame had reached the mux.
    first_frame: Option<u64>,
    /// Each sound's end as far as it had reached the mux (media ns).
    sounds: Vec<Option<u64>>,
    /// A fragment was being synced (its index left `free`).
    syncing: bool,
}

/// Records `sc` through a simulated mux, copying the file at `crashes` (wall times); returns the copies, and the frames'
/// times in the order written.
fn record(name: &str, sc: &Scenario, seed: u64, crashes: &[u64]) -> (Vec<Crash>, Vec<u64>, Vec<Vec<u64>>) {
    let d = dir(name);
    let path = d.join("rec.mp4");
    let config = Config {
        video: Some(VideoTrack { codec: VideoCodec::H264, width: 640, height: 360, config: avc::avcc(PARAMS).unwrap() }),
        audio: sc
            .sounds
            .iter()
            .enumerate()
            .map(|(k, _)| AudioTrack { channels: 2, pre_skip: 312, input_sample_rate: 48_000, name: format!("Som {k}") })
            .collect(),
        fragment_ns: 2 * S,
        sync: false,
    };
    let mut w = Writer::create(&path, &config, true).unwrap();
    // (xorshift never leaves 0)
    let mut rng = Rng(seed.wrapping_mul(0x9e37_79b9_7f4a_7c15) | 1);
    let (msgs, shown) = arrivals(sc, &mut rng);
    rate_kept(name, sc, &shown);
    let end = sc.secs * S;
    let len = || std::fs::metadata(&path).unwrap().len();
    let mut sample = Vec::new();
    let mut written = Vec::new();
    let mut sound_written = vec![Vec::new(); sc.sounds.len()];
    let mut out = Vec::new();
    let mut pending: Vec<u64> = crashes.to_vec();
    // the mux: held back until `free_at` (the publisher's queue full), waiting for a message since `waiting_since`; the
    // fragments written and not yet published (when they will be, where they are in the file)
    let (mut free_at, mut waiting_since) = (0u64, 0u64);
    let mut jobs: Vec<(u64, u64, u64)> = Vec::new();
    let mut take_crashes = |until: u64, jobs: &[(u64, u64, u64)], out: &mut Vec<Crash>| {
        while pending.first().is_some_and(|c| *c <= until) {
            let c = pending.remove(0);
            let file = d.join(format!("crash-{c}.mp4"));
            std::fs::copy(&path, &file).unwrap();
            let plays = players(&cast_mux::inspect::inspect_file(&file).unwrap());
            let arrived = msgs.partition_point(|m| m.0 <= c);
            let mut first_frame = None;
            let mut sounds = vec![None; sc.sounds.len()];
            for (_, m) in &msgs[..arrived] {
                match *m {
                    Msg::Frame { pts, .. } => {
                        first_frame.get_or_insert(pts);
                    }
                    Msg::Sound { track, pts } => sounds[track] = Some(pts + 20 * MS),
                }
            }
            let unpublished: Vec<(u64, u64)> = jobs.iter().filter(|j| j.0 > c).map(|j| (j.1, j.2)).collect();
            let syncing = !unpublished.is_empty();
            out.push(Crash { at: c, file: file.clone(), plays, media: media_reached(&sc.pauses, c), first_frame, sounds, syncing });
            // fragments the publisher had not published yet: their index is still `free`
            if syncing {
                use std::os::unix::fs::FileExt;
                let f = std::fs::OpenOptions::new().read(true).write(true).open(&file).unwrap();
                for (from, to) in unpublished {
                    let mut at = from;
                    while at + 8 <= to {
                        let mut head = [0u8; 8];
                        f.read_exact_at(&mut head, at).unwrap();
                        if &head[4..8] == b"moof" {
                            f.write_all_at(b"free", at + 4).unwrap();
                        }
                        at += u64::from(u32::from_be_bytes(head[..4].try_into().unwrap())).max(8);
                    }
                }
            }
        }
    };
    // one fdatasync (a fragment's publication)
    let sync_takes = |rng: &mut Rng| if sc.disk == 0 { 0 } else { 400 * MS + rng.below(sc.disk.saturating_sub(400 * MS) + 1) };
    // the fragments written from `from` to `to` at `t` go to the publisher (the writer waits while 3 are outstanding)
    let publish = |t: u64, from: u64, to: u64, jobs: &mut Vec<(u64, u64, u64)>, rng: &mut Rng| -> u64 {
        jobs.retain(|j| j.0 > t);
        let mut free = t;
        if jobs.len() >= 3 {
            free = jobs.remove(0).0;
        }
        let begins = jobs.last().map_or(t, |j| j.0).max(t);
        jobs.push((begins + sync_takes(rng), from, to));
        free
    };
    let mut i = 0;
    loop {
        let next_at = msgs.get(i).map_or(end, |m| m.0).min(end);
        // nothing came for a tick: the time goes on for the writer (never before a message that waits)
        loop {
            let tick_at = waiting_since + TICK;
            if tick_at > next_at {
                break;
            }
            take_crashes(tick_at, &jobs, &mut out);
            let before = len();
            if let Some(now) = media(&sc.pauses, tick_at) {
                w.tick(now).unwrap();
            }
            waiting_since = tick_at;
            if len() > before {
                free_at = publish(tick_at, before, len(), &mut jobs, &mut rng);
                waiting_since = free_at;
            }
        }
        if i == msgs.len() || next_at >= end {
            break;
        }
        let start = next_at.max(free_at);
        let queued = msgs.partition_point(|m| m.0 <= start) - i;
        assert!(queued <= QUEUE, "{name}: {queued} messages queued at {start}");
        take_crashes(start, &jobs, &mut out);
        let before = len();
        match msgs[i].1 {
            Msg::Frame { pts, key } => {
                let mut au = vec![0, 0, 0, 1, if key { 0x65 } else { 0x41 }];
                au.extend(std::iter::repeat_n((i % 251) as u8 | 1, if key { 400 } else { 60 }));
                avc::annexb_to_sample(VideoCodec::H264, &au, &mut sample);
                w.write_video(&sample, pts, key).unwrap();
                written.push(pts);
            }
            Msg::Sound { track, pts } => {
                w.write_audio(track, &[0xfc, 0xff, 0xfe, (pts / (20 * MS) % 200) as u8 + 1], pts, 960).unwrap();
                sound_written[track].push(pts);
            }
        }
        waiting_since = start;
        if len() > before {
            free_at = publish(start, before, len(), &mut jobs, &mut rng);
            waiting_since = free_at;
        }
        i += 1;
    }
    take_crashes(u64::MAX, &jobs, &mut out);
    drop(w);
    (out, written, sound_written)
}

/// How long players read a file to be: where the latest track ends, from the recording's start.
fn players(i: &cast_mux::inspect::Inspection) -> f64 {
    // (a track's end already counts its start: round 33, the two were added and the recovery agreed with it)
    i.tracks.iter().filter(|t| t.samples > 0).map(cast_mux::inspect::TrackInfo::end_s).fold(0.0, f64::max)
}

/// The top-level boxes of a file and, in each fragment, each track's run: (track, first tick, samples (duration,
/// flags)).
type Runs = Vec<(u32, u64, Vec<(u64, u32, u32)>)>;

fn fragments(p: &Path) -> Vec<([u8; 4], Runs)> {
    let d = std::fs::read(p).unwrap();
    let be32 = |at: usize| u32::from_be_bytes(d[at..at + 4].try_into().unwrap());
    let boxes = |at: usize, end: usize| {
        let mut out = Vec::new();
        let mut i = at;
        while i + 8 <= end {
            let size = be32(i) as usize;
            if size < 8 || i + size > end {
                break;
            }
            out.push((<[u8; 4]>::try_from(&d[i + 4..i + 8]).unwrap(), i, size));
            i += size;
        }
        out
    };
    let mut out = Vec::new();
    for (kind, m, size) in boxes(0, d.len()) {
        let mut runs = Vec::new();
        if &kind == b"moof" {
            for (k, t, tsize) in boxes(m + 8, m + size) {
                if &k != b"traf" {
                    continue;
                }
                let parts = boxes(t + 8, t + tsize);
                let at = |kind: &[u8]| parts.iter().find(|p| p.0 == kind).unwrap().1;
                let id = be32(at(b"tfhd") + 12);
                let time = u64::from_be_bytes(d[at(b"tfdt") + 12..at(b"tfdt") + 20].try_into().unwrap());
                let trun = at(b"trun");
                let samples = (0..be32(trun + 12) as usize)
                    .map(|j| (u64::from(be32(trun + 20 + j * 12)), be32(trun + 28 + j * 12), be32(trun + 24 + j * 12)))
                    .collect();
                runs.push((id, time, samples));
            }
        }
        out.push((kind, runs));
    }
    out
}

/// The file's last fragments, in words (for a failure).
fn describe(p: &Path) -> String {
    let all = fragments(p);
    let mut text = String::new();
    for (kind, runs) in all.iter().skip(all.len().saturating_sub(10)) {
        text += &format!("\n  {}", String::from_utf8_lossy(kind));
        for (id, time, samples) in runs {
            let ts = if *id == 1 { 90_000.0 } else { 48_000.0 };
            let total: u64 = samples.iter().map(|s| s.0).sum();
            text += &format!(" [{id}: {:.3}..{:.3} n={}]", *time as f64 / ts, (time + total) as f64 / ts, samples.len());
        }
    }
    text
}

/// The video samples of each published fragment: (start, duration, flags).
fn video_runs(p: &Path) -> Vec<Vec<(u64, u64, u32)>> {
    let mut out = Vec::new();
    for (_, runs) in fragments(p) {
        for (id, time, samples) in runs {
            if id != 1 {
                continue;
            }
            let mut t = time;
            out.push(
                samples
                    .into_iter()
                    .map(|(duration, flags, _)| {
                        let s = (t, duration, flags);
                        t += duration;
                        s
                    })
                    .collect(),
            );
        }
    }
    out
}

/// The video samples of a file's published fragments: (start, duration) in 90 kHz ticks, in order.
fn video_samples(p: &Path) -> Vec<(u64, u64)> {
    video_runs(p).into_iter().flatten().map(|(start, duration, _)| (start, duration)).collect()
}

/// Every sound packet on disk is at its own time, in order (packets that never reached the writer, its queue full,
/// are silence there, not a shift of all that came after: round 32, 10 s of sound lost and the rest ahead of the
/// picture), all of a track moved by the same at most 1.25 ms (to Opus's 2.5 ms grid, so that silence fills it from
/// 0), and the track starts at 0 with the picture (round 33). The harness's packets are 4 bytes, the writer's silence 1.
fn sound_keeps_its_times(what: &str, p: &Path, track: u32, written: &[u64]) {
    let mut real = Vec::new();
    let mut first = None;
    for (_, runs) in fragments(p) {
        for (id, time, samples) in runs {
            if id != track {
                continue;
            }
            let mut t = time;
            first = first.or(Some(time));
            for (duration, _, size) in samples {
                if size > 1 {
                    real.push(t);
                }
                t += duration;
            }
        }
    }
    assert!(real.len() <= written.len(), "{what}: sound {track}: {} packets on disk, {} written", real.len(), written.len());
    assert!(first.is_none_or(|f| f == 0), "{what}: sound {track} starts at {first:?}{}", describe(p));
    let shift = real.first().map_or(0, |r| *r as i64 - cast_core::clock::ns_to_ticks(written[0], 48_000) as i64);
    assert!(shift.abs() <= 60, "{what}: sound {track} moved by {shift} ticks{}", describe(p));
    for (k, (on_disk, pts)) in real.iter().zip(written).enumerate() {
        let own = cast_core::clock::ns_to_ticks(*pts, 48_000).saturating_add_signed(shift);
        assert_eq!(*on_disk, own, "{what}: sound {track}'s packet {k} at {pts} ns (moved by {shift}){}", describe(p));
    }
}

/// Every frame on disk is at its own time (the first from the recording's start), each lasting until the next: no
/// frame squeezed to a tick after a guess of "now", no hole (round 31).
fn frames_keep_their_times(what: &str, p: &Path, written: &[u64]) {
    let samples = video_samples(p);
    assert!(samples.len() <= written.len(), "{what}: {} frames on disk, {} written", samples.len(), written.len());
    for (k, (start, duration)) in samples.iter().enumerate() {
        let want = if k == 0 { 0 } else { cast_core::clock::ns_to_ticks(written[k], 90_000) };
        assert_eq!(*start, want, "{what}: frame {k} of {} at its own time{}", samples.len(), describe(p));
        assert!(*duration > 0, "{what}: frame {k} lasts 0");
    }
    for w in samples.windows(2) {
        assert_eq!(w[0].0 + w[0].1, w[1].0, "{what}: a frame lasts until the next{}", describe(p));
    }
}

/// Every crash of `sc`: recovered with exactly what its fragments play (the one being synced included), every frame at
/// its own time, and no track lost more than [`MOST_LOST`]. Returns how many crashes came while a fragment was being
/// synced.
fn judge(name: &str, sc: &Scenario, seed: u64, crashes: &[u64]) -> usize {
    let (copies, written, sound_written) = record(name, sc, seed, crashes);
    let syncing = copies.iter().filter(|c| c.syncing).count();
    for c in copies {
        let what = format!("{name} {sc:?} crash at {:.3} s", c.at as f64 / 1e9);
        let disk = cast_mux::inspect::inspect_file(&c.file).unwrap();
        frames_keep_their_times(&what, &c.file, &written);
        for (k, pts) in sound_written.iter().enumerate() {
            sound_keeps_its_times(&what, &c.file, k as u32 + 2, pts);
        }
        let r = cast_mux::recover::finish_interrupted(&c.file, &c.file.with_extension("keep"));
        let recovered = match r {
            Ok(r) => {
                assert!((r.duration_s - c.plays).abs() < 1e-6, "{what}: {} s recovered, {} s on disk{}", r.duration_s, c.plays, describe(&c.file));
                Some(cast_mux::inspect::inspect_file(&c.file).unwrap())
            }
            // nothing on disk yet: set aside, never finished
            Err(e) => {
                assert!(c.plays == 0.0, "{what}: refused ({e}) with {} s on disk", c.plays);
                None
            }
        };
        // what each track plays to, recovered (or nothing)
        let end = |id: u32| {
            recovered
                .as_ref()
                .and_then(|i| i.tracks.iter().find(|t| t.id == id && t.samples > 0))
                .map_or(0, |t| cast_core::clock::ticks_to_ns(t.end_ticks, t.timescale))
        };
        let lost = |came: u64, from: u64, kept: u64| came.saturating_sub(kept.max(from)) as f64 / 1e9;
        if let Some(first) = c.first_frame {
            let l = lost(c.media, first, end(1));
            assert!(
                l <= MOST_LOST,
                "{what}: {l:.2} s of the picture lost{}{}",
                describe(&c.file),
                if disk.fragments == 0 { " (none on disk)" } else { "" }
            );
        }
        for (k, came) in c.sounds.iter().enumerate() {
            if let Some(came) = came {
                let l = lost(*came, sc.sounds[k].starts, end(k as u32 + 2));
                assert!(l <= MOST_LOST, "{what}: {l:.2} s of sound {k} lost{}", describe(&c.file));
            }
        }
    }
    syncing
}

/// A random legitimate recording of every class.
fn random_scenario(rng: &mut Rng) -> Scenario {
    let screen = match rng.below(6) {
        0 => Screen::Constant([2, 10, 24, 30, 60, 120, 144][rng.below(7) as usize], [0, 10, 25, 30][rng.below(4) as usize]),
        1 => Screen::Desktop,
        2 => Screen::Still,
        3 => Screen::Stops,
        4 => Screen::Damage,
        _ => Screen::Constant(30, 0),
    };
    let secs = 20 + rng.below(100);
    let sounds = (0..rng.below(3))
        .map(|_| {
            let starts = match rng.below(4) {
                0 => 0,
                1 => rng.below(S / 2),
                2 => rng.below(secs * S / 2),
                _ => rng.below(3 * S),
            };
            let stops = (rng.below(3) == 0).then(|| starts + rng.below(secs * S));
            Sound { starts, stops, lag: [0, 20, 40, 200, 1_500][rng.below(5) as usize] * MS }
        })
        .collect();
    let first_frame = [0, 100 * MS, 2_600 * MS, 4_190 * MS, 10 * S][rng.below(5) as usize];
    let mut pauses = Vec::new();
    let mut at = 0;
    for _ in 0..rng.below(3) {
        let from = at + S + rng.below(secs * S / 3);
        let to = from + 200 * MS + rng.below(20 * S);
        if to >= secs * S {
            break;
        }
        pauses.push((from, to));
        at = to;
    }
    let disk = [0, 0, 800 * MS, 1_500 * MS][rng.below(4) as usize];
    let encode = [MS, 10 * MS, 40 * MS][rng.below(3) as usize];
    let rate = [10, 24, 30, 60, 60][rng.below(5) as usize];
    let drops = rng.below(4) == 0;
    Scenario { screen, sounds, first_frame, secs, pauses, disk, encode, rate, drops }
}

/// Randomized legitimate recordings of every class: 200 of them, each crashed at 8 points.
#[test]
fn whatever_the_writer_makes_is_recovered_in_full() {
    let mut rng = Rng(0x5eed_2929_0000_0001);
    for n in 0..200 {
        let sc = random_scenario(&mut rng);
        let mut crashes: Vec<u64> = (0..8).map(|_| S + rng.below((sc.secs - 1) * S)).collect();
        crashes.sort_unstable();
        let _ = judge(&format!("random-{n}"), &sc, n, &crashes);
    }
}

/// Crashes every 0.37 s through one recording.
fn crashes_through(secs: u64) -> Vec<u64> {
    (1..).map(|k| k * 370 * MS).take_while(|c| *c < secs * S).collect()
}

/// A disk whose fdatasync takes 0.4 to 1.5 s (fragments published that much later; the mux held back when 3 wait), an
/// encoder that hands frames late (and a second late now and then): frames and sound queue, the mux ticks only when its
/// queue is drained, and its "now" can be ahead of frames still in the encoder. Every frame keeps its time; nothing is
/// lost beyond the bound, crashes with fragments not yet published included (round 31: a 0.4 to 0.8 s fdatasync
/// crushed 129 of 544 frames to 0 spacing).
#[test]
fn a_slow_disk_and_a_late_encoder_move_no_frame() {
    for (screen, sounds) in [
        (Screen::Constant(30, 0), vec![]),
        (Screen::Constant(30, 10), vec![Sound { starts: 0, stops: None, lag: 20 * MS }]),
        (Screen::Desktop, vec![Sound { starts: 0, stops: None, lag: 40 * MS }]),
        (Screen::Damage, vec![]),
    ] {
        let sc = Scenario { disk: 1_500 * MS, encode: 40 * MS, ..Scenario::new(screen, sounds, 0, 40) };
        // (crashes while a fragment was being synced, its index `free`, are among them)
        assert!(judge("slow-disk", &sc, 3, &crashes_through(40)) >= 5);
    }
}

/// A still screen with sound, and with the sound alone (no frame yet): no more than the bound of either is lost
/// (round 31: up to 6 s of sound lost with the picture on disk; the card said "at most about 2 s").
#[test]
fn a_still_screen_with_sound_loses_no_more_than_the_bound() {
    for (screen, first) in [(Screen::Still, 0), (Screen::Still, 10 * S), (Screen::Damage, 0), (Screen::Stops, 0)] {
        let sc = Scenario::new(screen, vec![Sound { starts: 0, stops: None, lag: 20 * MS }], first, 60);
        judge("still-sound", &sc, 5, &crashes_through(60));
    }
}

/// A slow source (2 frames a second, its keyframes by count far apart in a real encoder; here every 2 s): its first
/// frames reach the disk with the bound from the first one (round 31: nothing on disk at 3.4 s with 6 frames).
#[test]
fn a_slow_source_reaches_the_disk_from_its_first_frame() {
    for sounds in [vec![], vec![Sound { starts: 0, stops: None, lag: 0 }]] {
        let sc = Scenario::new(Screen::Constant(2, 0), sounds, 400 * MS, 20);
        judge("slow-source", &sc, 9, &crashes_through(20));
    }
}

/// Pauses (a moving screen with sound, a still one): crashes during and after them.
#[test]
fn pauses_lose_nothing_beyond_the_bound() {
    for screen in [Screen::Constant(30, 0), Screen::Still, Screen::Damage] {
        let sc = Scenario {
            pauses: vec![(3 * S, 9 * S), (14 * S + 300 * MS, 14 * S + 900 * MS), (20 * S, 31 * S)],
            ..Scenario::new(screen, vec![Sound { starts: 0, stops: None, lag: 20 * MS }], 0, 45)
        };
        judge("pauses", &sc, 13, &crashes_through(45));
    }
}

/// Sound that starts 30 min in (the desktop's: nothing played before): the silence before it is in many fragments,
/// each one the recovery reads; a crash 10 min later is recovered in full (round 29: everything after the sound was
/// cut).
#[test]
fn sound_starting_30_minutes_in_is_recovered_in_full() {
    let sc = Scenario::new(Screen::Constant(2, 0), vec![Sound { starts: 1_800 * S, stops: None, lag: 0 }], 0, 2_400);
    judge("late30", &sc, 1, &[1_900 * S, 2_399 * S]);
}

/// A still screen while the sound flows (the frame goes to disk early), then the sound stops (a microphone unplugged)
/// and the screen moves again: all of it is recovered (round 29: 27.3 s played, 6 s recovered).
#[test]
fn sound_stopping_after_a_still_screen_is_recovered_in_full() {
    for stop in [10 * S, 6 * S, 6 * S + 20 * MS] {
        let sc = Scenario::new(Screen::Still, vec![Sound { starts: 0, stops: Some(stop), lag: 0 }], 0, 40);
        judge("sound-stops", &sc, 7, &[20 * S, 30 * S, 39 * S]);
        let sc = Scenario::new(Screen::Constant(30, 0), vec![Sound { starts: 0, stops: Some(stop), lag: 0 }], 12 * S, 40);
        judge("sound-stops-then-moves", &sc, 8, &[20 * S, 30 * S, 39 * S]);
    }
}

/// A frame at 0, sound for 10 s while the screen is still (the frame goes to disk early with it), then the sound stops
/// and the screen moves from 12 s (the critic's case, round 29).
#[test]
fn a_still_frame_sent_early_then_silence_then_motion() {
    for stop in [10 * S, 6 * S, 6 * S + 20_000_000] {
        let d = dir("early-then-motion");
        let p = d.join("rec.mp4");
        let config = Config {
            video: Some(VideoTrack { codec: VideoCodec::H264, width: 640, height: 360, config: avc::avcc(PARAMS).unwrap() }),
            audio: vec![AudioTrack { channels: 2, pre_skip: 312, input_sample_rate: 48_000, name: "Som".into() }],
            fragment_ns: 2 * S,
            sync: false,
        };
        let mut w = Writer::create(&p, &config, true).unwrap();
        let mut sample = Vec::new();
        let mut frame = |w: &mut Writer, pts: u64, key: bool| {
            let mut au = vec![0, 0, 0, 1, if key { 0x65 } else { 0x41 }];
            au.extend([7u8; 50]);
            avc::annexb_to_sample(VideoCodec::H264, &au, &mut sample);
            w.write_video(&sample, pts, key).unwrap();
        };
        frame(&mut w, 0, true);
        let mut a = 0;
        while a < stop {
            w.write_audio(0, &[0xfc, 0xff, 0xfe, 9], a, 960).unwrap();
            a += 20_000_000;
        }
        let (mut pts, mut last_key) = (12 * S, 0);
        while pts < 34 * S {
            let key = pts >= last_key + 2 * S;
            if key {
                last_key = pts;
            }
            frame(&mut w, pts, key);
            pts += 33_333_333;
        }
        let crash = d.join("crash.mp4");
        std::fs::copy(&p, &crash).unwrap();
        drop(w);
        let on_disk = cast_mux::inspect::inspect_file(&crash).unwrap().duration_s();
        let r = cast_mux::recover::finish_interrupted(&crash, &crash.with_extension("keep")).unwrap();
        assert!((r.duration_s - on_disk).abs() < 1e-6 && on_disk > 30.0, "stop {stop}: {} s recovered, {on_disk} s on disk", r.duration_s);
    }
}

/// A still screen without sound (no frames for 30 s, nothing else to close a fragment), and a source that stops: a
/// crash loses at most about a fragment (round 30: the last 31.7 s of 40 were lost).
#[test]
fn a_still_screen_without_sound_loses_at_most_a_fragment() {
    for (screen, first) in [(Screen::Still, 0), (Screen::Stops, 0), (Screen::Still, 3 * S)] {
        let sc = Scenario::new(screen, vec![], first, 120);
        judge("still-no-sound", &sc, 11, &[9 * S, 21 * S, 40 * S, 77 * S, 119 * S]);
    }
    // the source stops at 9.5 s, the crash at 40 s (the critic's real case)
    let d = dir("stops-at-9.5");
    let p = d.join("rec.mp4");
    let config = Config {
        video: Some(VideoTrack { codec: VideoCodec::H264, width: 640, height: 360, config: avc::avcc(PARAMS).unwrap() }),
        audio: vec![],
        fragment_ns: 2 * S,
        sync: false,
    };
    let mut w = Writer::create(&p, &config, true).unwrap();
    let mut sample = Vec::new();
    let mut last_key = None::<u64>;
    let mut now = 0;
    while now < 40 * S {
        if now < 9_500_000_000 && now % (S / 30) < TICK {
            let key = last_key.is_none_or(|k| now >= k + 2 * S);
            if key {
                last_key = Some(now);
            }
            let mut au = vec![0, 0, 0, 1, if key { 0x65 } else { 0x41 }];
            au.extend([3u8; 40]);
            avc::annexb_to_sample(VideoCodec::H264, &au, &mut sample);
            w.write_video(&sample, now, key).unwrap();
        }
        w.tick(now).unwrap();
        now += S / 30;
    }
    let crash = d.join("crash.mp4");
    std::fs::copy(&p, &crash).unwrap();
    drop(w);
    let r = cast_mux::recover::finish_interrupted(&crash, &crash.with_extension("keep")).unwrap();
    assert!(40.0 - r.duration_s <= 2.5, "{r:?}");
}

/// A moving screen with sound (one on time, one 1.5 s late): the sound that tells the writer the time goes on never
/// cuts a fragment before its keyframe (each starts at one, every 2 s, as players seek).
#[test]
fn a_moving_screen_with_sound_cuts_at_keyframes() {
    for fps in [24, 30, 60] {
        let sc = Scenario::new(
            Screen::Constant(fps, 0),
            vec![Sound { starts: 0, stops: None, lag: 0 }, Sound { starts: S / 3, stops: None, lag: 1_500 * MS }],
            0,
            40,
        );
        let (copies, _, _) = record("keyframes", &sc, 7, &[39 * S]);
        let runs = video_runs(&copies[0].file);
        assert!(runs.len() >= 17, "{fps} fps: {} fragments with video", runs.len());
        for (k, run) in runs.iter().enumerate() {
            assert_eq!(run[0].2, 0x0200_0000, "{fps} fps: fragment {k} starts at a keyframe{}", describe(&copies[0].file));
            let length = (run.last().unwrap().0 + run.last().unwrap().1 - run[0].0) as f64 / 90_000.0;
            assert!(k == 0 || (1.9..2.1).contains(&length), "{fps} fps: fragment {k} lasts {length} s{}", describe(&copies[0].file));
        }
    }
}

/// The mux falls 1.5 s behind (a slow disk) while the screen moves at 30 fps; a tick with "now" at 4.5 s comes before
/// the 45 frames that waited: each keeps its own time, no hole, none squeezed (round 31: 44 frames at 0 spacing, a
/// hole from 3.0 to 4.5 s).
#[test]
fn frames_behind_a_tick_keep_their_times() {
    let d = dir("stall");
    let p = d.join("rec.mp4");
    let config = Config {
        video: Some(VideoTrack { codec: VideoCodec::H264, width: 640, height: 360, config: avc::avcc(PARAMS).unwrap() }),
        audio: vec![],
        fragment_ns: 2 * S,
        sync: false,
    };
    let mut w = Writer::create(&p, &config, true).unwrap();
    let mut sample = Vec::new();
    let mut last_key = None::<u64>;
    let mut written = Vec::new();
    let mut frame = |w: &mut Writer, t: u64| {
        let key = last_key.is_none_or(|k| t >= k + 2 * S);
        if key {
            last_key = Some(t);
        }
        let mut au = vec![0, 0, 0, 1, if key { 0x65 } else { 0x41 }];
        au.extend([3u8; 40]);
        avc::annexb_to_sample(VideoCodec::H264, &au, &mut sample);
        w.write_video(&sample, t, key).unwrap();
        written.push(t);
    };
    let iv = S / 30;
    let mut t = 0;
    while t < 3 * S {
        frame(&mut w, t);
        t += iv;
    }
    // the tick at 4.5 s, then the 45 frames that waited behind the slow disk
    w.tick(4 * S + S / 2).unwrap();
    while t < 8 * S {
        frame(&mut w, t);
        t += iv;
    }
    w.end_at(8 * S);
    w.finish().unwrap();
    frames_keep_their_times("stall", &p, &written);
    assert_eq!(video_samples(&p).len(), written.len());
}

/// Sound packets dropped before the mux (its queue full on a stuck disk: whole runs of them, up to 6 s): the packets
/// after a run are at their own times, the run is silence, and the sound stays with the picture (round 32: one recording
/// lost 10 s of sound and the rest played ahead of the picture).
#[test]
fn dropped_sound_leaves_silence_and_the_rest_in_time() {
    for screen in [Screen::Constant(30, 0), Screen::Still, Screen::Damage] {
        let sc = Scenario {
            drops: true,
            ..Scenario::new(screen, vec![Sound { starts: 0, stops: None, lag: 20 * MS }, Sound { starts: 3 * S, stops: None, lag: 0 }], 0, 60)
        };
        judge("dropped-sound", &sc, 17, &crashes_through(60));
    }
}
