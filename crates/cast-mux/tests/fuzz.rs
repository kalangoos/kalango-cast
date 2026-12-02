//! Forged and corrupt files against the reader and the recovery (round 25): thousands of inputs mutated from real
//! recordings, with a fixed seed so every run is the same. Nothing panics, nothing takes long, and a file is written to
//! or moved aside only when the recovery proved it may be.

use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use cast_core::VideoCodec;
use cast_mux::inspect::{inspect, inspect_file};
use cast_mux::{avc, AudioTrack, Config, VideoTrack, Writer};

const PARAMS: &[u8] =
    &[0, 0, 0, 1, 0x67, 0x64, 0x00, 0x28, 0xac, 0xd9, 0x40, 0x78, 0x02, 0x27, 0xe5, 0x84, 0, 0, 0, 1, 0x68, 0xeb, 0xe3, 0xcb, 0x22, 0xc0];

fn dir() -> PathBuf {
    let d = Path::new(env!("CARGO_TARGET_TMPDIR")).join("cast-mux-fuzz");
    std::fs::create_dir_all(&d).unwrap();
    d
}

/// A recording written by the writer: `video` (60 fps, a keyframe every 2 s) and/or one Opus track, `seconds` long;
/// finished or not. Returns its bytes.
fn recording(name: &str, video: bool, seconds: u64, finish: bool) -> Vec<u8> {
    let path = dir().join(name);
    let _ = std::fs::remove_file(&path);
    let config = Config {
        video: video.then(|| VideoTrack { codec: VideoCodec::H264, width: 640, height: 360, config: avc::avcc(PARAMS).unwrap() }),
        audio: vec![AudioTrack { channels: 2, pre_skip: 312, input_sample_rate: 48_000, name: "Microfone".into() }],
        fragment_ns: 2_000_000_000,
        sync: false,
    };
    let mut w = Writer::create(&path, &config, false).unwrap();
    let mut sample = Vec::new();
    let mut audio_at = 0u64;
    for i in 0..seconds * 60 {
        let pts = i * 1_000_000_000 / 60;
        if video {
            let key = i % 120 == 0;
            let mut au = vec![0, 0, 0, 1, if key { 0x65 } else { 0x41 }];
            au.extend(std::iter::repeat_n((i % 251) as u8, if key { 400 } else { 60 }));
            avc::annexb_to_sample(VideoCodec::H264, &au, &mut sample);
            w.write_video(&sample, pts, key).unwrap();
        }
        while audio_at <= pts {
            w.write_audio(0, &[0xfc, 0xff, 0xfe, (audio_at / 20_000_000) as u8], audio_at, 960).unwrap();
            audio_at += 20_000_000;
        }
    }
    if finish {
        w.finish().unwrap();
    } else {
        drop(w);
    }
    let bytes = std::fs::read(&path).unwrap();
    let _ = std::fs::remove_file(&path);
    bytes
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

    fn below(&mut self, n: usize) -> usize {
        (self.next() % n.max(1) as u64) as usize
    }
}

/// The offsets of every box header in `data` (any depth): where a size field can be forged.
fn box_headers(data: &[u8]) -> Vec<usize> {
    let mut out = Vec::new();
    let containers: [&[u8; 4]; 9] = [b"moov", b"trak", b"mdia", b"minf", b"stbl", b"mvex", b"moof", b"traf", b"udta"];
    let mut stack = vec![(0usize, data.len())];
    while let Some((mut at, end)) = stack.pop() {
        while at + 8 <= end {
            let size = u32::from_be_bytes(data[at..at + 4].try_into().unwrap()) as usize;
            if size < 8 || at + size > end {
                break;
            }
            out.push(at);
            if containers.iter().any(|c| &data[at + 4..at + 8] == *c) {
                stack.push((at + 8, at + size));
            }
            at += size;
        }
    }
    out
}

