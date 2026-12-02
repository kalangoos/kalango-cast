//! A recording cut short (a crash, a full disk) is still a playable file up to its last complete fragment.

use std::path::{Path, PathBuf};
use std::process::Command;

use cast_core::VideoCodec;
use cast_mux::inspect::{inspect, inspect_file};
use cast_mux::{avc, AudioTrack, Config, VideoTrack, Writer};

/// A real H.264 High SPS/PPS (1920×1080) so that readers accept the sample description.
const PARAMS: &[u8] =
    &[0, 0, 0, 1, 0x67, 0x64, 0x00, 0x28, 0xac, 0xd9, 0x40, 0x78, 0x02, 0x27, 0xe5, 0x84, 0, 0, 0, 1, 0x68, 0xeb, 0xe3, 0xcb, 0x22, 0xc0];

fn scratch(name: &str) -> PathBuf {
    let dir = Path::new(env!("CARGO_TARGET_TMPDIR")).join("cast-mux");
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join(name);
    // a fresh file each run (the writer refuses to replace anything it was not asked to)
    let _ = std::fs::remove_file(&path);
    path
}

fn config() -> Config {
    Config {
        video: Some(VideoTrack { codec: VideoCodec::H264, width: 1920, height: 1080, config: avc::avcc(PARAMS).unwrap() }),
        audio: vec![
            AudioTrack { channels: 2, pre_skip: 312, input_sample_rate: 48_000, name: "Desktop".into() },
            AudioTrack { channels: 2, pre_skip: 312, input_sample_rate: 48_000, name: "Microphone".into() },
        ],
        fragment_ns: 2_000_000_000,
        sync: true,
    }
}

