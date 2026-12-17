//! The length a recording says is the one players read, for every way its tracks can start and end (round 33: a sound
//! track that starts a few ms in and outlasts the picture was counted twice from its start: 22.358 s said and written,
//! 22.339 s read). Legitimate recordings from the real writer: a picture (none, from the start, its first frame late)
//! and up to two sounds (none, from 0, 13 ms in, 3 s in; ending before or after the picture), finished normally or
//! crashed and recovered. Each one: what the writer or the recovery says, what the file's header says (`mvhd`), and
//! where the latest track ends (players' formula: a track's end already counts its start) agree; with ffprobe (the
//! ignored test), what it reads agrees too, within 2 ms.

use std::path::{Path, PathBuf};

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
const MS: u64 = 1_000_000;

fn dir() -> PathBuf {
    let d = test_root().join("cast-mux-durations");
    std::fs::create_dir_all(&d).unwrap();
    d
}

/// A recording's picture: no video track (an ISO sound file: one sound; two, as the writer allows), a video track no
/// frame reached (a recording that has only its sound), or frames from the first to the last (in ms).
#[derive(Clone, Copy, Debug)]
enum Picture {
    NoTrack,
    NoFrames,
    Frames(u64, u64),
}

/// A recording's shape: its picture and its sounds (first packet, end, in ms).
#[derive(Clone, Debug)]
struct Shape {
    picture: Picture,
    sounds: Vec<(u64, u64)>,
}

fn shapes() -> Vec<Shape> {
    let pictures = [Picture::NoTrack, Picture::NoFrames, Picture::Frames(0, 6_000), Picture::Frames(2_600, 6_000)];
    let sound = |start: u64, after: bool| (start, if after { 6_800 } else { 5_200 });
    let mut sounds_a = vec![None];
    for start in [0, 13, 3_000] {
        for after in [false, true] {
            sounds_a.push(Some(sound(start, after)));
        }
    }
    let sounds_b = [None, Some(sound(3_000, true)), Some(sound(13, false))];
    let mut out = Vec::new();
    for p in pictures {
        for a in &sounds_a {
            for b in &sounds_b {
                let sounds: Vec<(u64, u64)> = [*a, *b].into_iter().flatten().collect();
                // (a file of nothing is no recording)
                let fits = match p {
                    Picture::NoTrack | Picture::NoFrames => !sounds.is_empty(),
                    Picture::Frames(..) => true,
                };
                if !fits {
                    continue;
                }
                out.push(Shape { picture: p, sounds });
            }
        }
    }
    out
}

/// Writes `shape` at `path`; returns the writer unfinished (to crash it) and the stop time (ns).
fn write(path: &Path, shape: &Shape) -> (Writer, u64) {
    let config = Config {
        video: (!matches!(shape.picture, Picture::NoTrack)).then(|| VideoTrack {
            codec: VideoCodec::H264,
            width: 640,
            height: 360,
            config: avc::avcc(PARAMS).unwrap(),
        }),
        audio: shape
            .sounds
            .iter()
            .enumerate()
            .map(|(k, _)| AudioTrack { channels: 2, pre_skip: 312, input_sample_rate: 48_000, name: format!("Som {k}") })
            .collect(),
        fragment_ns: 2_000_000_000,
        sync: false,
    };
    let _ = std::fs::remove_file(path);
    let mut w = Writer::create(path, &config, true).unwrap();
    // everything in time order, as the mux hands it over
    let mut events: Vec<(u64, Option<usize>)> = Vec::new();
    if let Picture::Frames(first, last) = shape.picture {
        let mut t = first * MS;
        while t <= last * MS {
            events.push((t, None));
            t += 33_333_333;
        }
    }
    for (k, (start, end)) in shape.sounds.iter().enumerate() {
        let mut t = start * MS;
        while t + 20 * MS <= end * MS {
            events.push((t, Some(k)));
            t += 20 * MS;
        }
    }
    events.sort_by_key(|e| (e.0, e.1.is_none()));
    let mut sample = Vec::new();
    let mut last_key = None::<u64>;
    for (t, what) in events {
        match what {
            Some(k) => w.write_audio(k, &[0xfc, 0xff, 0xfe, 1], t, 960).unwrap(),
            None => {
                let key = last_key.is_none_or(|l| t >= l + 2_000 * MS);
                if key {
                    last_key = Some(t);
                }
                let au = [&[0u8, 0, 0, 1, if key { 0x65 } else { 0x41 }][..], &[7u8; 40][..]].concat();
                avc::annexb_to_sample(VideoCodec::H264, &au, &mut sample);
                w.write_video(&sample, t, key).unwrap();
            }
        }
    }
    let picture_end = if let Picture::Frames(_, last) = shape.picture { Some(last) } else { None };
    let stop = picture_end.into_iter().chain(shape.sounds.iter().map(|s| s.1)).max().unwrap() * MS;
    (w, stop)
}