/// One mutation of `base`: a forged size, a forged word, flipped bytes or a cut.
fn mutate(base: &[u8], rng: &mut Rng) -> Vec<u8> {
    let mut d = base.to_vec();
    let heads = box_headers(base);
    match rng.below(5) {
        0 => {
            let at = heads[rng.below(heads.len())];
            let len = d.len() as u32;
            let v =
                [0, 1, 7, 8, 9, len, len.wrapping_sub(at as u32), len.wrapping_sub(32), 0xffff_ffff, 0xf000_0000, rng.next() as u32][rng.below(11)];
            d[at..at + 4].copy_from_slice(&v.to_be_bytes());
        }
        1 => {
            // a word inside a box's body: counts, flags, ids, timescales, offsets
            let at = heads[rng.below(heads.len())] + 8 + 4 * rng.below(8);
            if at + 4 <= d.len() {
                let v = [0, 1, 0xffff_ffff, 0x7fff_ffff, 99, rng.next() as u32][rng.below(6)];
                d[at..at + 4].copy_from_slice(&v.to_be_bytes());
            }
        }
        2 => {
            for _ in 0..1 + rng.below(8) {
                let at = rng.below(d.len());
                d[at] ^= 1 << rng.below(8);
            }
        }
        3 => {
            let at = rng.below(d.len());
            d.truncate(at);
        }
        _ => {
            // a type changed (free↔moof, moov→free…)
            let at = heads[rng.below(heads.len())];
            let kinds: [&[u8; 4]; 6] = [b"free", b"moof", b"mdat", b"moov", b"mfra", b"skip"];
            d[at + 4..at + 8].copy_from_slice(kinds[rng.below(kinds.len())]);
        }
    }
    d
}

/// Thousands of mutated recordings (unfinished, finished, sound-only, empty): reading and recovering never panic nor
/// take long; the recovery either refuses without changing a byte, or leaves a finished recording of ours no longer
/// than the one the input was made from.
#[test]
fn forged_and_corrupt_files_never_panic_nor_hang() {
    let bases = [
        recording("base-video.mp4", true, 6, false),
        recording("base-finished.mp4", true, 4, true),
        recording("base-iso.mp4", false, 6, false),
        recording("base-empty.mp4", true, 0, false),
    ];
    let mut rng = Rng(0x5eed_1234_abcd_0001);
    let keep = dir().join(".recuperação");
    let path = dir().join("case.mp4");
    let cases = 2_000;
    let (mut finished, mut set_aside) = (0, 0);
    let started = Instant::now();
    for n in 0..cases {
        let base = &bases[n % bases.len()];
        let data = mutate(base, &mut rng);
        let _ = std::fs::remove_file(&path);
        let _ = std::fs::remove_dir_all(&keep);
        std::fs::write(&path, &data).unwrap();
        let t = Instant::now();
        let result = std::panic::catch_unwind(|| {
            let _ = inspect(&data);
            let _ = inspect_file(&path);
            let _ = cast_mux::recover::check(&path);
            // as `kalango-cast recover` does: set aside when nothing was recorded, else finish
            match cast_mux::recover::set_aside_if_nothing(&path, &keep, true) {
                Ok(Some(moved)) => Ok(Err(moved)),
                _ => cast_mux::recover::finish_interrupted(&path, &keep).map(Ok),
            }
        });
        assert!(t.elapsed() < Duration::from_secs(5), "case {n}: {:?}", t.elapsed());
        let Ok(result) = result else { panic!("case {n} panicked") };
        let header_len: usize = top_level(base).iter().take(2).map(|b| b.1).sum();
        match result {
            // set aside (never deleted): only a file that is exactly a header the writer makes, or empty
            Ok(Err(moved)) => {
                assert_eq!(std::fs::read(&moved).unwrap(), data, "case {n}: set aside, yet changed");
                assert!(data.is_empty() || data.len() == header_len, "case {n}: set aside, yet {} bytes", data.len());
                set_aside += 1;
            }
            // refused: not a byte changed
            Err(_) => assert_eq!(std::fs::read(&path).unwrap(), data, "case {n}: refused, yet changed"),
            // finished: a finished recording of ours, never longer than what the base held
            Ok(Ok(r)) => {
                let i = inspect_file(&path).unwrap();
                assert!(i.is_ours() && !i.is_unfinished(), "case {n}: finished, yet {i:?}");
                // (a forged word inside an index the writer had already published is the file's own index: what it
                // says is what plays; anything else never makes it longer)
                let published: Vec<_> = top_level(base).into_iter().filter(|b| &b.2 == b"moof").collect();
                let in_published =
                    data.iter().zip(base.iter()).enumerate().any(|(at, (a, b))| a != b && published.iter().any(|p| (p.0..p.0 + p.1).contains(&at)));
                if !in_published {
                    let most = inspect(base).duration_s() + 0.5;
                    assert!(r.duration_s <= most, "case {n}: {} s from a {most} s recording", r.duration_s);
                }
                finished += 1;
            }
        }
    }
    eprintln!("{finished} finished, {set_aside} set aside");
    eprintln!("{cases} cases in {:?}", started.elapsed());
    let _ = std::fs::remove_dir_all(&keep);
}

