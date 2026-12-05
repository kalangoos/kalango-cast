//! Recovery of recordings shaped like real ones at many crash points (round 27, from the critic's reproduction): video
//! at a constant rate, at a desktop's variable rate (bursts at 60 fps, pauses of 0.05 to 4 s) and of a still screen (a
//! frame every 2 to 8 s), with and without sound (whose packets reach the writer late). A crash is a copy of the file at
//! that moment (what a SIGKILL leaves). Every one is recovered, with all that was on disk and plays.
use std::path::PathBuf;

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

fn dir(name: &str) -> PathBuf {
    let d = test_root().join("vfr").join(name);
    let _ = std::fs::remove_dir_all(&d);
    std::fs::create_dir_all(&d).unwrap();
    d
}

/// The size of a keyframe and of another frame.
fn sizes() -> (usize, usize) {
    (20_000, 3_000)
}
/// A linear congruential generator: the same numbers every run.
struct Lcg(u64);
impl Lcg {
    fn next(&mut self) -> u64 {
        self.0 = self.0.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
        self.0 >> 33
    }
    fn unit(&mut self) -> f64 {
        (self.next() % 1_000_000) as f64 / 1_000_000.0
    }
}

#[derive(Clone, Copy, Debug)]
enum Shape {
    Cfr(u64),
    Desktop,
    Still,
}

/// Records `secs` of media shaped as `shape`; with `mic`, a 20 ms Opus track whose packets reach the writer `lag_ms`
/// after their time. Snapshots the file (what a SIGKILL leaves) at `cuts` (media ns), returns (cut, snapshot path).
fn run(name: &str, shape: Shape, mic: bool, lag_ms: u64, secs: u64, seed: u64, cuts: usize) -> Vec<(u64, PathBuf)> {
    let d = dir(name);
    let path = d.join("rec.mp4");
    let config = Config {
        video: Some(VideoTrack { codec: VideoCodec::H264, width: 1920, height: 1080, config: avc::avcc(PARAMS).unwrap() }),
        audio: if mic { vec![AudioTrack { channels: 2, pre_skip: 312, input_sample_rate: 48_000, name: "Microphone".into() }] } else { vec![] },
        fragment_ns: 2_000_000_000,
        sync: false,
    };
    let mut w = Writer::create(&path, &config, true).unwrap();
    let mut rng = Lcg(seed);
    let mut cut_at: Vec<u64> = (0..cuts).map(|_| 3_000_000_000 + ((rng.next() << 31) | rng.next()) % ((secs - 4) * 1_000_000_000)).collect();
    cut_at.sort_unstable();
    let mut out = Vec::new();
    let mut sample = Vec::new();
    let (mut pts, mut last_key, mut audio_at, mut i) = (0u64, None::<u64>, 0u64, 0u64);
    let end = secs * 1_000_000_000;
    while pts < end {
        // the audio that reached the writer by now
        while mic && audio_at + lag_ms * 1_000_000 <= pts {
            w.write_audio(0, &[0xfc, 0xff, 0xfe, (audio_at % 200) as u8 + 1], audio_at, 960).unwrap();
            audio_at += 20_000_000;
        }
        let key = last_key.is_none_or(|k| pts >= k + 2_000_000_000);
        if key {
            last_key = Some(pts);
        }
        let mut au = vec![0, 0, 0, 1, if key { 0x65 } else { 0x41 }];
        au.extend(std::iter::repeat_n((i % 251) as u8 | 1, if key { sizes().0 } else { sizes().1 }));
        avc::annexb_to_sample(VideoCodec::H264, &au, &mut sample);
        w.write_video(&sample, pts, key).unwrap();
        i += 1;
        let step = match shape {
            Shape::Cfr(fps) => 1_000_000_000 / fps,
            Shape::Desktop => {
                let u = rng.unit();
                if u < 0.7 {
                    16_666_667
                } else if u < 0.9 {
                    50_000_000 + rng.next() % 250_000_000
                } else {
                    500_000_000 + rng.next() % 3_500_000_000
                }
            }
            Shape::Still => 2_000_000_000 + rng.next() % 6_000_000_000,
        };
        let next = pts + step;
        // a still screen: the sound goes on meanwhile, in 20 ms steps
        while mic && audio_at + lag_ms * 1_000_000 <= next {
            let now = audio_at + lag_ms * 1_000_000;
            while cut_at.first().is_some_and(|c| *c <= now) {
                let c = cut_at.remove(0);
                let p = d.join(format!("cut-{c}.mp4"));
                std::fs::copy(&path, &p).unwrap();
                out.push((c, p));
            }
            w.write_audio(0, &[0xfc, 0xff, 0xfe, (audio_at % 200) as u8 + 1], audio_at, 960).unwrap();
            audio_at += 20_000_000;
        }
        while cut_at.first().is_some_and(|c| *c <= next) {
            let c = cut_at.remove(0);
            let p = d.join(format!("cut-{c}.mp4"));
            std::fs::copy(&path, &p).unwrap();
            out.push((c, p));
        }
        pts = next;
        if cut_at.is_empty() {
            break;
        }
    }
    drop(w);
    out
}

