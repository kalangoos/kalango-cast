//! Whatever the writer makes, the recovery takes in full (round 29): the real `Writer` driven by randomized but
//! legitimate inputs on a simulated clock (constant, desktop-like and still screens, keyframes every 2 s, sound that
//! starts late, stops, stalls or comes late, several tracks, long recordings), with crashes (copies of the file between
//! writes) at many points: every crash is recovered, with exactly what its fragments on disk play.

use std::path::{Path, PathBuf};

use cast_core::VideoCodec;
use cast_mux::{avc, AudioTrack, Config, VideoTrack, Writer};

const PARAMS: &[u8] =
    &[0, 0, 0, 1, 0x67, 0x64, 0x00, 0x28, 0xac, 0xd9, 0x40, 0x78, 0x02, 0x27, 0xe5, 0x84, 0, 0, 0, 1, 0x68, 0xeb, 0xe3, 0xcb, 0x22, 0xc0];

const S: u64 = 1_000_000_000;
const TICK: u64 = 250_000_000;
/// The most a crash loses once frames came: what was still in memory, about a fragment (2 s), and the frame interval
/// and a tick.
const MOST_LOST: u64 = 4 * S + S / 2;

fn dir(name: &str) -> PathBuf {
    let d = Path::new(env!("CARGO_TARGET_TMPDIR")).join("writer-recovery").join(name);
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

/// One sound track: when its first packet comes, when it stops (None: never), how late its packets reach the writer.
#[derive(Clone, Copy, Debug)]
struct Sound {
    starts: u64,
    stops: Option<u64>,
    lag: u64,
}

/// How the frames come.
#[derive(Clone, Copy, Debug)]
enum Screen {
    Constant(u64),
    Desktop,
    Still,
    /// Bursts of motion at 30 fps (1 to 5 s), then the source stops sending for 5 to 60 s (niri on an unchanged
    /// screen sends nothing).
    Stops,
}

#[derive(Clone, Debug)]
struct Scenario {
    screen: Screen,
    sounds: Vec<Sound>,
    first_frame: u64,
    secs: u64,
}

/// The next frame's time after `pts`.
fn next_frame(screen: Screen, pts: u64, rng: &mut Rng) -> u64 {
    pts + match screen {
        Screen::Constant(fps) => S / fps,
        Screen::Desktop => match rng.below(10) {
            0..=6 => S / 60,
            7 | 8 => 50_000_000 + rng.below(250_000_000),
            _ => 500_000_000 + rng.below(3_500_000_000),
        },
        Screen::Still => 2 * S + rng.below(6 * S),
        Screen::Stops => {
            if rng.below(90) == 0 {
                5 * S + rng.below(55 * S)
            } else {
                S / 30
            }
        }
    }
}

/// Records `sc`, copying the file at `crashes` (simulated times); returns the copies, and the frames' times in the
/// order written. The writer is told the time goes on as the mux does: when nothing has come for 250 ms; and now and
/// then (as a mux that ticked just before frames that had queued behind a slow disk) with a "now" ahead of the next
/// frames, which must keep their own times anyway (round 31).
fn record(name: &str, sc: &Scenario, seed: u64, crashes: &[u64]) -> (Vec<(u64, PathBuf)>, Vec<u64>) {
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
    let mut rng = Rng(seed);
    let mut sample = Vec::new();
    let mut audio: Vec<u64> = sc.sounds.iter().map(|s| s.starts).collect();
    let mut pending: Vec<u64> = crashes.to_vec();
    let mut out = Vec::new();
    let (mut pts, mut last_key, mut i) = (sc.first_frame, None::<u64>, 0u64);
    let end = sc.secs * S;
    let mut now = 0u64;
    let mut written = Vec::new();
    // the mux tells the writer the time goes on when nothing came for 250 ms (`Writer::tick`)
    let mut next_tick = TICK;
    while now < end {
        if now >= next_tick {
            w.tick(now).unwrap();
            next_tick = now + TICK;
        }
        // what reached the writer by `now`: the sound packets (late by their lag), then the frame due
        for (k, s) in sc.sounds.iter().enumerate() {
            while audio[k] + s.lag <= now && s.stops.is_none_or(|stop| audio[k] < stop) {
                w.write_audio(k, &[0xfc, 0xff, 0xfe, (audio[k] / 20_000_000 % 200) as u8 + 1], audio[k], 960).unwrap();
                audio[k] += 20_000_000;
            }
        }
        if pts <= now {
            let key = last_key.is_none_or(|k| pts >= k + 2 * S);
            if key {
                last_key = Some(pts);
            }
            let mut au = vec![0, 0, 0, 1, if key { 0x65 } else { 0x41 }];
            au.extend(std::iter::repeat_n((i % 251) as u8 | 1, if key { 400 } else { 60 }));
            avc::annexb_to_sample(VideoCodec::H264, &au, &mut sample);
            if rng.below(40) == 0 {
                // a tick that came just before this frame, queued, was received: its "now" is ahead of it
                w.tick(pts + rng.below(S)).unwrap();
            }
            w.write_video(&sample, pts, key).unwrap();
            written.push(pts);
            next_tick = now + TICK;
            i += 1;
            pts = next_frame(sc.screen, pts, &mut rng);
        }
        while pending.first().is_some_and(|c| *c <= now) {
            let c = pending.remove(0);
            let copy = d.join(format!("crash-{c}.mp4"));
            std::fs::copy(&path, &copy).unwrap();
            out.push((c, copy));
        }
        if pending.is_empty() {
            break;
        }
        // the next thing to happen: a frame, a sound packet, a crash
        let next_audio =
            sc.sounds.iter().enumerate().filter(|(k, s)| s.stops.is_none_or(|stop| audio[*k] < stop)).map(|(k, s)| audio[k] + s.lag).min();
        now = [Some(pts), next_audio, pending.first().copied(), Some(next_tick)].into_iter().flatten().min().unwrap().max(now + 1);
    }
    drop(w);
    (out, written)
}

/// The video samples of a file's published fragments: (start, duration) in 90 kHz ticks, in order.
fn video_samples(p: &Path) -> Vec<(u64, u64)> {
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
            out.push((d[i + 4..i + 8].to_vec(), i, size));
            i += size;
        }
        out
    };
    let mut samples = Vec::new();
    for (k, m, size) in boxes(0, d.len()) {
        if k != b"moof" {
            continue;
        }
        for (k, t, tsize) in boxes(m + 8, m + size) {
            if k != b"traf" {
                continue;
            }
            let parts = boxes(t + 8, t + tsize);
            let at = |kind: &[u8]| parts.iter().find(|p| p.0 == kind).unwrap().1;
            if be32(at(b"tfhd") + 12) != 1 {
                continue;
            }
            let mut time = u64::from_be_bytes(d[at(b"tfdt") + 12..at(b"tfdt") + 20].try_into().unwrap());
            let trun = at(b"trun");
            for j in 0..be32(trun + 12) as usize {
                let dur = u64::from(be32(trun + 20 + j * 12));
                samples.push((time, dur));
                time += dur;
            }
        }
    }
    samples
}