/// Players' formula on a file: where the latest track ends, from the recording's start (a track's end already counts
/// its start; ffprobe reads a sound-only file starting 3 s in and ending at 6.8 s as 6.8 s, whatever its header says).
fn players(p: &Path) -> f64 {
    let i = cast_mux::inspect::inspect_file(p).unwrap();
    i.tracks.iter().filter(|t| t.samples > 0).map(cast_mux::inspect::TrackInfo::end_s).fold(0.0, f64::max)
}

fn header(p: &Path) -> f64 {
    cast_mux::inspect::inspect_file(p).unwrap().movie_duration_ms as f64 / 1000.0
}

fn ffprobe(p: &Path) -> f64 {
    let out = std::process::Command::new("ffprobe")
        .args(["-v", "error", "-show_entries", "format=duration", "-of", "csv=p=0"])
        .arg(p)
        .output()
        .expect("ffprobe");
    String::from_utf8_lossy(&out.stdout).trim().parse().unwrap_or(f64::NAN)
}

/// Every shape, finished and crashed then recovered: (shape, what was said, the file).
fn each(name: &str, mut check: impl FnMut(&str, f64, &Path)) {
    for (n, shape) in shapes().iter().enumerate() {
        let what = format!("{name} {n} {shape:?}");
        // finished normally: the picture lasts until the stop
        let done = dir().join(format!("{name}-{n}-done.mp4"));
        let (mut w, stop) = write(&done, shape);
        w.end_at(stop);
        let s = w.finish().unwrap();
        check(&format!("{what} finished"), s.duration_ns as f64 / 1e9, &done);
        // crashed (what reached the disk), then recovered
        let crashed = dir().join(format!("{name}-{n}-crash.mp4"));
        let (w, _) = write(&crashed, shape);
        let copy = dir().join(format!("{name}-{n}-crash-copy.mp4"));
        std::fs::copy(&crashed, &copy).unwrap();
        drop(w);
        let keep = dir().join(format!(".recuperação-{name}-{n}"));
        let _ = std::fs::remove_dir_all(&keep);
        match cast_mux::recover::finish_interrupted(&copy, &keep) {
            Ok(r) => check(&format!("{what} crashed"), r.duration_s, &copy),
            Err(e) => assert!(players(&copy) == 0.0, "{what}: refused ({e}) with something on disk"),
        }
    }
}

/// What the writer or the recovery says, the header, and players' formula agree, for every shape; and with more than
/// one track, every track with media starts at 0 (what makes every player read the same: see the ffprobe test).
#[test]
fn every_start_and_end_says_the_length_players_read() {
    each("formula", |what, said, p| {
        let i = cast_mux::inspect::inspect_file(p).unwrap();
        if i.tracks.len() > 1 {
            let starts: Vec<_> = i.tracks.iter().filter(|t| t.samples > 0).map(|t| t.first_ticks).collect();
            assert!(starts.iter().all(|s| *s == Some(0)), "{what}: tracks start at {starts:?}");
        }
        let formula = players(p);
        assert!((said - formula).abs() < 0.002, "{what}: said {said}, players' formula {formula}");
        assert!((header(p) - formula).abs() < 0.002, "{what}: header {}, players' formula {formula}", header(p));
    });
}

/// And what ffprobe reads agrees, within 2 ms. Needs ffprobe.
#[test]
#[ignore]
fn every_start_and_end_says_what_ffprobe_reads() {
    let mut off = Vec::new();
    let mut checked = 0;
    each("ffprobe", |what, said, p| {
        let read = ffprobe(p);
        checked += 1;
        if read.is_nan() || (said - read).abs() > 0.002 || (header(p) - read).abs() > 0.002 {
            off.push(format!("{what}: said {said}, header {}, ffprobe {read}", header(p)));
        }
    });
    assert!(checked > 100 && off.is_empty(), "{checked} checked, off:\n{}", off.join("\n"));
}