/// Recovers every crash of `name`'s recordings: none refused, and each recovered to exactly what its published fragments
/// play (nothing that was on disk and plays is lost; what was still in memory at the crash, at most a fragment and the
/// frame then on screen, is all that is missing).
fn judge(name: &str, shape: Shape, mic: bool, lag: u64, secs: u64, seeds: std::ops::Range<u64>) {
    let mut worst = 0.0f64;
    for seed in seeds {
        for (c, p) in run(&format!("{name}-{seed}"), shape, mic, lag, secs, seed, 12) {
            let on_disk = cast_mux::inspect::inspect_file(&p).unwrap().duration_s();
            let keep = p.with_extension("keep");
            let r = cast_mux::recover::finish_interrupted(&p, &keep).unwrap_or_else(|e| panic!("{name} seed {seed}: a crash at {c} ns refused: {e}"));
            assert!((r.duration_s - on_disk).abs() < 1e-6, "{name} seed {seed} crash {c}: {} s recovered, {on_disk} s on disk", r.duration_s);
            worst = worst.max(c as f64 / 1e9 - r.duration_s);
        }
    }
    eprintln!("{name}: at most {worst:.2} s lost (what was still in memory)");
}

#[test]
fn constant_rate_video_only() {
    judge("cfr60", Shape::Cfr(60), false, 0, 60, 1..4);
}

#[test]
fn constant_rate_with_late_sound() {
    judge("cfr30mic", Shape::Cfr(30), true, 40, 60, 1..3);
    judge("cfr30mic200", Shape::Cfr(30), true, 200, 60, 1..3);
}

#[test]
fn desktop_rate_video_only() {
    judge("desk", Shape::Desktop, false, 0, 120, 1..5);
}

#[test]
fn desktop_rate_with_sound() {
    judge("deskmic", Shape::Desktop, true, 40, 120, 1..4);
}

#[test]
fn still_screen_video_only() {
    judge("still", Shape::Still, false, 0, 120, 1..4);
}

#[test]
fn still_screen_with_sound() {
    judge("stillmic", Shape::Still, true, 40, 120, 1..3);
}

/// What the recovery says plays is what ffmpeg reads, for every shape (round 27: a still screen with sound was said
/// 24.19 s where ffprobe read 28.22). Needs ffprobe.
#[test]
#[ignore]
fn said_duration_is_what_ffprobe_reads() {
    let mut off = Vec::new();
    let mut n = 0;
    for (name, shape, mic) in
        [("ff-still", Shape::Still, false), ("ff-stillmic", Shape::Still, true), ("ff-desk", Shape::Desktop, true), ("ff-cfr", Shape::Cfr(30), true)]
    {
        for (c, p) in run(name, shape, mic, 40, 60, 7, 6) {
            let Ok(r) = cast_mux::recover::finish_interrupted(&p, &p.with_extension("keep")) else { continue };
            let out = std::process::Command::new("ffprobe")
                .args(["-v", "error", "-show_entries", "format=duration:stream=start_time,duration", "-of", "compact"])
                .arg(&p)
                .output()
                .expect("ffprobe");
            let text = String::from_utf8_lossy(&out.stdout).to_string();
            let read: f64 = text.rsplit("duration=").next().and_then(|d| d.trim().parse().ok()).unwrap_or(f64::NAN);
            n += 1;
            if read.is_nan() || (r.duration_s - read).abs() > 0.002 {
                off.push(format!("{name} crash {c}: said {} ffprobe {text}", r.duration_s));
            }
        }
    }
    assert!(n > 10 && off.is_empty(), "{n} compared: {off:#?}");
}