/// Every frame on disk is at its own time (the first from the recording's start), each lasting until the next: no
/// frame squeezed to a tick after a guess of "now", no hole (round 31).
fn frames_keep_their_times(what: &str, p: &Path, written: &[u64]) {
    let samples = video_samples(p);
    for (k, (start, _)) in samples.iter().enumerate() {
        let want = if k == 0 { 0 } else { cast_core::clock::ns_to_ticks(written[k], 90_000) };
        assert_eq!(*start, want, "{what}: frame {k} of {}", samples.len());
    }
    for w in samples.windows(2) {
        assert_eq!(w[0].0 + w[0].1, w[1].0, "{what}: a frame lasts until the next");
    }
}

/// How long players read a file to be: the latest a track ends (its start plus its end, as players read it), from
/// where the earliest starts.
fn players(i: &cast_mux::inspect::Inspection) -> f64 {
    let with = || i.tracks.iter().filter(|t| t.samples > 0);
    let s = |ticks: u64, ts: u32| ticks as f64 / f64::from(ts.max(1));
    let first = with().map(|t| s(t.first_ticks.unwrap_or(0), t.timescale)).fold(f64::INFINITY, f64::min);
    let last = with().map(|t| s(t.first_ticks.unwrap_or(0), t.timescale) + s(t.end_ticks, t.timescale)).fold(0.0, f64::max);
    if first.is_finite() {
        last - first
    } else {
        0.0
    }
}

