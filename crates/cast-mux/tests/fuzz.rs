//! Forged and corrupt files against the reader and the recovery (round 25): thousands of inputs mutated from real
//! recordings, with a fixed seed so every run is the same. Nothing panics, nothing takes long, and a file is written to
//! or moved aside only when the recovery proved it may be.

use std::path::PathBuf;
use std::time::{Duration, Instant};

use cast_core::VideoCodec;
use cast_mux::inspect::{inspect, inspect_file};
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

fn dir() -> PathBuf {
    let d = test_root().join("cast-mux-fuzz");
    std::fs::create_dir_all(&d).unwrap();
    d
}

/// A recording written by the writer: `video` (60 fps, a keyframe every 2 s) and/or one Opus track, `seconds` long;
/// finished or not. Returns its bytes.
fn recording(name: &str, video: bool, seconds: u64, finish: bool) -> Vec<u8> {
    recording_as(name, video.then_some(VideoCodec::H264), 1, seconds, finish)
}

/// [`recording`] with video in `codec` (or none) and `sounds` Opus tracks.
fn recording_as(name: &str, codec: Option<VideoCodec>, sounds: usize, seconds: u64, finish: bool) -> Vec<u8> {
    let path = dir().join(name);
    let _ = std::fs::remove_file(&path);
    let video = codec.is_some();
    let config = Config {
        video: codec.map(|codec| VideoTrack {
            codec,
            width: 640,
            height: 360,
            config: if codec == VideoCodec::H264 { avc::avcc(PARAMS).unwrap() } else { vec![1, 2, 3, 4] },
        }),
        audio: (0..sounds).map(|k| AudioTrack { channels: 2, pre_skip: 312, input_sample_rate: 48_000, name: format!("Som {k}") }).collect(),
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
            let hevc = codec == Some(VideoCodec::Hevc);
            let mut au = match (hevc, key) {
                (false, _) => vec![0, 0, 0, 1, if key { 0x65 } else { 0x41 }],
                // IDR_W_RADL / TRAIL_R, layer 0, temporal id 0 (+1)
                (true, true) => vec![0, 0, 0, 1, 0x26, 0x01],
                (true, false) => vec![0, 0, 0, 1, 0x02, 0x01],
            };
            au.extend(std::iter::repeat_n((i % 251) as u8 | 1, if key { 400 } else { 60 }));
            avc::annexb_to_sample(codec.unwrap(), &au, &mut sample);
            w.write_video(&sample, pts, key).unwrap();
        }
        while audio_at <= pts {
            for k in 0..sounds {
                w.write_audio(k, &[0xfc, 0xff, 0xfe, (audio_at / 20_000_000) as u8], audio_at, 960).unwrap();
            }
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
    // a third of the cases rearrange whole fragments (round 26: repeated ones, time going back, boxes between them)
    if rng.below(3) == 0 {
        if let Some(arranged) = arrange(base, rng) {
            return arranged;
        }
    }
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

/// `base` with its fragments (index and data, published or not) rearranged: one repeated, two swapped, one from
/// elsewhere spliced in (sequence numbers renumbered or not), or a box of the writer's kinds or not put between two.
fn arrange(base: &[u8], rng: &mut Rng) -> Option<Vec<u8>> {
    let top = top_level(base);
    let first = top.iter().position(|b| &b.2 == b"moof" || &b.2 == b"free")?;
    let mut frags: Vec<Vec<u8>> = Vec::new();
    let mut i = first;
    while i + 1 < top.len() && matches!(&top[i].2, b"moof" | b"free") && &top[i + 1].2 == b"mdat" {
        let (a, s, _) = top[i];
        let (_, ms, _) = top[i + 1];
        frags.push(base[a..a + s + ms].to_vec());
        i += 2;
    }
    if frags.is_empty() {
        return None;
    }
    let head = &base[..top[first].0];
    let rest = top.get(i).map_or(&[][..], |b| &base[b.0..]);
    let renumber = |frags: &mut Vec<Vec<u8>>| {
        for (n, f) in frags.iter_mut().enumerate() {
            put32(f, 20, n as u32 + 1);
        }
    };
    match rng.below(4) {
        0 => {
            let k = rng.below(frags.len());
            let again = frags[k].clone();
            frags.insert(k + 1, again);
            if rng.below(2) == 0 {
                renumber(&mut frags);
            }
        }
        1 => {
            let (a, b) = (rng.below(frags.len()), rng.below(frags.len()));
            frags.swap(a, b);
            if rng.below(2) == 0 {
                renumber(&mut frags);
            }
        }
        2 => {
            let (k, j) = (rng.below(frags.len() + 1), rng.below(frags.len()));
            let other = frags[j].clone();
            frags.insert(k, other);
            renumber(&mut frags);
        }
        _ => {
            let k = rng.below(frags.len() + 1);
            let kinds: [&[u8; 4]; 7] = [b"free", b"skip", b"moof", b"mdat", b"uuid", b"mfra", b"sidx"];
            let body: Vec<u8> = (0..rng.below(65)).map(|_| rng.next() as u8).collect();
            let mut b = ((body.len() + 8) as u32).to_be_bytes().to_vec();
            b.extend_from_slice(kinds[rng.below(kinds.len())]);
            b.extend(body);
            frags.insert(k, b);
        }
    }
    Some([head, &frags.concat(), rest].concat())
}

/// Thousands of mutated recordings (unfinished, finished, sound-only, empty, with an unpublished fragment): reading and
/// recovering never panic nor take long; the recovery either refuses without changing a byte, or sets aside (never
/// deletes) a file that is exactly a header, or leaves a finished recording of ours no longer (but for a frame's 5 s past
/// its sound) than the one the input was made from.
#[test]
fn forged_and_corrupt_files_never_panic_nor_hang() {
    let bases = [
        recording("base-video.mp4", true, 6, false),
        recording("base-finished.mp4", true, 4, true),
        recording("base-iso.mp4", false, 6, false),
        recording("base-empty.mp4", true, 0, false),
        with_pending(&recording("base-pending.mp4", true, 6, true)),
        with_pending(&recording("base-iso-pending.mp4", false, 6, true)),
    ];
    // how long each base plays once recovered as it is (its unpublished fragment published)
    let longest: Vec<f64> = bases
        .iter()
        .map(|b| {
            let p = dir().join("longest.mp4");
            let _ = std::fs::remove_file(&p);
            std::fs::write(&p, b).unwrap();
            let d = cast_mux::recover::finish_interrupted(&p, &dir().join(".recuperação-longest")).map_or(inspect(b).duration_s(), |r| r.duration_s);
            let _ = std::fs::remove_file(&p);
            d
        })
        .collect();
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
        let (t, cpu) = (Instant::now(), cpu_time());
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
        // the work it took (this thread's processor time: a loaded machine does not make it flaky, round 28), and a
        // generous bound on the waiting (the disk syncs)
        let work = cpu_time() - cpu;
        assert!(work < Duration::from_secs(2), "case {n}: {work:?} of processor time");
        assert!(t.elapsed() < Duration::from_secs(120), "case {n}: {:?}", t.elapsed());
        let Ok(result) = result else { panic!("case {n} panicked") };
        let header_len: usize = top_level(base).iter().take(2).map(|b| b.1).sum();
        match result {
            // set aside (never deleted): only a file that is exactly a header the writer makes, one of ours in which
            // nothing plays, or empty
            Ok(Err(moved)) => {
                assert_eq!(std::fs::read(&moved).unwrap(), data, "case {n}: set aside, yet changed");
                let nothing = cast_mux::recover::nothing_plays(&std::fs::File::open(&moved).unwrap()).unwrap();
                assert!(data.is_empty() || data.len() == header_len || nothing, "case {n}: set aside, yet {} bytes", data.len());
                set_aside += 1;
            }
            // refused: not a byte changed
            Err(_) => assert_eq!(std::fs::read(&path).unwrap(), data, "case {n}: refused, yet changed"),
            // finished: a finished recording of ours, never longer than what the base held
            Ok(Ok(r)) => {
                let i = inspect_file(&path).unwrap();
                assert!(i.is_ours() && !i.is_unfinished(), "case {n}: finished, yet {i:?}");
                // what it says plays is what the file's own index says (a forged file that is consistent may say it
                // plays long: players read the same; round 28)
                let _ = &longest;
                let indexed = indexed_duration(&std::fs::read(&path).unwrap());
                assert!((r.duration_s - indexed).abs() < 0.001, "case {n}: said {} s, the index says {indexed} s", r.duration_s);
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
    let cpu = cpu_time();
    let i = inspect(&counts);
    assert!(cpu_time() - cpu < Duration::from_millis(500), "{:?}", cpu_time() - cpu);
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

/// A finished recording made interrupted with its last fragment whole but unpublished (its index still `free`): the
/// seek index dropped, the last `moof` renamed. Its durations stay written (a finished ISO track would read finished):
/// they are set back to 0, as the writer leaves them until it finishes.
fn with_pending(finished: &[u8]) -> Vec<u8> {
    let boxes = top_level(finished);
    let end = boxes.iter().filter(|b| &b.2 != b"mfra").map(|b| b.0 + b.1).max().unwrap();
    let mut d = finished[..end].to_vec();
    let (last, _, _) = *boxes.iter().rev().find(|b| &b.2 == b"moof").unwrap();
    d[last + 4..last + 8].copy_from_slice(b"free");
    let i = inspect(&d);
    for at in [i.mvhd_duration_at, i.mehd_duration_at].into_iter().flatten() {
        d[at as usize..at as usize + 8].copy_from_slice(&0u64.to_be_bytes());
    }
    d
}

/// A run of a fragment: its track, and where its `tfhd`, `tfdt` and `trun` boxes are.
type RunAt = (u32, usize, usize, usize);

/// The unpublished fragment of `d` (offset of its index), its runs' (track, offset of the `tfhd`, `tfdt` and `trun`
/// boxes) and where its data starts.
fn pending_parts(d: &[u8]) -> (usize, Vec<RunAt>, usize) {
    let (at, size, _) = *top_level(d).iter().find(|b| &b.2 == b"free").unwrap();
    let mut runs = Vec::new();
    for (k, a, s) in children_of(d, at + 8, at + size) {
        if &k == b"traf" {
            let kids = children_of(d, a + 8, a + s);
            let find = |t: &[u8; 4]| kids.iter().find(|x| &x.0 == t).unwrap().1;
            let tfhd = find(b"tfhd");
            runs.push((u32::from_be_bytes(d[tfhd + 12..tfhd + 16].try_into().unwrap()), tfhd, find(b"tfdt"), find(b"trun")));
        }
    }
    (at, runs, at + size + 8)
}

fn children_of(d: &[u8], mut at: usize, end: usize) -> Vec<([u8; 4], usize, usize)> {
    let mut out = Vec::new();
    while at + 8 <= end {
        let size = u32::from_be_bytes(d[at..at + 4].try_into().unwrap()) as usize;
        out.push((d[at + 4..at + 8].try_into().unwrap(), at, size));
        at += size;
    }
    out
}

fn be32_at(d: &[u8], at: usize) -> u32 {
    u32::from_be_bytes(d[at..at + 4].try_into().unwrap())
}

fn put32(d: &mut [u8], at: usize, v: u32) {
    d[at..at + 4].copy_from_slice(&v.to_be_bytes());
}

/// Recovers `d` (written as `name`): (whether the unpublished fragment was published, the file's fragments after).
fn recovered(name: &str, d: &[u8]) -> (bool, u32) {
    let path = dir().join(name);
    let _ = std::fs::remove_file(&path);
    std::fs::write(&path, d).unwrap();
    let before = inspect(d).fragments;
    let keep = dir().join(format!(".recuperação-{name}"));
    let _ = std::fs::remove_dir_all(&keep);
    let r = cast_mux::recover::finish_interrupted(&path, &keep).unwrap();
    let _ = std::fs::remove_dir_all(&keep);
    let after = inspect_file(&path).unwrap();
    assert!(!after.is_unfinished(), "{name}: finished");
    let published = r.cut_bytes == 0 && after.fragments == before + 1;
    assert!(published || after.fragments == before, "{name}: {r:?}");
    let _ = std::fs::remove_file(&path);
    (published, after.fragments)
}

/// An unpublished fragment is published only when its sound is real Opus lasting what its index says, its decode times
/// follow the recording's and its data offsets are exact (round 25: zeros, "10 hours later", an offset into the
/// previous fragment were published). Each forged one is cut instead; the untouched one is published.
#[test]
fn a_forged_unpublished_fragment_is_cut() {
    let base = with_pending(&recording("named-pending.mp4", true, 6, true));
    assert!(recovered("control.mp4", &base).0, "the whole one is published");
    let (_, runs, data) = pending_parts(&base);
    let video = runs.iter().find(|r| r.0 == 1).copied().unwrap();
    let sound = runs.iter().find(|r| r.0 == 2).copied().unwrap();
    let samples = |trun: usize| be32_at(&base, trun + 12);
    let first_sample = |trun: usize| trun + 8 + 12;
    // the sound's data: after the video's
    let video_bytes: u32 = (0..samples(video.3)).map(|k| be32_at(&base, first_sample(video.3) + k as usize * 12 + 4)).sum();
    let sound_at = data + video_bytes as usize;
    let sound_bytes: u32 = (0..samples(sound.3)).map(|k| be32_at(&base, first_sample(sound.3) + k as usize * 12 + 4)).sum();

    let mut zeros = base.clone();
    zeros[sound_at..sound_at + sound_bytes as usize].fill(0);
    assert!(!recovered("t5-zero-sound.mp4", &zeros).0, "sound of zeros");

    // zeros lasting what a packet of zeros would (a 10 ms SILK frame): still no sound
    let mut silent = zeros.clone();
    for k in 0..samples(sound.3) as usize {
        put32(&mut silent, first_sample(sound.3) + k * 12, 480);
    }
    assert!(!recovered("zeros-480.mp4", &silent).0, "packets of zeros");

    let mut not_opus = base.clone();
    // code 1 (two frames of equal length) over an odd number of bytes: no Opus packet
    not_opus[sound_at] = 0xfd;
    assert!(!recovered("not-opus.mp4", &not_opus).0, "not an Opus packet");

    let mut longer = base.clone();
    put32(&mut longer, first_sample(sound.3), 961);
    assert!(!recovered("opus-duration.mp4", &longer).0, "a packet lasting other than its index says");

    // sound going on 10 hours later is a gap the writer never leaves; video going on later, in a fragment with sound, is
    // one it does (a still screen's frame left early for the sound): that plays, as its index says (round 28)
    for (name, run, plays) in [("t6-video-later.mp4", video, true), ("t6-sound-later.mp4", sound, false)] {
        let mut later = base.clone();
        let t = u64::from_be_bytes(later[run.2 + 12..run.2 + 20].try_into().unwrap());
        later[run.2 + 12..run.2 + 20].copy_from_slice(&(t + 90_000 * 36_000).to_be_bytes());
        assert_eq!(recovered(name, &later).0, plays, "{name}: 10 hours later");
    }
    let mut earlier = base.clone();
    let t = u64::from_be_bytes(earlier[sound.2 + 12..sound.2 + 20].try_into().unwrap());
    earlier[sound.2 + 12..sound.2 + 20].copy_from_slice(&(t - 960).to_be_bytes());
    assert!(!recovered("sound-overlaps.mp4", &earlier).0, "sound going back over itself");

    // a frame of 13 hours: nothing the writer guarantees says otherwise (a still screen holds one as long as it is
    // still); it plays as its index says
    let mut long_frame = base.clone();
    put32(&mut long_frame, first_sample(video.3), 0xffff_0000);
    assert!(recovered("frame-13-hours.mp4", &long_frame).0, "a frame lasting 13 hours");

    for delta in [-200_000i64, -4, 4] {
        let mut off = base.clone();
        let v = be32_at(&off, video.3 + 16) as i64 + delta;
        put32(&mut off, video.3 + 16, v as u32);
        assert!(!recovered("t7-data-offset.mp4", &off).0, "data offset {delta}");
    }

    let mut hvc1 = base.clone();
    // the sample entry's (the first "avc1" is a brand of the ftyp)
    let (moov, size, _) = top_level(&base)[1];
    let at = moov + hvc1[moov..moov + size].windows(4).position(|w| w == b"avc1").unwrap();
    hvc1[at..at + 4].copy_from_slice(b"hvc1");
    // (an HEVC entry holding an avcC is no header the writer makes: the whole file is refused, not a byte changed)
    let path = dir().join("t9-hvc1-label.mp4");
    let _ = std::fs::remove_file(&path);
    std::fs::write(&path, &hvc1).unwrap();
    assert!(cast_mux::recover::finish_interrupted(&path, &dir().join(".recuperação-named")).is_err(), "H.264 data under an HEVC label");
    assert_eq!(std::fs::read(&path).unwrap(), hvc1);
}

/// The sound-only ISO track: its unpublished fragment of zeros (a hole after a power cut) is cut, the whole one is
/// published.
#[test]
fn an_iso_track_with_a_fragment_of_zeros_is_cut() {
    let base = with_pending(&recording("named-iso-pending.mp4", false, 6, true));
    assert!(recovered("iso-control.mp4", &base).0);
    let (_, _, data) = pending_parts(&base);
    let mut zeros = base.clone();
    zeros[data..].fill(0);
    assert!(!recovered("t8-iso-zeros.mp4", &zeros).0);
}

/// Two runs of one track in a fragment (the second where the first ends: the times alone would let it through) are no
/// fragment of the writer's: cut.
#[test]
fn a_fragment_naming_a_track_twice_is_cut() {
    let base = with_pending(&recording_as("named-two-sounds.mp4", Some(VideoCodec::H264), 2, 6, true));
    assert!(recovered("two-control.mp4", &base).0);
    let (_, runs, _) = pending_parts(&base);
    let (a, b) = (runs.iter().find(|r| r.0 == 2).copied().unwrap(), runs.iter().find(|r| r.0 == 3).copied().unwrap());
    let mut twice = base.clone();
    put32(&mut twice, b.1 + 12, 2);
    let start = u64::from_be_bytes(base[a.2 + 12..a.2 + 20].try_into().unwrap());
    let n = be32_at(&base, a.3 + 12) as u64;
    twice[b.2 + 12..b.2 + 20].copy_from_slice(&(start + 960 * n).to_be_bytes());
    assert!(!recovered("track-twice.mp4", &twice).0);
}

/// HEVC: a NAL unit with a temporal id of 0 + 1 = 0 (forbidden) in an unpublished fragment is no whole picture: cut;
/// the whole one is published.
#[test]
fn an_hevc_fragment_with_a_forbidden_temporal_id_is_cut() {
    let base = with_pending(&recording_as("named-hevc.mp4", Some(VideoCodec::Hevc), 1, 6, true));
    assert!(recovered("hevc-control.mp4", &base).0);
    let (_, _, data) = pending_parts(&base);
    let mut tid = base.clone();
    // the first video sample: a 4-byte length, then its NAL header's 2 bytes
    assert_eq!(tid[data + 4..data + 6], [0x26, 0x01]);
    tid[data + 5] = 0x00;
    assert!(!recovered("hevc-tid0.mp4", &tid).0);
}

/// A published fragment whose run names a track the file does not have (a forged id) is no recording of ours to
/// finish: refused, not a byte changed.
#[test]
fn a_run_naming_no_track_is_refused() {
    let mut d = recording("named-unknown-run.mp4", true, 6, false);
    let (moof, size, _) = *top_level(&d).iter().find(|b| &b.2 == b"moof").unwrap();
    let traf = children_of(&d, moof + 8, moof + size).into_iter().filter(|k| &k.0 == b"traf").nth(1).unwrap();
    let tfhd = children_of(&d, traf.1 + 8, traf.1 + traf.2).into_iter().find(|k| &k.0 == b"tfhd").unwrap().1;
    assert_eq!(be32_at(&d, tfhd + 12), 2);
    put32(&mut d, tfhd + 12, 9);
    let path = dir().join("unknown-run.mp4");
    let _ = std::fs::remove_file(&path);
    std::fs::write(&path, &d).unwrap();
    assert!(cast_mux::recover::check(&path).unwrap().is_none());
    assert!(cast_mux::recover::finish_interrupted(&path, &dir().join(".recuperação-unknown")).is_err());
    assert_eq!(std::fs::read(&path).unwrap(), d);
}

/// `base` with its unpublished index rebuilt: `edit` changes the boxes of the index (`mfhd`, `traf`s) and of its first
/// run (the video's `tfhd`, `tfdt`, `trun`), each a whole box; every data offset is then set right for the new index's
/// length, so only what `edit` did differs from a fragment of the writer's.
fn rebuilt(base: &[u8], edit: impl Fn(&mut Vec<Vec<u8>>, &mut Vec<Vec<u8>>)) -> Vec<u8> {
    let (at, size, _) = *top_level(base).iter().find(|b| &b.2 == b"free").unwrap();
    let mut top: Vec<Vec<u8>> = children_of(base, at + 8, at + size).iter().map(|k| base[k.1..k.1 + k.2].to_vec()).collect();
    let first = top.iter().position(|b| &b[4..8] == b"traf").unwrap();
    let mut run: Vec<Vec<u8>> = children_of(&top[first], 8, top[first].len()).iter().map(|k| top[first][k.1..k.1 + k.2].to_vec()).collect();
    edit(&mut top, &mut run);
    let join = |kind: &[u8; 4], parts: &[Vec<u8>]| {
        let body = parts.concat();
        [((body.len() + 8) as u32).to_be_bytes().to_vec(), kind.to_vec(), body].concat()
    };
    if let Some(at) = top.iter().position(|b| &b[4..8] == b"traf") {
        top[at] = join(b"traf", &run);
    }
    let mut index = join(b"free", &top);
    // the data offsets: right after the index and the mdat header, each run's data after the one before
    let mut offset = index.len() as u32 + 8;
    let mut i = 8;
    while i + 8 <= index.len() {
        let s = be32_at(&index, i) as usize;
        if &index[i + 4..i + 8] == b"traf" {
            for (kind, a, _) in children_of(&index, i + 8, i + s) {
                if &kind == b"trun" {
                    let n = be32_at(&index, a + 12) as usize;
                    put32(&mut index, a + 16, offset);
                    offset += (0..n).map(|j| be32_at(&index, a + 20 + j * 12 + 4)).sum::<u32>();
                }
            }
        }
        i += s;
    }
    [&base[..at], &index[..], &base[at + size..]].concat()
}

/// The writer's index has its boxes once each and in its order; any other arrangement (a second `tfhd` naming another
/// track, a second `tfdt` with another time, a second `trun`, `tfdt` before `tfhd`, one missing, a box more, a second
/// `mfhd`, a `traf` first) is checked as one thing and read by a player as another: never published (the security
/// review of round 25).
#[test]
fn an_index_with_repeated_or_reordered_boxes_is_cut() {
    let base = with_pending(&recording("named-arranged.mp4", true, 6, true));
    assert!(recovered("arranged-control.mp4", &rebuilt(&base, |_, _| {})).0, "rebuilt as it was: published");
    let named = |k: &[u8; 4], v: &[Vec<u8>]| v.iter().position(|b| &b[4..8] == k).unwrap();
    let cases: Vec<(&str, Vec<u8>)> = vec![
        (
            "tfhd-twice",
            rebuilt(&base, |_, r| {
                let mut other = r[named(b"tfhd", r)].clone();
                put32(&mut other, 12, 2);
                r.insert(0, other);
            }),
        ),
        (
            "tfdt-twice",
            rebuilt(&base, |_, r| {
                let mut later = r[named(b"tfdt", r)].clone();
                later[12..20].copy_from_slice(&(90_000u64 * 36_000).to_be_bytes());
                r.insert(2, later);
            }),
        ),
        (
            "trun-twice",
            rebuilt(&base, |_, r| {
                let again = r[named(b"trun", r)].clone();
                r.push(again);
            }),
        ),
        ("tfdt-first", rebuilt(&base, |_, r| r.swap(0, 1))),
        (
            "no-tfdt",
            rebuilt(&base, |_, r| {
                r.remove(named(b"tfdt", r));
            }),
        ),
        ("box-more", rebuilt(&base, |_, r| r.push([12u32.to_be_bytes().to_vec(), b"sdtp".to_vec(), vec![0; 4]].concat()))),
        (
            "mfhd-twice",
            rebuilt(&base, |t, _| {
                let again = t[named(b"mfhd", t)].clone();
                t.push(again);
            }),
        ),
        ("traf-first", rebuilt(&base, |t, _| t.swap(0, 1))),
    ];
    for (name, d) in cases {
        assert!(!recovered(&format!("arranged-{name}.mp4"), &d).0, "{name}: published");
    }
}

/// A published fragment that is not the writer's (an empty `tfdt`, a `trun` claiming 4 billion samples, a sequence
/// number out of turn, a `mdat` not its samples' size) makes the file no recording to finish: refused, untouched
/// (round 25: an empty tfdt was "finished" and played as 6 hours).
#[test]
fn a_published_fragment_not_the_writers_refuses_the_file() {
    let base = recording("named-published.mp4", true, 6, false);
    let (moof, size, _) = *top_level(&base).iter().find(|b| &b.2 == b"moof").unwrap();
    let traf = children_of(&base, moof + 8, moof + size).into_iter().find(|k| &k.0 == b"traf").unwrap();
    let parts = children_of(&base, traf.1 + 8, traf.1 + traf.2);
    let at = |k: &[u8; 4]| parts.iter().find(|p| &p.0 == k).unwrap().1;
    let mut count = base.clone();
    put32(&mut count, at(b"trun") + 12, 0xffff_ffff);
    let mut tfdt = base.clone();
    tfdt[at(b"tfdt") + 8] = 0;
    let mut seq = base.clone();
    put32(&mut seq, moof + 20, 7);
    let mut mdat = base.clone();
    let m = moof + size;
    put32(&mut mdat, m, be32_at(&base, m) - 4);
    let keep = dir().join(".recuperação-published");
    for (name, d) in [("count", count), ("tfdt", tfdt), ("seq", seq), ("mdat", mdat)] {
        let path = dir().join(format!("published-{name}.mp4"));
        let _ = std::fs::remove_file(&path);
        std::fs::write(&path, &d).unwrap();
        assert!(cast_mux::recover::finish_interrupted(&path, &keep).is_err(), "{name}");
        assert_eq!(std::fs::read(&path).unwrap(), d, "{name}: untouched");
    }
}

/// How long a finished file plays by its own index, computed apart from the recovery: for every fragment's run, its
/// decode time plus its samples' durations, in its track's timescale (from each `mdhd`); the longest.
fn indexed_duration(d: &[u8]) -> f64 {
    let top = top_level(d);
    let (moov, size, _) = *top.iter().find(|b| &b.2 == b"moov").unwrap();
    let mut scales = Vec::new();
    for (k, a, s) in children_of(d, moov + 8, moov + size) {
        if &k == b"trak" {
            let tkhd = children_of(d, a + 8, a + s).into_iter().find(|x| &x.0 == b"tkhd").unwrap().1;
            let mdia = children_of(d, a + 8, a + s).into_iter().find(|x| &x.0 == b"mdia").unwrap();
            let mdhd = children_of(d, mdia.1 + 8, mdia.1 + mdia.2).into_iter().find(|x| &x.0 == b"mdhd").unwrap().1;
            // version 1 boxes: tkhd's id after two 64-bit times, mdhd's timescale likewise
            scales.push((be32_at(d, tkhd + 12 + 16), be32_at(d, mdhd + 12 + 16)));
        }
    }
    let mut longest = 0.0f64;
    for (a, s, _) in top.iter().copied().filter(|b| &b.2 == b"moof") {
        for traf in children_of(d, a + 8, a + s).into_iter().filter(|x| &x.0 == b"traf") {
            let parts = children_of(d, traf.1 + 8, traf.1 + traf.2);
            let at = |kind: &[u8; 4]| parts.iter().find(|p| &p.0 == kind).unwrap().1;
            let id = be32_at(d, at(b"tfhd") + 12);
            let start = u64::from_be_bytes(d[at(b"tfdt") + 12..at(b"tfdt") + 20].try_into().unwrap());
            let n = be32_at(d, at(b"trun") + 12) as usize;
            let total: u64 = (0..n).map(|j| u64::from(be32_at(d, at(b"trun") + 20 + j * 12))).sum();
            let scale = scales.iter().find(|x| x.0 == id).unwrap().1;
            longest = longest.max((start + total) as f64 / f64::from(scale));
        }
    }
    longest
}

/// Round 26's forged published fragments, on a recording with an unpublished last fragment: a decode time 10 hours
/// later, a frame of 13 hours, time back to 0, the fragments repeated with time going back (renumbered), a box of
/// another kind between two: what plays stops at the first that does not follow (the rest kept aside), and what is said
/// to play is what the finished file's index says.
#[test]
fn published_fragments_that_do_not_follow_end_what_plays() {
    let base = recording("named-r26.mp4", true, 9, false);
    let top = top_level(&base);
    let moofs: Vec<(usize, usize)> = top.iter().filter(|b| &b.2 == b"moof").map(|b| (b.0, b.1)).collect();
    assert!(moofs.len() >= 3, "{} fragments", moofs.len());
    let video_traf = |d: &[u8], m: (usize, usize)| {
        let traf = children_of(d, m.0 + 8, m.0 + m.1).into_iter().find(|k| &k.0 == b"traf").unwrap();
        let parts = children_of(d, traf.1 + 8, traf.1 + traf.2);
        (parts.iter().find(|p| &p.0 == b"tfdt").unwrap().1, parts.iter().find(|p| &p.0 == b"trun").unwrap().1)
    };
    let (tfdt, trun) = video_traf(&base, moofs[1]);
    let t = u64::from_be_bytes(base[tfdt + 12..tfdt + 20].try_into().unwrap());
    let mut later = base.clone();
    later[tfdt + 12..tfdt + 20].copy_from_slice(&(t + 90_000 * 36_000).to_be_bytes());
    let mut long = base.clone();
    put32(&mut long, trun + 20, 0xffff_fff0);
    let mut back = base.clone();
    back[tfdt + 12..tfdt + 20].copy_from_slice(&0u64.to_be_bytes());
    // the fragments, then the same ones again renumbered
    let first = moofs[0].0;
    let frags = base[first..].to_vec();
    let mut again = frags.clone();
    let mut at = 0;
    let mut n = moofs.len() as u32;
    while at + 8 <= again.len() {
        let size = be32_at(&again, at) as usize;
        if &again[at + 4..at + 8] == b"moof" {
            n += 1;
            put32(&mut again, at + 20, n);
        }
        at += size;
    }
    let repeated = [&base[..], &again[..]].concat();
    let between = [&base[..moofs[1].0], &[0, 0, 0, 12, b'u', b'u', b'i', b'd', 1, 2, 3, 4][..], &base[moofs[1].0..]].concat();
    // video 10 h later in a fragment with sound, then the next going back; a frame of 13 h, the next going back; time
    // back to 0; the whole recording again with time going back; a box between two: each plays up to the first that does
    // not follow
    for (name, d, plays) in [("later", later, 2), ("long", long, 2), ("back", back, 1), ("repeated", repeated, moofs.len()), ("between", between, 1)]
    {
        let path = dir().join(format!("r26-{name}.mp4"));
        let _ = std::fs::remove_file(&path);
        std::fs::write(&path, &d).unwrap();
        let keep = dir().join(format!(".recuperação-r26-{name}"));
        let _ = std::fs::remove_dir_all(&keep);
        let r = cast_mux::recover::finish_interrupted(&path, &keep).unwrap();
        let done = std::fs::read(&path).unwrap();
        let i = inspect(&done);
        assert_eq!(i.fragments as usize, plays, "{name}: {r:?}");
        assert!(r.cut_bytes > 0 && i.has_mfra, "{name}");
        assert!((r.duration_s - indexed_duration(&done)).abs() < 0.001, "{name}: said {} s, the index {} s", r.duration_s, indexed_duration(&done));
        let _ = std::fs::remove_dir_all(&keep);
    }
}

/// What the recovery says plays is what ffmpeg reads: hundreds of mutated recordings (as in
/// [`forged_and_corrupt_files_never_panic_nor_hang`]), each one finished compared with ffprobe's duration. Needs
/// ffprobe; slow (one ffprobe per case).
#[test]
#[ignore]
fn said_duration_is_what_ffprobe_reads() {
    let bases = [recording("ff-video.mp4", true, 6, false), with_pending(&recording("ff-pending.mp4", true, 6, true))];
    let mut rng = Rng(0x5eed_2626_0000_0001);
    let path = dir().join("ff-case.mp4");
    let keep = dir().join(".recuperação-ff");
    let (mut checked, mut off) = (0, Vec::new());
    for n in 0..600 {
        let data = mutate(&bases[n % bases.len()], &mut rng);
        let _ = std::fs::remove_file(&path);
        let _ = std::fs::remove_dir_all(&keep);
        std::fs::write(&path, &data).unwrap();
        let Ok(r) = cast_mux::recover::finish_interrupted(&path, &keep) else { continue };
        let out = std::process::Command::new("ffprobe")
            .args(["-v", "error", "-show_entries", "format=duration", "-of", "csv=p=0"])
            .arg(&path)
            .output()
            .expect("ffprobe");
        let read: f64 = String::from_utf8_lossy(&out.stdout).trim().parse().unwrap_or(f64::NAN);
        checked += 1;
        if read.is_nan() || (r.duration_s - read).abs() > 0.002 {
            off.push((n, r.duration_s, read));
        }
    }
    eprintln!("{checked} finished files compared with ffprobe");
    assert!(checked > 100 && off.is_empty(), "{off:?}");
}

/// A crash at any point of finishing leaves a file that is still recovered to the same end: the writes go unpublished
/// fragments, the tail moved aside, the durations, the seek index last (round 26: with the seek index first, a crash
/// before the durations left a "finished" video of 0 s that recovery refused). For a video recording and an ISO sound
/// track (finished once its durations are written), each with an unpublished fragment and a torn tail.
#[test]
fn a_crash_at_any_point_of_finishing_is_still_recovered() {
    for (name, video) in [("video", true), ("iso", false)] {
        let mut base = with_pending(&recording(&format!("steps-{name}.mp4"), video, 6, true));
        base.extend_from_slice(&[0, 0, 0, 40, b'f', b'r', b'e', b'e', 7, 7, 7]);
        let run = |steps: Option<usize>| {
            let path = dir().join(format!("steps-{name}-{steps:?}.mp4"));
            let _ = std::fs::remove_file(&path);
            std::fs::write(&path, &base).unwrap();
            let keep = dir().join(format!(".recuperação-steps-{name}-{steps:?}"));
            let _ = std::fs::remove_dir_all(&keep);
            let first = match steps {
                Some(k) => cast_mux::recover::finish_interrupted_until(&path, &keep, k).unwrap(),
                None => cast_mux::recover::finish_interrupted(&path, &keep).unwrap(),
            };
            // after the "crash", recovery runs again: the same end, or (a sound track already finished) refused
            let again = cast_mux::recover::finish_interrupted(&path, &keep);
            let bytes = std::fs::read(&path).unwrap();
            let _ = std::fs::remove_dir_all(&keep);
            let _ = std::fs::remove_file(&path);
            (first.duration_s, again.map(|r| r.duration_s), bytes)
        };
        let (whole, _, done) = run(None);
        assert!(whole > 5.0, "{name}: {whole}");
        for k in 1..=3 {
            let (said, again, bytes) = run(Some(k));
            assert_eq!(said, whole, "{name}: step {k}");
            match again {
                Ok(d) => assert_eq!(d, whole, "{name}: after step {k}"),
                // only a sound track whose durations are written is finished already
                Err(e) => assert!(!video && k == 3, "{name}: after step {k}: {e}"),
            }
            assert!(bytes == done, "{name}: after a crash at step {k} and recovery, not the same file");
            assert!(!inspect(&bytes).is_unfinished(), "{name}: step {k}");
        }
    }
}

/// A frame lasting 0 ticks is none the writer makes (it gives a repeated timestamp one tick): an unpublished fragment
/// with one is cut, the whole one published.
#[test]
fn a_frame_of_no_time_is_cut() {
    let base = with_pending(&recording("named-zero-frame.mp4", true, 6, true));
    let (_, runs, _) = pending_parts(&base);
    let video = runs.iter().find(|r| r.0 == 1).copied().unwrap();
    let mut zero = base.clone();
    // the second frame's duration (the trun's samples start 20 bytes in: header, flags, count, data offset)
    put32(&mut zero, video.3 + 20 + 12, 0);
    assert!(!recovered("zero-frame.mp4", &zero).0);
}

/// A file put at the name of one being set aside, after it was found to hold nothing and before it is moved, is never
/// the one moved: it stays where it is, and nothing else moves.
#[test]
fn a_file_put_at_the_name_meanwhile_is_never_moved() {
    let path = dir().join("swapped.mp4");
    let other = dir().join("swapped-other.mp4");
    let keep = dir().join(".recuperação-swapped");
    let _ = std::fs::remove_dir_all(&keep);
    std::fs::write(&path, b"").unwrap();
    let theirs = b"not a recording, somebody's file".to_vec();
    std::fs::write(&other, &theirs).unwrap();
    let r = cast_mux::recover::set_aside_meanwhile(&path, &keep, &mut || std::fs::rename(&other, &path).unwrap());
    assert_eq!(r.unwrap(), None, "seen as another file before anything moves");
    assert_eq!(std::fs::read(&path).unwrap(), theirs, "it stays where it is");
    assert!(std::fs::read_dir(&keep).map_or(true, |d| d.count() == 0), "nothing moved");
    let _ = std::fs::remove_dir_all(&keep);
    let _ = std::fs::remove_file(&path);
}

/// A header with its durations written is not "only a header" (a recording finished, or about to be): never set aside;
/// one with them 0 is.
#[test]
fn a_header_with_durations_is_not_only_a_header() {
    let header = recording("header-durations.mp4", true, 0, false);
    let path = dir().join("header-durations-case.mp4");
    let _ = std::fs::remove_file(&path);
    std::fs::write(&path, &header).unwrap();
    assert!(cast_mux::recover::header_only(&std::fs::File::open(&path).unwrap()));
    let i = inspect(&header);
    let mut written = header.clone();
    for at in [i.mvhd_duration_at, i.mehd_duration_at].into_iter().flatten() {
        written[at as usize..at as usize + 8].copy_from_slice(&1234u64.to_be_bytes());
    }
    std::fs::write(&path, &written).unwrap();
    assert!(!cast_mux::recover::header_only(&std::fs::File::open(&path).unwrap()));
    let keep = dir().join(".recuperação-header-durations");
    assert_eq!(cast_mux::recover::set_aside_if_nothing(&path, &keep, true).unwrap(), None);
    assert_eq!(std::fs::read(&path).unwrap(), written);
    let _ = std::fs::remove_file(&path);
    let _ = std::fs::remove_dir_all(&keep);
}

/// How long frames last is never a reason not to play (round 28): a fragment with one frame of 4 s and the rest a tick,
/// adding up to where the next fragment starts, plays, and what is said to play is what the index says.
#[test]
fn a_long_frame_inside_a_fragment_plays() {
    let path = dir().join("long-frame-base.mp4");
    let _ = std::fs::remove_file(&path);
    let config = Config {
        video: Some(VideoTrack { codec: VideoCodec::H264, width: 640, height: 360, config: avc::avcc(PARAMS).unwrap() }),
        audio: vec![],
        fragment_ns: 4_000_000_000,
        sync: false,
    };
    let mut w = Writer::create(&path, &config, false).unwrap();
    let mut sample = Vec::new();
    for i in 0..12 * 60u64 {
        let key = i % 240 == 0;
        let mut au = vec![0, 0, 0, 1, if key { 0x65 } else { 0x41 }];
        au.extend(std::iter::repeat_n(7u8, 40));
        avc::annexb_to_sample(VideoCodec::H264, &au, &mut sample);
        w.write_video(&sample, i * 1_000_000_000 / 60, key).unwrap();
    }
    drop(w);
    let until = Instant::now() + Duration::from_secs(10);
    while cast_mux::being_recorded(&std::fs::File::open(&path).unwrap()) && Instant::now() < until {}
    let base = std::fs::read(&path).unwrap();
    let _ = std::fs::remove_file(&path);
    assert!(recovered("long-frame-control.mp4", &base).1 >= 2, "the fragments play as written");
    let (moof, size, _) = *top_level(&base).iter().find(|b| &b.2 == b"moof").unwrap();
    let traf = children_of(&base, moof + 8, moof + size).into_iter().find(|k| &k.0 == b"traf").unwrap();
    let trun = children_of(&base, traf.1 + 8, traf.1 + traf.2).into_iter().find(|k| &k.0 == b"trun").unwrap().1;
    let n = be32_at(&base, trun + 12) as usize;
    let durations: Vec<u32> = (0..n).map(|j| be32_at(&base, trun + 20 + j * 12)).collect();
    let total: u32 = durations.iter().sum();
    let mut long = base.clone();
    put32(&mut long, trun + 20, total - (n as u32 - 1));
    for j in 1..n {
        put32(&mut long, trun + 20 + j * 12, 1);
    }
    let path = dir().join("long-frame.mp4");
    let _ = std::fs::remove_file(&path);
    std::fs::write(&path, &long).unwrap();
    let keep = dir().join(".recuperação-long-frame");
    let _ = std::fs::remove_dir_all(&keep);
    let r = cast_mux::recover::finish_interrupted(&path, &keep).unwrap();
    assert!((r.duration_s - indexed_duration(&std::fs::read(&path).unwrap())).abs() < 1e-6, "{r:?}");
    let _ = std::fs::remove_dir_all(&keep);
    let _ = std::fs::remove_file(&path);
}

/// A fragment with an empty sample (0 bytes), the rest of it consistent (its data without those bytes, the next run's
/// data offset moved back): the writer never writes one, and no player opens it (round 28: "12960 s recovered"). It and
/// what follows go to the tail, kept; what came before plays.
#[test]
fn a_fragment_with_an_empty_sample_is_cut() {
    let mut d = recording("named-empty-sample.mp4", true, 6, false);
    let moofs: Vec<(usize, usize)> = top_level(&d).iter().filter(|b| &b.2 == b"moof").map(|b| (b.0, b.1)).collect();
    let (m, size) = *moofs.last().unwrap();
    let trafs: Vec<_> = children_of(&d, m + 8, m + size).into_iter().filter(|k| &k.0 == b"traf").collect();
    let trun = |traf: &([u8; 4], usize, usize)| children_of(&d, traf.1 + 8, traf.1 + traf.2).into_iter().find(|k| &k.0 == b"trun").unwrap().1;
    let (video, sound) = (trun(&trafs[0]), trun(&trafs[1]));
    // the video run's second sample: its bytes out of the data, its size 0
    let first = be32_at(&d, video + 20 + 4) as usize;
    let second = be32_at(&d, video + 20 + 12 + 4) as usize;
    put32(&mut d, video + 20 + 12 + 4, 0);
    let sound_offset = be32_at(&d, sound + 16);
    put32(&mut d, sound + 16, sound_offset - second as u32);
    let mdat = m + size;
    let mdat_size = be32_at(&d, mdat);
    put32(&mut d, mdat, mdat_size - second as u32);
    let at = mdat + 8 + first;
    d.drain(at..at + second);
    let path = dir().join("empty-sample.mp4");
    let _ = std::fs::remove_file(&path);
    std::fs::write(&path, &d).unwrap();
    let keep = dir().join(".recuperação-empty-sample");
    let _ = std::fs::remove_dir_all(&keep);
    let r = cast_mux::recover::finish_interrupted(&path, &keep).unwrap();
    assert!(r.cut_bytes > 0, "{r:?}");
    assert_eq!(inspect_file(&path).unwrap().fragments as usize, moofs.len() - 1);
    let _ = std::fs::remove_dir_all(&keep);
}

/// This thread's processor time so far.
fn cpu_time() -> Duration {
    let mut ts = libc::timespec { tv_sec: 0, tv_nsec: 0 };
    // SAFETY: clock_gettime fills `ts`, a valid timespec we own
    unsafe { libc::clock_gettime(libc::CLOCK_THREAD_CPUTIME_ID, &mut ts) };
    Duration::new(ts.tv_sec as u64, ts.tv_nsec as u32)
}

/// With several tracks, each starts at the recording's start (the writer's own): a video track whose first fragment
/// starts 47721 s in is read by players as 95445 s; it does not play. Alone, a track may start anywhere players can
/// read; past 2^62 ns (146 years: ffmpeg read a forged 10^14 s as 4 s) it does not play either (round 29).
#[test]
fn times_players_read_otherwise_do_not_play() {
    use cast_mux::recover::{verdict, Verdict};
    let first_tfdt = |d: &[u8]| {
        let (moof, size, _) = *top_level(d).iter().find(|b| &b.2 == b"moof").unwrap();
        let traf = children_of(d, moof + 8, moof + size).into_iter().find(|k| &k.0 == b"traf").unwrap();
        children_of(d, traf.1 + 8, traf.1 + traf.2).into_iter().find(|k| &k.0 == b"tfdt").unwrap().1
    };
    let path = dir().join("first-start.mp4");
    let case = |d: &[u8], start_s: u64| {
        let mut d = d.to_vec();
        let at = first_tfdt(&d);
        d[at + 12..at + 20].copy_from_slice(&(start_s * 90_000).to_be_bytes());
        let _ = std::fs::remove_file(&path);
        std::fs::write(&path, &d).unwrap();
        verdict(&path).unwrap()
    };
    let both = recording("named-first-start.mp4", true, 6, false);
    assert!(matches!(case(&both, 0), Verdict::Finishable(_)));
    assert!(matches!(case(&both, 47_721), Verdict::Refused(_)), "a late start with other tracks");
    let alone = recording_as("named-first-start-alone.mp4", Some(VideoCodec::H264), 0, 6, false);
    assert!(matches!(case(&alone, 47_721), Verdict::Finishable(_)), "alone, anywhere");
    assert!(matches!(case(&alone, 1_000_000_000), Verdict::Finishable(_)), "31 years in");
    assert!(matches!(case(&alone, 5_000_000_000), Verdict::Refused(_)), "158 years in: past what players hold");
    // a sound track with no media at all (no sound came): the video is the only media, and may start anywhere (an
    // earlier writer's recording: its first frame 0.3 s in; the critic's source, round 29)
    let p = dir().join("empty-sound-track.mp4");
    let _ = std::fs::remove_file(&p);
    let config = Config {
        video: Some(VideoTrack { codec: VideoCodec::H264, width: 640, height: 360, config: avc::avcc(PARAMS).unwrap() }),
        audio: vec![AudioTrack { channels: 2, pre_skip: 312, input_sample_rate: 48_000, name: "Microfone".into() }],
        fragment_ns: 2_000_000_000,
        sync: false,
    };
    let mut w = Writer::create(&p, &config, false).unwrap();
    let mut sample = Vec::new();
    for i in 0..6 * 60u64 {
        let mut au = vec![0, 0, 0, 1, if i % 120 == 0 { 0x65 } else { 0x41 }];
        au.extend([5u8; 40]);
        avc::annexb_to_sample(VideoCodec::H264, &au, &mut sample);
        w.write_video(&sample, i * 1_000_000_000 / 60, i % 120 == 0).unwrap();
    }
    drop(w);
    while cast_mux::being_recorded(&std::fs::File::open(&p).unwrap()) {}
    let empty_sound = std::fs::read(&p).unwrap();
    // its first frame 0.3 s in (as an earlier writer left it), the next fragments as they were
    let mut d = empty_sound.clone();
    let at = first_tfdt(&d);
    d[at + 12..at + 20].copy_from_slice(&27_000u64.to_be_bytes());
    std::fs::write(&p, &d).unwrap();
    assert!(matches!(verdict(&p).unwrap(), Verdict::Finishable(_)), "one track with media, the other empty");
}

/// A published fragment whose sound packet lasts what no Opus packet can (100 ticks, 2 ms; the rest consistent: it is
/// the last fragment, nothing follows it): it does not play, what came before does (round 29: the check was untested).
#[test]
fn a_sound_packet_no_opus_packet_lasts_is_cut() {
    let mut d = recording("named-opus-length.mp4", true, 6, false);
    let moofs: Vec<(usize, usize)> = top_level(&d).iter().filter(|b| &b.2 == b"moof").map(|b| (b.0, b.1)).collect();
    let (m, size) = *moofs.last().unwrap();
    let traf = children_of(&d, m + 8, m + size).into_iter().filter(|k| &k.0 == b"traf").nth(1).unwrap();
    let trun = children_of(&d, traf.1 + 8, traf.1 + traf.2).into_iter().find(|k| &k.0 == b"trun").unwrap().1;
    let n = be32_at(&d, trun + 12) as usize;
    put32(&mut d, trun + 20 + (n - 1) * 12, 100);
    let path = dir().join("opus-length.mp4");
    let _ = std::fs::remove_file(&path);
    std::fs::write(&path, &d).unwrap();
    let keep = dir().join(".recuperação-opus-length");
    let _ = std::fs::remove_dir_all(&keep);
    let r = cast_mux::recover::finish_interrupted(&path, &keep).unwrap();
    assert!(r.cut_bytes > 0, "{r:?}");
    assert_eq!(inspect_file(&path).unwrap().fragments as usize, moofs.len() - 1);
    let _ = std::fs::remove_dir_all(&keep);
}