/// A still screen whose first frame comes 4 s in: its picture is on screen from the start (the track starts at 0), so
/// a player's length is the recording's (round 27: players added the 4 s, 28.22 s read for 24.19 s recorded).
#[test]
fn the_first_frame_is_on_screen_from_the_start() {
    let path = test_root().join("vfr").join("late-first-frame.mp4");
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    let _ = std::fs::remove_file(&path);
    let config = Config {
        video: Some(VideoTrack { codec: VideoCodec::H264, width: 640, height: 360, config: avc::avcc(PARAMS).unwrap() }),
        audio: vec![AudioTrack { channels: 2, pre_skip: 312, input_sample_rate: 48_000, name: "Som".into() }],
        fragment_ns: 2_000_000_000,
        sync: false,
    };
    let mut w = Writer::create(&path, &config, false).unwrap();
    let mut sample = Vec::new();
    let mut audio_at = 0u64;
    for (k, pts) in [4_000_000_000u64, 8_000_000_000, 12_000_000_000, 16_000_000_000].into_iter().enumerate() {
        while audio_at < pts {
            w.write_audio(0, &[0xfc, 0xff, 0xfe, 1], audio_at, 960).unwrap();
            audio_at += 20_000_000;
        }
        let mut au = vec![0, 0, 0, 1, 0x65];
        au.extend([k as u8 + 1; 40]);
        avc::annexb_to_sample(VideoCodec::H264, &au, &mut sample);
        w.write_video(&sample, pts, true).unwrap();
    }
    w.end_at(20_000_000_000);
    w.finish().unwrap();
    let i = cast_mux::inspect::inspect_file(&path).unwrap();
    let video = i.video().unwrap();
    assert_eq!(video.first_ticks, Some(0), "{i:?}");
    // (the last frame lasts until the stop)
    assert!((i.duration_s() - 20.0).abs() < 0.1, "{}", i.duration_s());
    if let Ok(out) =
        std::process::Command::new("ffprobe").args(["-v", "error", "-show_entries", "format=duration", "-of", "csv=p=0"]).arg(&path).output()
    {
        let read: f64 = String::from_utf8_lossy(&out.stdout).trim().parse().unwrap_or(f64::NAN);
        assert!((read - i.duration_s()).abs() < 0.05, "ffprobe {read} s, the file {} s", i.duration_s());
    }
}