/// Every crash of `sc` recovered with exactly what its fragments on disk play.
fn judge(name: &str, sc: &Scenario, seed: u64, crashes: &[u64]) {
    let (copies, written) = record(name, sc, seed, crashes);
    for (c, p) in copies {
        frames_keep_their_times(&format!("{name} {sc:?} crash {c}"), &p, &written);
        let on_disk = players(&cast_mux::inspect::inspect_file(&p).unwrap());
        let keep = p.with_extension("keep");
        let r = cast_mux::recover::finish_interrupted(&p, &keep);
        match r {
            Ok(r) => {
                assert!((r.duration_s - on_disk).abs() < 1e-6, "{name} {sc:?} crash {c}: {} s recovered, {on_disk} s on disk", r.duration_s);
                // a still screen or a source that stops loses no more than a moving one (round 30: 31.7 s of 40)
                if c >= sc.first_frame + 3 * S {
                    let lost = c as f64 / 1e9 - r.duration_s;
                    assert!(lost <= MOST_LOST as f64 / 1e9, "{name} {sc:?} crash {c}: {lost:.2} s lost");
                }
            }
            // nothing on disk yet: set aside, never finished
            Err(e) => assert!(on_disk == 0.0, "{name} {sc:?} crash {c}: refused ({e}) with {on_disk} s on disk"),
        }
    }
}

/// Randomized legitimate recordings: 120 of them, each crashed at 6 points.
#[test]
fn whatever_the_writer_makes_is_recovered_in_full() {
    let mut rng = Rng(0x5eed_2929_0000_0001);
    for n in 0..120 {
        let screen = match rng.below(4) {
            0 => Screen::Constant([24, 30, 60, 120][rng.below(4) as usize]),
            3 => Screen::Stops,
            1 => Screen::Desktop,
            _ => Screen::Still,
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
                Sound { starts, stops, lag: [0, 20, 40, 200, 1_500][rng.below(5) as usize] * 1_000_000 }
            })
            .collect();
        let first_frame = [0, 100_000_000, 2_600_000_000, 4_190_000_000, 10 * S][rng.below(5) as usize];
        let sc = Scenario { screen, sounds, first_frame, secs };
        let mut crashes: Vec<u64> = (0..6).map(|_| S + rng.below((secs - 1) * S)).collect();
        crashes.sort_unstable();
        judge(&format!("random-{n}"), &sc, n, &crashes);
    }
}

/// Sound that starts 30 min in (the desktop's: nothing played before): the silence before it is in many fragments,
/// each one the recovery reads; a crash 10 min later is recovered in full (round 29: everything after the sound was
/// cut).
#[test]
fn sound_starting_30_minutes_in_is_recovered_in_full() {
    let sc = Scenario { screen: Screen::Constant(2), sounds: vec![Sound { starts: 1_800 * S, stops: None, lag: 0 }], first_frame: 0, secs: 2_400 };
    judge("late30", &sc, 1, &[1_900 * S, 2_399 * S]);
}

/// A still screen while the sound flows (the frame goes to disk early), then the sound stops (a microphone unplugged)
/// and the screen moves again: all of it is recovered (round 29: 27.3 s played, 6 s recovered).
#[test]
fn sound_stopping_after_a_still_screen_is_recovered_in_full() {
    for stop in [10 * S, 6 * S, 6 * S + 20_000_000] {
        let sc = Scenario { screen: Screen::Still, sounds: vec![Sound { starts: 0, stops: Some(stop), lag: 0 }], first_frame: 0, secs: 40 };
        judge("sound-stops", &sc, 7, &[20 * S, 30 * S, 39 * S]);
        let sc =
            Scenario { screen: Screen::Constant(30), sounds: vec![Sound { starts: 0, stops: Some(stop), lag: 0 }], first_frame: 12 * S, secs: 40 };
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
        let sc = Scenario { screen, sounds: vec![], first_frame: first, secs: 120 };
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