/// The round-25 cases, each on its own: every `trun` claiming 4 billion samples (read in no time: a count is bounded by
/// its box's bytes), an empty `tkhd`, `mdhd` and `tfdt`, a timescale of 0: no panic, and quickly.
#[test]
fn forged_counts_empty_boxes_and_zero_timescales() {
    let base = recording("named-cases.mp4", true, 6, false);
    let heads = box_headers(&base);
    let at = |kind: &[u8; 4]| heads.iter().copied().filter(|h| &base[h + 4..h + 8] == kind).collect::<Vec<_>>();
    let mut counts = base.clone();
    for h in at(b"trun") {
        counts[h + 12..h + 16].copy_from_slice(&0xffff_ffffu32.to_be_bytes());
    }
    let t = Instant::now();
    let i = inspect(&counts);
    assert!(t.elapsed() < Duration::from_millis(500), "{:?}", t.elapsed());
    assert!(i.tracks.iter().all(|t| t.samples < 10_000), "no more samples than the boxes hold");
    for kind in [b"tkhd", b"mdhd", b"tfdt"] {
        let mut d = base.clone();
        for h in at(kind) {
            // the box made empty: its size 8, the rest of its bytes a `free` box
            let size = u32::from_be_bytes(d[h..h + 4].try_into().unwrap());
            d[h..h + 4].copy_from_slice(&8u32.to_be_bytes());
            d[h + 8..h + 12].copy_from_slice(&(size - 8).to_be_bytes());
            d[h + 12..h + 16].copy_from_slice(b"free");
        }
        let _ = inspect(&d);
    }
    let mut zero = base.clone();
    for h in at(b"mdhd") {
        // version 0: the timescale is the word at body offset 12
        zero[h + 8 + 12..h + 8 + 16].copy_from_slice(&0u32.to_be_bytes());
    }
    let i = inspect(&zero);
    assert!(i.duration_s().is_finite());
}

/// The top-level boxes of `data`: (offset, size, type).
fn top_level(data: &[u8]) -> Vec<(usize, usize, [u8; 4])> {
    let mut out = Vec::new();
    let mut at = 0;
    while at + 8 <= data.len() {
        let size = u32::from_be_bytes(data[at..at + 4].try_into().unwrap()) as usize;
        out.push((at, size, data[at + 4..at + 8].try_into().unwrap()));
        at += size;
    }
    out
}

/// A finished ISO sound track followed by a whole fragment never published (round 25: it was published, then the
/// recovery refused, the file written): refused before a byte is written.
#[test]
fn a_finished_sound_track_is_refused_before_anything_is_written() {
    let mut data = recording("finished-iso.mp4", false, 6, true);
    let boxes = top_level(&data);
    let (moof, _, _) = *boxes.iter().rev().find(|b| &b.2 == b"moof").unwrap();
    let seq = u32::from_be_bytes(data[moof + 20..moof + 24].try_into().unwrap());
    let mut extra = data[moof..].to_vec();
    extra[4..8].copy_from_slice(b"free");
    extra[20..24].copy_from_slice(&(seq + 1).to_be_bytes());
    data.extend_from_slice(&extra);
    let path = dir().join("finished-iso-extra.mp4");
    let _ = std::fs::remove_file(&path);
    std::fs::write(&path, &data).unwrap();
    assert!(cast_mux::recover::check(&path).unwrap().is_none());
    assert!(cast_mux::recover::finish_interrupted(&path, &dir().join(".recuperação-iso")).is_err());
    assert_eq!(std::fs::read(&path).unwrap(), data, "not a byte written");
}