/// The first frame comes late (a still screen at the start: 2.6, 3.0, 4.19 or 10 s in), then the screen moves at 30
/// fps, with and without sound; a crash at several points: every one recovered in full, with all that its fragments on
/// disk play (round 28: the first frame, shown from the start, lasted over 2.5 s and the whole recording was refused).
#[test]
fn a_late_first_frame_is_recovered_in_full() {
    for first_ms in [2_600u64, 3_000, 4_190, 10_000] {
        for mic in [false, true] {
            let d = dir(&format!("late-{first_ms}-{mic}"));
            let path = d.join("rec.mp4");
            let config = Config {
                video: Some(VideoTrack { codec: VideoCodec::H264, width: 640, height: 360, config: avc::avcc(PARAMS).unwrap() }),
                audio: if mic { vec![AudioTrack { channels: 2, pre_skip: 312, input_sample_rate: 48_000, name: "Som".into() }] } else { vec![] },
                fragment_ns: 2_000_000_000,
                sync: false,
            };
            let mut w = Writer::create(&path, &config, true).unwrap();
            let (mut sample, mut audio_at, mut last_key) = (Vec::new(), 0u64, None::<u64>);
            let mut snaps = Vec::new();
            let mut pts = first_ms * 1_000_000;
            let end = pts + 30_000_000_000;
            while pts < end {
                while mic && audio_at + 40_000_000 <= pts {
                    w.write_audio(0, &[0xfc, 0xff, 0xfe, 1], audio_at, 960).unwrap();
                    audio_at += 20_000_000;
                }
                let key = last_key.is_none_or(|k| pts >= k + 2_000_000_000);
                if key {
                    last_key = Some(pts);
                }
                let mut au = vec![0, 0, 0, 1, if key { 0x65 } else { 0x41 }];
                au.extend([5u8; 60]);
                avc::annexb_to_sample(VideoCodec::H264, &au, &mut sample);
                w.write_video(&sample, pts, key).unwrap();
                pts += 33_333_333;
                // crashes: right after the first fragments, and later
                if [5, 9, 17, 29].iter().any(|s| pts / 1_000_000_000 == first_ms / 1000 + s && pts % 1_000_000_000 < 33_333_333) {
                    let snap = d.join(format!("crash-{pts}.mp4"));
                    std::fs::copy(&path, &snap).unwrap();
                    snaps.push(snap);
                }
            }
            drop(w);
            assert!(snaps.len() >= 4);
            for snap in snaps {
                let on_disk = cast_mux::inspect::inspect_file(&snap).unwrap().duration_s();
                let r = cast_mux::recover::finish_interrupted(&snap, &snap.with_extension("keep"))
                    .unwrap_or_else(|e| panic!("first frame at {first_ms} ms, sound {mic}: {} refused: {e}", snap.display()));
                assert!((r.duration_s - on_disk).abs() < 1e-6 && r.cut_bytes == 0, "{first_ms} ms {mic}: {r:?}, {on_disk} s on disk");
            }
        }
    }
}

/// Sound that starts late (the desktop's came 9 s in): silent packets precede it from the start, so both tracks start
/// at 0 and a player reads the recording's length (round 28: 37.47 s read as 46.56).
#[test]
fn late_sound_starts_with_the_recording() {
    let path = test_root().join("vfr").join("late-sound.mp4");
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    let _ = std::fs::remove_file(&path);
    let config = Config {
        video: Some(VideoTrack { codec: VideoCodec::H264, width: 640, height: 360, config: avc::avcc(PARAMS).unwrap() }),
        audio: vec![AudioTrack { channels: 2, pre_skip: 312, input_sample_rate: 48_000, name: "Som".into() }],
        fragment_ns: 2_000_000_000,
        sync: false,
    };
    let mut w = Writer::create(&path, &config, false).unwrap();
    let mut sample = Vec::new();
    let mut audio_at = 9_110_333_333u64;
    for i in 0..20 * 30u64 {
        let pts = i * 1_000_000_000 / 30;
        while audio_at <= pts {
            w.write_audio(0, &[0xfc, 0xff, 0xfe, 1], audio_at, 960).unwrap();
            audio_at += 20_000_000;
        }
        let key = i % 60 == 0;
        let mut au = vec![0, 0, 0, 1, if key { 0x65 } else { 0x41 }];
        au.extend([3u8; 30]);
        avc::annexb_to_sample(VideoCodec::H264, &au, &mut sample);
        w.write_video(&sample, pts, key).unwrap();
    }
    w.finish().unwrap();
    let i = cast_mux::inspect::inspect_file(&path).unwrap();
    let sound = i.audio().next().unwrap();
    // from the recording's start exactly, as the picture (round 33: some ms in were read as that much longer)
    assert_eq!(sound.first_ticks, Some(0), "{i:?}");
    // the real sound is where it was: its first packet at 9.11 s (silence before it)
    assert!(sound.samples as u64 > 9_110 / 20, "{}", sound.samples);
    if let Ok(out) =
        std::process::Command::new("ffprobe").args(["-v", "error", "-show_entries", "format=duration", "-of", "csv=p=0"]).arg(&path).output()
    {
        let read: f64 = String::from_utf8_lossy(&out.stdout).trim().parse().unwrap_or(f64::NAN);
        assert!((read - i.duration_s()).abs() < 0.03, "ffprobe {read} s, the file {} s", i.duration_s());
    }
}