/// Waits until no one holds the recording lock of `path` any more. Its writer is gone, but a process another test
/// starts at that moment (an ffprobe) holds a copy of every descriptor, and with it the lock, until it runs its program.
fn released(path: &Path) {
    let until = std::time::Instant::now() + std::time::Duration::from_secs(10);
    while cast_mux::being_recorded(&std::fs::File::open(path).unwrap()) && std::time::Instant::now() < until {
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
}

/// Writes `seconds` of 60 fps video (a keyframe every 2 s) and two 20 ms Opus tracks; returns the writer unfinished.
fn record(path: &Path, seconds: u64) -> Writer {
    let mut w = Writer::create(path, &config(), true).unwrap();
    let mut sample = Vec::new();
    let frames = seconds * 60;
    let mut audio_at = 0u64;
    for i in 0..frames {
        let pts = i * 1_000_000_000 / 60;
        let key = i % 120 == 0;
        let nal_type = if key { 0x65 } else { 0x41 };
        let mut au = vec![0, 0, 0, 1, nal_type];
        au.extend(std::iter::repeat_n((i % 251) as u8, if key { 20_000 } else { 3_000 }));
        let is_key = avc::annexb_to_sample(VideoCodec::H264, &au, &mut sample);
        assert_eq!(is_key, key);
        w.write_video(&sample, pts, key).unwrap();
        // the audio packets due by this frame
        while audio_at <= pts {
            for track in 0..2 {
                w.write_audio(track, &[0xfc, 0xff, 0xfe, track as u8], audio_at, 960).unwrap();
            }
            audio_at += 20_000_000;
        }
    }
    w
}

fn ffprobe_packets(path: &Path, stream: &str) -> Option<(bool, u64, f64)> {
    // a missing ffprobe is a failure, not a skip: the tests would pass without checking the file
    assert!(Command::new("ffprobe").arg("-version").output().is_ok_and(|o| o.status.success()), "ffprobe is required (package ffmpeg)");
    let out = Command::new("ffprobe")
        .args([
            "-v",
            "error",
            "-count_packets",
            "-select_streams",
            stream,
            "-show_entries",
            "stream=nb_read_packets:format=duration",
            "-of",
            "csv=p=0",
        ])
        .arg(path)
        .output()
        .ok()?;
    let text = String::from_utf8_lossy(&out.stdout);
    let mut lines = text.lines().filter(|l| !l.trim().is_empty());
    let packets = lines.next()?.trim().trim_end_matches(',').parse().ok()?;
    let duration = lines.next().and_then(|l| l.trim().parse().ok()).unwrap_or(0.0);
    Some((out.status.success(), packets, duration))
}

#[test]
fn a_finished_recording_has_every_sample_and_its_duration() {
    let path = scratch("finished.mp4");
    let summary = record(&path, 10).finish().unwrap();
    assert_eq!(summary.video_frames, 600);
    assert!((summary.duration_ns as f64 / 1e9 - 10.0).abs() < 0.03, "{summary:?}");
    let i = inspect_file(&path).unwrap();
    assert_eq!(i.brand, "isom");
    assert!(i.has_mfra);
    assert_eq!(i.tail_bytes, 0);
    assert_eq!(i.fragments, 5, "one fragment per 2 s GOP");
    let v = i.video().unwrap();
    assert_eq!((v.codec.as_str(), v.samples, v.sync_samples), ("avc1", 600, 5));
    assert!((v.duration_s() - 10.0).abs() < 0.02, "{}", v.duration_s());
    let audio: Vec<_> = i.audio().collect();
    assert_eq!(audio.len(), 2);
    assert_eq!(audio[0].name, "Desktop");
    assert_eq!(audio[1].codec, "Opus");
    assert!(audio.iter().all(|a| a.samples == 500), "10 s of 20 ms packets");
    assert!((i.movie_duration_ms as f64 - 10_000.0).abs() < 30.0, "{}", i.movie_duration_ms);
    if let Some((ok, packets, duration)) = ffprobe_packets(&path, "v:0") {
        assert!(ok);
        assert_eq!(packets, 600);
        assert!((duration - 10.0).abs() < 0.05, "ffprobe duration {duration}");
        let (_, audio_packets, _) = ffprobe_packets(&path, "a:0").unwrap();
        assert_eq!(audio_packets, 500);
    }
}

/// The crash: the file ends in the middle of a fragment's media data, and that fragment's index was still the
/// unpublished `free` box (what the writer leaves until the data is synced).
#[test]
fn a_file_cut_mid_fragment_keeps_every_complete_fragment() {
    let path = scratch("whole.mp4");
    record(&path, 9).finish().unwrap();
    let data = std::fs::read(&path).unwrap();
    // the 4th moof, and a cut halfway into its mdat
    let mut moofs = Vec::new();
    let mut i = 0;
    while i + 8 <= data.len() {
        let size = u32::from_be_bytes(data[i..i + 4].try_into().unwrap()) as usize;
        if &data[i + 4..i + 8] == b"moof" {
            moofs.push((i, size));
        }
        i += size;
    }
    assert!(moofs.len() >= 4, "{} fragments", moofs.len());
    let (at, size) = moofs[3];
    let mdat_size = u32::from_be_bytes(data[at + size..at + size + 4].try_into().unwrap()) as usize;
    let cut = at + size + mdat_size / 2;

    for (name, publish) in [("torn-free.mp4", false), ("torn-moof.mp4", true)] {
        let mut torn = data[..cut].to_vec();
        if !publish {
            torn[at + 4..at + 8].copy_from_slice(b"free");
        }
        let torn_path = scratch(name);
        std::fs::write(&torn_path, &torn).unwrap();
        let i = inspect(&torn);
        assert_eq!(i.fragments, 3, "{name}: three complete fragments survive");
        assert!(i.tail_bytes > 0, "{name}: the torn fragment is the tail");
        let v = i.video().unwrap();
        assert_eq!(v.samples, 360, "{name}: 3 × 2 s at 60 fps");
        assert!((v.duration_s() - 6.0).abs() < 0.02);
        assert!(i.audio().all(|a| a.samples >= 290), "{name}: the audio of those fragments");
        if let Some((_, packets, _)) = ffprobe_packets(&torn_path, "v:0") {
            // ffprobe reads all complete samples (and, from a published torn fragment, the whole samples in it)
            assert!(packets >= 360, "{name}: ffprobe read {packets} packets");
        }
    }
}

/// The process died without `finish`: no `mfra`, no final duration, but every flushed fragment is there.
#[test]
fn an_unfinished_recording_is_readable() {
    let path = scratch("unfinished.mp4");
    let w = record(&path, 7);
    drop(w);
    let i = inspect_file(&path).unwrap();
    assert!(!i.has_mfra);
    assert_eq!(i.movie_duration_ms, 0);
    assert_eq!(i.fragments, 3);
    // the 4th keyframe (at 6 s) flushed the 3rd GOP; the 4th was still in memory
    assert_eq!(i.video().unwrap().samples, 360);
    assert_eq!(i.tail_bytes, 0);
    if let Some((ok, packets, _)) = ffprobe_packets(&path, "v:0") {
        assert!(ok);
        assert_eq!(packets, 360);
    }
}

/// The offset of the n-th `moof` and a cut halfway into its mdat; with `free`, its index is the unpublished one.
fn torn_copy(data: &[u8], nth: usize, free: bool) -> Vec<u8> {
    let mut moofs = Vec::new();
    let mut i = 0;
    while i + 8 <= data.len() {
        let size = u32::from_be_bytes(data[i..i + 4].try_into().unwrap()) as usize;
        if &data[i + 4..i + 8] == b"moof" {
            moofs.push((i, size));
        }
        i += size;
    }
    let (at, size) = moofs[nth];
    let mdat_size = u32::from_be_bytes(data[at + size..at + size + 4].try_into().unwrap()) as usize;
    let mut torn = data[..at + size + mdat_size / 2].to_vec();
    if free {
        torn[at + 4..at + 8].copy_from_slice(b"free");
    }
    torn
}

/// Reading a file by position (skipping the media data) finds what reading it whole finds.
#[test]
fn reading_by_position_matches_reading_the_whole_file() {
    let path = scratch("by-position.mp4");
    record(&path, 9).finish().unwrap();
    let data = std::fs::read(&path).unwrap();
    for (name, bytes) in [("whole", data.clone()), ("torn", torn_copy(&data, 3, true)), ("torn-moof", torn_copy(&data, 3, false))] {
        let p = scratch(&format!("by-position-{name}.mp4"));
        std::fs::write(&p, &bytes).unwrap();
        let (a, b) = (inspect(&bytes), inspect_file(&p).unwrap());
        assert_eq!(
            (a.fragments, a.tail_bytes, a.has_mfra, a.movie_duration_ms),
            (b.fragments, b.tail_bytes, b.has_mfra, b.movie_duration_ms),
            "{name}"
        );
        assert_eq!(a.keyframes, b.keyframes, "{name}");
        assert_eq!(a.video().unwrap().samples, b.video().unwrap().samples, "{name}");
        assert!(b.is_ours(), "{name}: the writer marks its video track");
    }
}

/// A crash mid fragment: the torn tail is moved aside (the original is the file's media followed by it) and the
/// file gets the seek index and durations that `finish` would have written.
#[test]
fn an_interrupted_recording_is_finished_and_its_torn_tail_kept() {
    let path = scratch("whole-for-recovery.mp4");
    record(&path, 9).finish().unwrap();
    let torn = torn_copy(&std::fs::read(&path).unwrap(), 3, true);
    let p = scratch("interrupted.mp4");
    std::fs::write(&p, &torn).unwrap();
    let keep = Path::new(env!("CARGO_TARGET_TMPDIR")).join("cast-mux").join(".recuperação");
    let _ = std::fs::remove_dir_all(&keep);
    let before = cast_mux::recover::check(&p).unwrap().expect("an unfinished recording of ours");
    let good = torn.len() as u64 - before.tail_bytes;

    let r = cast_mux::recover::finish_interrupted(&p, &keep).unwrap();
    assert_eq!(r.cut_bytes, before.tail_bytes);
    assert!((r.duration_s - 6.0).abs() < 0.05, "{r:?}");
    let kept = std::fs::read(r.kept.as_ref().unwrap()).unwrap();
    let fixed = std::fs::read(&p).unwrap();
    // nothing is lost: the media part of the file plus the kept bytes is the original, byte for byte
    let mut back = fixed[..good as usize].to_vec();
    back.extend_from_slice(&kept);
    // (except the two durations, which are now the recovered length)
    for at in [before.mvhd_duration_at, before.mehd_duration_at].into_iter().flatten() {
        let at = at as usize;
        back[at..at + 8].copy_from_slice(&torn[at..at + 8]);
    }
    assert!(back == torn, "the finished file plus the kept tail is not the original");
    let i = inspect(&fixed);
    assert!(i.has_mfra && !i.is_unfinished());
    assert_eq!((i.fragments, i.tail_bytes), (3, 0));
    assert!((i.movie_duration_ms as f64 - 6000.0).abs() < 50.0, "{}", i.movie_duration_ms);
    assert!(cast_mux::recover::check(&p).unwrap().is_none(), "finished now");
    if let Some((ok, packets, duration)) = ffprobe_packets(&p, "v:0") {
        assert!(ok);
        assert_eq!(packets, 360);
        assert!((duration - 6.0).abs() < 0.1, "ffprobe duration {duration}");
    }
    // a second time is refused (already finished), and the kept tail goes after its age
    assert!(cast_mux::recover::finish_interrupted(&p, &keep).is_err());
    assert_eq!(cast_mux::recover::clean_kept(&keep, std::time::Duration::from_secs(3600)), 0);
    assert_eq!(cast_mux::recover::clean_kept(&keep, std::time::Duration::ZERO), 1);
}

/// The file up to the end of the n-th fragment, its index left unpublished (`free`): the process stopped after the
/// fragment's data and before its index was published.
fn whole_unpublished(data: &[u8], nth: usize) -> Vec<u8> {
    let mut moofs = Vec::new();
    let mut i = 0;
    while i + 8 <= data.len() {
        let size = u32::from_be_bytes(data[i..i + 4].try_into().unwrap()) as usize;
        if &data[i + 4..i + 8] == b"moof" {
            moofs.push((i, size));
        }
        i += size;
    }
    let (at, size) = moofs[nth];
    let mdat_size = u32::from_be_bytes(data[at + size..at + size + 4].try_into().unwrap()) as usize;
    let mut out = data[..at + size + mdat_size].to_vec();
    out[at + 4..at + 8].copy_from_slice(b"free");
    out
}

/// A fragment whole in the file but not yet published (round 23: a frozen service killed between the data and its
/// index lost 4 s, "recovered" to 0 s): recovery publishes it and keeps its seconds; a whole one whose data is not
/// really there (zeros) is not, and stays the tail.
#[test]
fn a_whole_unpublished_fragment_is_recovered() {
    let path = scratch("whole-for-unpublished.mp4");
    record(&path, 9).finish().unwrap();
    let data = std::fs::read(&path).unwrap();
    let keep = Path::new(env!("CARGO_TARGET_TMPDIR")).join("cast-mux").join(".recuperação-unpublished");
    for nth in [0, 2] {
        let p = scratch(&format!("unpublished-{nth}.mp4"));
        std::fs::write(&p, whole_unpublished(&data, nth)).unwrap();
        let r = cast_mux::recover::finish_interrupted(&p, &keep).unwrap();
        assert_eq!(r.cut_bytes, 0, "nothing torn: {r:?}");
        assert!((r.duration_s - 2.0 * (nth + 1) as f64).abs() < 0.05, "{nth}: {r:?}");
        let i = inspect(&std::fs::read(&p).unwrap());
        assert!(i.has_mfra && !i.is_unfinished() && i.fragments as usize == nth + 1, "{nth}: {} fragments", i.fragments);
        if let Some((ok, packets, _)) = ffprobe_packets(&p, "v:0") {
            assert!(ok);
            assert_eq!(packets, 120 * (nth as u64 + 1));
        }
    }
    // the data is not there (zeros where the samples are): not published, a torn tail as before
    let mut zeros = whole_unpublished(&data, 1);
    let mdat_at = zeros.windows(4).rposition(|w| w == b"mdat").unwrap() + 4;
    for b in &mut zeros[mdat_at..] {
        *b = 0;
    }
    let p = scratch("unpublished-zeros.mp4");
    std::fs::write(&p, &zeros).unwrap();
    let r = cast_mux::recover::finish_interrupted(&p, &keep).unwrap();
    assert!(r.cut_bytes > 0 && (r.duration_s - 2.0).abs() < 0.05, "{r:?}");
}

/// The process died on a fragment boundary: nothing to cut, only the index and durations are written.
#[test]
fn an_unfinished_recording_without_a_torn_tail_is_only_indexed() {
    let p = scratch("unfinished-for-recovery.mp4");
    drop(record(&p, 7));
    released(&p);
    let keep = Path::new(env!("CARGO_TARGET_TMPDIR")).join("cast-mux").join("keep-none");
    let r = cast_mux::recover::finish_interrupted(&p, &keep).unwrap();
    assert_eq!((r.cut_bytes, r.kept.clone()), (0, None));
    assert!(!keep.exists(), "no folder when there is nothing to keep");
    let i = inspect_file(&p).unwrap();
    assert!(i.has_mfra);
    assert_eq!(i.video().unwrap().samples, 360);
}

/// Only an unfinished recording of ours is touched: not a finished one, not another program's file, not a link.
#[test]
fn recovery_refuses_what_is_not_an_interrupted_recording_of_ours() {
    let keep = Path::new(env!("CARGO_TARGET_TMPDIR")).join("cast-mux").join("keep-refused");
    let finished = scratch("finished-refused.mp4");
    record(&finished, 3).finish().unwrap();
    let before = std::fs::read(&finished).unwrap();
    assert!(cast_mux::recover::check(&finished).unwrap().is_none());
    assert!(cast_mux::recover::finish_interrupted(&finished, &keep).is_err());
    assert!(std::fs::read(&finished).unwrap() == before, "a finished recording was changed");

    // another program's fragmented file: the same bytes with every mark of the writer renamed (the video handler, the
    // compressor name, the udta tool)
    let other = scratch("other-program.mp4");
    let mut bytes = torn_copy(&before, 0, true);
    while let Some(at) = bytes.windows(12).position(|w| w == b"Kalango Cast") {
        bytes[at..at + 12].copy_from_slice(b"Other Studio");
    }
    std::fs::write(&other, &bytes).unwrap();
    assert!(cast_mux::recover::check(&other).unwrap().is_none());
    assert!(cast_mux::recover::finish_interrupted(&other, &keep).is_err());
    assert!(std::fs::read(&other).unwrap() == bytes, "another program's file was changed");

    let target = scratch("link-target.mp4");
    drop(record(&target, 3));
    released(&target);
    let link = scratch("link.mp4");
    std::os::unix::fs::symlink(&target, &link).unwrap();
    assert!(cast_mux::recover::finish_interrupted(&link, &keep).is_err(), "a link is never followed");
    assert!(!inspect_file(&target).unwrap().has_mfra, "the link's target is untouched");
}

/// The kept tails' folder as a link: nothing is deleted where it points.
#[test]
fn cleaning_never_goes_through_a_link() {
    let base = Path::new(env!("CARGO_TARGET_TMPDIR")).join("cast-mux").join("keep-link");
    let _ = std::fs::remove_dir_all(&base);
    let target = base.join("elsewhere");
    std::fs::create_dir_all(&target).unwrap();
    std::fs::write(target.join("someone.cauda"), b"x").unwrap();
    let link = base.join(".recuperação");
    std::os::unix::fs::symlink(&target, &link).unwrap();
    assert_eq!(cast_mux::recover::clean_kept(&link, std::time::Duration::ZERO), 0);
    assert!(target.join("someone.cauda").exists());
    let _ = std::fs::remove_dir_all(&base);
}

/// A recording being written (its writer holds the recording lock, in this process or any other) is never touched by a
/// recovery, nor taken over or replaced by another recorder; once its writer is gone (a crash), it is finished.
#[test]
fn a_recording_being_written_is_left_alone() {
    let p = scratch("being-written.mp4");
    let keep = Path::new(env!("CARGO_TARGET_TMPDIR")).join("cast-mux").join("keep-live");
    let w = record(&p, 5);
    let before = std::fs::read(&p).unwrap();
    assert!(cast_mux::recover::check(&p).unwrap().is_none(), "being recorded: not an interrupted recording");
    let e = cast_mux::recover::finish_interrupted(&p, &keep).unwrap_err();
    assert_eq!(e.kind(), std::io::ErrorKind::WouldBlock, "{e}");
    assert!(Writer::create(&p, &config(), true).is_err(), "another recorder does not take it over");
    assert!(cast_mux::open_replacement(&p).is_err(), "nor replaces it");
    assert!(std::fs::read(&p).unwrap() == before, "untouched");
    drop(w);
    released(&p);
    assert!(cast_mux::recover::check(&p).unwrap().is_some(), "its writer is gone: an interrupted recording");
    assert!(cast_mux::recover::finish_interrupted(&p, &keep).is_ok());
    assert!(inspect_file(&p).unwrap().has_mfra);
}

/// A file with a second name (a hard link someone made) is never written by a recovery: the other name may be anything.
#[test]
fn recovery_refuses_a_file_with_two_names() {
    let p = scratch("two-names.mp4");
    let other = scratch("two-names-other.mp4");
    drop(record(&p, 3));
    released(&p);
    std::fs::hard_link(&p, &other).unwrap();
    let before = std::fs::read(&p).unwrap();
    let keep = Path::new(env!("CARGO_TARGET_TMPDIR")).join("cast-mux").join("keep-two-names");
    assert!(cast_mux::recover::check(&p).unwrap().is_some(), "by its content, an interrupted recording");
    let e = cast_mux::recover::finish_interrupted(&p, &keep).unwrap_err();
    assert_eq!(e.kind(), std::io::ErrorKind::PermissionDenied, "{e}");
    assert!(std::fs::read(&p).unwrap() == before, "untouched");
}

/// A sound-only recording (an ISO track: one Opus track, no video) of `seconds`, unfinished.
fn record_sound(path: &Path, seconds: u64) -> Writer {
    let config = Config {
        video: None,
        audio: vec![AudioTrack { channels: 2, pre_skip: 312, input_sample_rate: 48_000, name: "Microfone".into() }],
        fragment_ns: 2_000_000_000,
        sync: true,
    };
    let mut w = Writer::create(path, &config, true).unwrap();
    for i in 0..seconds * 50 {
        w.write_audio(0, &[0xfc, 0xff, 0xfe, (i % 251) as u8], i * 20_000_000, 960).unwrap();
    }
    w
}

/// The ISO sound tracks (sound-only files) are recovered too: an interrupted one is ours (it says who wrote it), is
/// finished with its durations (no seek index: a sound-only file has none, finished or not) and is not touched again; a
/// finished one is never listed; another program's sound-only file is never touched.
#[test]
fn an_interrupted_iso_sound_track_is_recovered() {
    let keep = Path::new(env!("CARGO_TARGET_TMPDIR")).join("cast-mux").join("keep-iso");
    let p = scratch("aula · ISO microfone.mp4");
    drop(record_sound(&p, 7));
    released(&p);
    let before = cast_mux::recover::check(&p).unwrap().expect("an interrupted recording of ours, with no video track");
    assert!(before.is_ours() && before.video().is_none() && before.movie_duration_ms == 0, "{before:?}");
    let r = cast_mux::recover::finish_interrupted(&p, &keep).unwrap();
    assert!((r.duration_s - 6.0).abs() < 0.1, "the complete fragments: {r:?}");
    let i = inspect_file(&p).unwrap();
    assert!(i.movie_duration_ms > 0 && !i.is_unfinished(), "{i:?}");
    assert!(cast_mux::recover::check(&p).unwrap().is_none(), "finished now");
    assert!(cast_mux::recover::finish_interrupted(&p, &keep).is_err(), "and not again");
    if let Some((ok, _, duration)) = ffprobe_packets(&p, "a:0") {
        assert!(ok);
        assert!((duration - 6.0).abs() < 0.1, "ffprobe duration {duration}");
    }

    let done = scratch("done · ISO microfone.mp4");
    record_sound(&done, 3).finish().unwrap();
    let bytes = std::fs::read(&done).unwrap();
    assert!(inspect_file(&done).unwrap().is_ours(), "a finished one says who wrote it");
    assert!(cast_mux::recover::check(&done).unwrap().is_none(), "a finished sound-only file is not interrupted");
    assert!(cast_mux::recover::finish_interrupted(&done, &keep).is_err());
    assert!(std::fs::read(&done).unwrap() == bytes);

    // another program's sound-only file: the same bytes with the writer's mark renamed
    let other = scratch("other-sound.mp4");
    drop(record_sound(&other, 5));
    released(&other);
    let mut b = std::fs::read(&other).unwrap();
    while let Some(at) = b.windows(12).position(|w| w == b"Kalango Cast") {
        b[at..at + 12].copy_from_slice(b"Other Studio");
    }
    std::fs::write(&other, &b).unwrap();
    assert!(cast_mux::recover::check(&other).unwrap().is_none());
    assert!(cast_mux::recover::finish_interrupted(&other, &keep).is_err());
    assert!(std::fs::read(&other).unwrap() == b, "another program's file was changed");
}

/// A recording of ours with only its header (nothing recorded, never finished: an ISO track whose sound never came) is
/// an empty leftover and is removed; never one with something recorded, one being written, nor one with two names.
#[test]
fn an_empty_leftover_is_removed_and_only_that() {
    let empty = scratch("empty-leftover · ISO microfone.mp4");
    drop(record_sound(&empty, 0));
    released(&empty);
    let i = inspect_file(&empty).unwrap();
    assert!(cast_mux::recover::is_empty_leftover(&i), "{i:?}");
    assert!(cast_mux::recover::remove_empty_leftover(&empty).unwrap());
    assert!(!empty.exists());

    let something = scratch("something-leftover.mp4");
    drop(record_sound(&something, 5));
    released(&something);
    assert!(!cast_mux::recover::remove_empty_leftover(&something).unwrap(), "something was recorded: kept");
    assert!(something.exists());

    let live = scratch("live-leftover.mp4");
    let w = record_sound(&live, 0);
    assert!(cast_mux::recover::remove_empty_leftover(&live).is_err(), "being written: refused");
    assert!(live.exists());
    drop(w);

    let named = scratch("named-leftover.mp4");
    let other = scratch("named-leftover-2.mp4");
    drop(record_sound(&named, 0));
    released(&named);
    std::fs::hard_link(&named, &other).unwrap();
    assert!(cast_mux::recover::remove_empty_leftover(&named).is_err(), "two names: refused");
    assert!(named.exists() && other.exists());
}