/// The silence before late sound ends where the sound starts: its first real packet is at its own time moved to the
/// nearest multiple of 2.5 ms (Opus's shortest packet, the silence's steps), never more than 1.25 ms, never up to 20
/// ms to fit 20 ms steps (round 30: the `pad_from0` mutant moved it unseen); the track starts at 0.
#[test]
fn late_sound_keeps_its_exact_time() {
    let path = test_root().join("vfr").join("late-sound-exact.mp4");
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    let _ = std::fs::remove_file(&path);
    let config = Config {
        video: Some(VideoTrack { codec: VideoCodec::H264, width: 640, height: 360, config: avc::avcc(PARAMS).unwrap() }),
        audio: vec![AudioTrack { channels: 2, pre_skip: 312, input_sample_rate: 48_000, name: "Som".into() }],
        fragment_ns: 2_000_000_000,
        sync: false,
    };
    let mut w = Writer::create(&path, &config, false).unwrap();
    let mut sample = Vec::new();
    // 3.0071 s: not a multiple of 20 ms
    let first_sound = 3_007_100_000u64;
    let mut audio_at = first_sound;
    for i in 0..8 * 30u64 {
        let pts = i * 1_000_000_000 / 30;
        while audio_at <= pts {
            w.write_audio(0, &[0xfc, 0xff, 0xfe, 1], audio_at, 960).unwrap();
            audio_at += 20_000_000;
        }
        let key = i % 60 == 0;
        let mut au = vec![0, 0, 0, 1, if key { 0x65 } else { 0x41 }];
        au.extend([3u8; 30]);
        avc::annexb_to_sample(VideoCodec::H264, &au, &mut sample);
        w.write_video(&sample, pts, key).unwrap();
    }
    w.finish().unwrap();
    // the sound run's samples, in order: (start, size); the silence packets are 1 byte, the sound's 4
    let d = std::fs::read(&path).unwrap();
    let boxes = |at: usize, end: usize| {
        let mut out = Vec::new();
        let mut i = at;
        while i + 8 <= end {
            let size = u32::from_be_bytes(d[i..i + 4].try_into().unwrap()) as usize;
            out.push((d[i + 4..i + 8].to_vec(), i, size));
            i += size;
        }
        out
    };
    let mut first_real = None;
    for (k, m, size) in boxes(0, d.len()) {
        if k != b"moof" || first_real.is_some() {
            continue;
        }
        for (k, t, tsize) in boxes(m + 8, m + size) {
            if k != b"traf" {
                continue;
            }
            let parts = boxes(t + 8, t + tsize);
            let at = |kind: &[u8]| parts.iter().find(|p| p.0 == kind).unwrap().1;
            if u32::from_be_bytes(d[at(b"tfhd") + 12..at(b"tfhd") + 16].try_into().unwrap()) != 2 {
                continue;
            }
            let mut time = u64::from_be_bytes(d[at(b"tfdt") + 12..at(b"tfdt") + 20].try_into().unwrap());
            let trun = at(b"trun");
            let n = u32::from_be_bytes(d[trun + 12..trun + 16].try_into().unwrap()) as usize;
            for j in 0..n {
                let e = trun + 20 + j * 12;
                let (dur, size) = (u32::from_be_bytes(d[e..e + 4].try_into().unwrap()), u32::from_be_bytes(d[e + 4..e + 8].try_into().unwrap()));
                if size > 1 && first_real.is_none() {
                    first_real = Some(time);
                }
                time += u64::from(dur);
            }
        }
    }
    let own = cast_core::clock::ns_to_ticks(first_sound, 48_000);
    let first_real = first_real.unwrap();
    assert!(first_real % 120 == 0 && first_real.abs_diff(own) <= 60, "the sound at {first_real}, its own time {own}");
    let i = cast_mux::inspect::inspect_file(&path).unwrap();
    assert_eq!(i.audio().next().unwrap().first_ticks, Some(0), "{i:?}");
}
