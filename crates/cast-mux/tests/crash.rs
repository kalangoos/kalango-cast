//! A recording cut short (a crash, a full disk) is still a playable file up to its last complete fragment.

use std::path::{Path, PathBuf};
use std::process::Command;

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

/// A real H.264 High SPS/PPS (1920×1080) so that readers accept the sample description.
const PARAMS: &[u8] =
    &[0, 0, 0, 1, 0x67, 0x64, 0x00, 0x28, 0xac, 0xd9, 0x40, 0x78, 0x02, 0x27, 0xe5, 0x84, 0, 0, 0, 1, 0x68, 0xeb, 0xe3, 0xcb, 0x22, 0xc0];

fn scratch(name: &str) -> PathBuf {
    let dir = test_root().join("cast-mux");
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
    // (the disk decides how long the last publications take: a busy one is given time)
    let until = std::time::Instant::now() + std::time::Duration::from_secs(120);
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
    // (what its publisher was given is published on its own, the file's lock held until then)
    released(&path);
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
    let keep = test_root().join("cast-mux").join(".recuperação");
    let _ = std::fs::remove_dir_all(&keep);
    let playable = cast_mux::recover::check(&p).unwrap().expect("an unfinished recording of ours");
    let before = inspect_file(&p).unwrap();
    let good = torn.len() as u64 - before.tail_bytes;

    let r = cast_mux::recover::finish_interrupted(&p, &keep).unwrap();
    assert_eq!(r.cut_bytes, before.tail_bytes);
    assert!((r.duration_s - 6.0).abs() < 0.05, "{r:?}");
    assert_eq!(r.duration_s, playable, "what the gate said plays");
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
    // a second time is refused (already finished); the kept tail, put there by this process, stays whatever its age
    assert!(cast_mux::recover::finish_interrupted(&p, &keep).is_err());
    assert_eq!(cast_mux::recover::clean_kept(&keep, std::time::Duration::from_secs(3600)), 0);
    assert_eq!(cast_mux::recover::clean_kept(&keep, std::time::Duration::ZERO), 0);
}

/// Ages are told by the folder's clock (a kept file's change time) and counted by ours: with ours 8 days ahead of the
/// folder's (round 33: the critic's LD_PRELOAD moved only the process's clock, and a file unmarked in a scan went in the
/// same scan; a network share whose server is a week behind does the same to every file), nothing goes, no mark comes
/// off, what is set aside meanwhile is marked, and the page says what the cleaning does: a week from when both clocks
/// are right (round 34: one decision for both; the page said one thing and the cleaning did another). Within the hour
/// of each other they work as before: the mark comes off, and what is older than its time goes.
#[test]
fn a_folder_whose_clock_is_not_ours_ages_nothing() {
    use cast_mux::recover::{clean_kept, kept_for, with_clock_synced, with_wall_clock_moved, KeptFor, UNSYNCED};
    use std::time::Duration;
    let week = Duration::from_secs(7 * 24 * 3600);
    let keep = test_root().join("cast-mux").join(".recuperação-clocks");
    let _ = std::fs::remove_dir_all(&keep);
    std::fs::create_dir_all(&keep).unwrap();
    let theirs = keep.join("other.mp4.cauda");
    std::fs::write(&theirs, b"x").unwrap();
    let marked = keep.join(format!("marked.mp4.vazio{UNSYNCED}"));
    std::fs::write(&marked, b"y").unwrap();
    with_clock_synced(true, || {
        for ahead in [8 * 24 * 3600, -(8 * 24 * 3600), 2 * 3600] {
            with_wall_clock_moved(ahead, || {
                assert_eq!(clean_kept(&keep, week), 0, "{ahead} s apart");
                assert_eq!(kept_for(&keep), KeptFor::OnceTheClockIsSet, "{ahead} s apart");
            });
            assert!(theirs.exists() && marked.exists(), "{ahead} s apart: something went, or a mark came off");
        }
        // set aside while they disagree: marked, as with our clock not set
        let header = scratch("clocks-header.mp4");
        drop(record_sound(&header, 0));
        released(&header);
        let moved = with_wall_clock_moved(8 * 24 * 3600, || cast_mux::recover::set_aside_if_nothing(&header, &keep, false)).unwrap().unwrap();
        assert!(moved.to_string_lossy().ends_with(UNSYNCED), "{}", moved.display());
        // half an hour apart: they agree; nothing is a week old, the marks come off
        with_wall_clock_moved(1800, || {
            assert_eq!(clean_kept(&keep, week), 0);
            assert_eq!(kept_for(&keep), KeptFor::Week);
        });
        assert!(theirs.exists() && !marked.exists() && keep.join("marked.mp4.vazio").exists() && !moved.exists());
        // and what is older than its time goes (the one this process set aside marked too: unmarked, it ages from
        // then, as with our clock set late)
        std::thread::sleep(Duration::from_millis(20));
        assert_eq!(clean_kept(&keep, Duration::from_millis(1)), 3);
        assert!(!theirs.exists() && !keep.join("marked.mp4.vazio").exists());
    });
    let _ = std::fs::remove_dir_all(&keep);
}

/// Kept files go a week after they were put there, and only when that age can be trusted (round 30): a file another
/// session put there goes once a week old; one whose time is after now (a clock wrong at boot) stays; one this process
/// put there stays, whatever the clock says.
#[test]
fn kept_files_go_only_when_their_age_can_be_trusted() {
    use cast_mux::recover::clean_kept_at;
    let week = std::time::Duration::from_secs(7 * 24 * 3600);
    let keep = test_root().join("cast-mux").join(".recuperação-ages");
    let _ = std::fs::remove_dir_all(&keep);
    std::fs::create_dir_all(&keep).unwrap();
    let now = std::time::SystemTime::now();
    // another session's (written directly, not by this process's recovery)
    let theirs = keep.join("old.mp4.cauda");
    std::fs::write(&theirs, b"x").unwrap();
    assert_eq!(clean_kept_at(&keep, week, now - std::time::Duration::from_secs(3600)), 0, "its time is after that now");
    assert!(theirs.exists());
    assert_eq!(clean_kept_at(&keep, week, now + week / 2), 0, "half a week old");
    assert!(theirs.exists());
    // this process's: set aside now, then the clock says a month later
    let header = scratch("ages-header.mp4");
    drop(record_sound(&header, 0));
    released(&header);
    let moved = cast_mux::recover::set_aside_if_nothing(&header, &keep, false).unwrap().unwrap();
    assert_eq!(clean_kept_at(&keep, week, now + 4 * week), 1, "only the other session's goes");
    assert!(!theirs.exists() && moved.exists());
    let _ = std::fs::remove_dir_all(&keep);
}

/// On vfat or exFAT (no change time: the inode time is the creation time) or a filesystem that cannot be told, and with
/// the clock not synchronized now, no kept file goes by its age (round 31: the vfat/exFAT protection was untested, its
/// mutant survived); on ext4 with the clock synchronized, an old one goes.
#[test]
fn ages_that_cannot_be_trusted_remove_nothing() {
    use cast_mux::recover::{clean_kept_with, EXFAT_TYPE, MSDOS_TYPE};
    const EXT4: i64 = 0xef53;
    let week = std::time::Duration::from_secs(7 * 24 * 3600);
    let keep = test_root().join("cast-mux").join(".recuperação-fs");
    let _ = std::fs::remove_dir_all(&keep);
    std::fs::create_dir_all(&keep).unwrap();
    let old = keep.join("old.mp4.cauda");
    std::fs::write(&old, b"x").unwrap();
    let later = std::time::SystemTime::now() + 4 * week;
    for fs in [Some(MSDOS_TYPE), Some(EXFAT_TYPE), None] {
        assert_eq!(clean_kept_with(&keep, week, later, fs, true), 0, "{fs:?}");
        assert!(old.exists());
    }
    assert_eq!(clean_kept_with(&keep, week, later, Some(EXT4), false), 0, "the clock not synchronized");
    assert!(old.exists());
    assert_eq!(clean_kept_with(&keep, week, later, Some(EXT4), true), 1);
    assert!(!old.exists());
    let _ = std::fs::remove_dir_all(&keep);
}

/// A file set aside while the clock was not synchronized (a machine without a real-time clock restores a saved time at
/// boot: the file's time is then in the past, and another process would delete it early) carries a mark; nothing goes
/// while the clock is not synchronized; the first scan with it synchronized takes the mark off (a rename: its age
/// starts again then) and keeps it; from then on it ages.
#[test]
fn a_file_kept_with_the_clock_wrong_ages_from_when_the_clock_is_right() {
    use cast_mux::recover::{clean_kept_with, with_clock_synced, UNSYNCED};
    const EXT4: i64 = 0xef53;
    let week = std::time::Duration::from_secs(7 * 24 * 3600);
    let keep = test_root().join("cast-mux").join(".recuperação-clock");
    let _ = std::fs::remove_dir_all(&keep);
    std::fs::create_dir_all(&keep).unwrap();
    let header = scratch("clock-header.mp4");
    drop(record_sound(&header, 0));
    released(&header);
    let moved = with_clock_synced(false, || cast_mux::recover::set_aside_if_nothing(&header, &keep, false)).unwrap().unwrap();
    let name = moved.file_name().unwrap().to_string_lossy().to_string();
    assert_eq!(name, format!("clock-header.mp4.vazio{UNSYNCED}"));
    let now = std::time::SystemTime::now();
    let later = now + 4 * week;
    assert_eq!(clean_kept_with(&keep, week, later, Some(EXT4), false), 0);
    assert!(moved.exists(), "the clock still wrong: it stays, marked");
    assert_eq!(clean_kept_with(&keep, week, later, Some(EXT4), true), 0, "the mark goes, the file stays");
    let unmarked = keep.join("clock-header.mp4.vazio");
    assert!(!moved.exists() && unmarked.exists());
    assert_eq!(clean_kept_with(&keep, week, now + week / 7, Some(EXT4), true), 0, "a day after the clock was right");
    assert!(unmarked.exists());
    assert_eq!(clean_kept_with(&keep, week, later, Some(EXT4), true), 1, "four weeks after it");
    let _ = std::fs::remove_dir_all(&keep);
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
    let keep = test_root().join("cast-mux").join(".recuperação-unpublished");
    // (fresh each run: kept tails of earlier runs would fill its names)
    let _ = std::fs::remove_dir_all(&keep);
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
    let keep = test_root().join("cast-mux").join("keep-none");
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
    let keep = test_root().join("cast-mux").join("keep-refused");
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
    let base = test_root().join("cast-mux").join("keep-link");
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
    let keep = test_root().join("cast-mux").join("keep-live");
    let w = record(&p, 5);
    // (its fragments published: nothing of the writer changes the file while the others try)
    assert!(w.wait_published(std::time::Duration::from_secs(120)));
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
    let keep = test_root().join("cast-mux").join("keep-two-names");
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
    let keep = test_root().join("cast-mux").join("keep-iso");
    let p = scratch("aula · ISO microfone.mp4");
    drop(record_sound(&p, 7));
    released(&p);
    let playable = cast_mux::recover::check(&p).unwrap().expect("an interrupted recording of ours, with no video track");
    let before = inspect_file(&p).unwrap();
    assert!(before.is_ours() && before.video().is_none() && before.movie_duration_ms == 0, "{before:?}");
    let r = cast_mux::recover::finish_interrupted(&p, &keep).unwrap();
    assert!((r.duration_s - 6.0).abs() < 0.1, "the complete fragments: {r:?}");
    assert_eq!(r.duration_s, playable, "what the gate said plays");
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

/// A source alone's file (a video ISO file: one picture track, no sound) cut short is ours and is finished like any
/// other, to its last complete fragment (a keyframe every 2 s).
#[test]
fn an_interrupted_iso_picture_is_recovered() {
    let keep = test_root().join("cast-mux").join("keep-iso-picture");
    let p = scratch("aula · ISO tela DP-1.mp4");
    let config = Config { audio: Vec::new(), ..config() };
    let mut w = Writer::create(&p, &config, true).unwrap();
    let mut sample = Vec::new();
    for i in 0..7 * 60u64 {
        let key = i % 120 == 0;
        let mut au = vec![0, 0, 0, 1, if key { 0x65 } else { 0x41 }];
        au.extend(std::iter::repeat_n((i % 251) as u8, if key { 20_000 } else { 3_000 }));
        avc::annexb_to_sample(VideoCodec::H264, &au, &mut sample);
        w.write_video(&sample, i * 1_000_000_000 / 60, key).unwrap();
    }
    drop(w);
    released(&p);
    let before = inspect_file(&p).unwrap();
    assert!(before.is_ours() && before.audio().next().is_none() && before.is_unfinished(), "{before:?}");
    let r = cast_mux::recover::finish_interrupted(&p, &keep).unwrap();
    assert!((r.duration_s - 6.0).abs() < 0.1, "the complete fragments: {r:?}");
    let i = inspect_file(&p).unwrap();
    assert!(i.movie_duration_ms > 0 && !i.is_unfinished() && i.video().is_some_and(|v| v.samples == 360), "{i:?}");
    if let Some((ok, packets, duration)) = ffprobe_packets(&p, "v:0") {
        assert!(ok && packets == 360, "{packets} packets");
        assert!((duration - 6.0).abs() < 0.1, "ffprobe duration {duration}");
    }
}

/// A recording the writer made before its first sound track was the one played (every track enabled, no group) is
/// still its own: one cut short is finished like any other. A new one says its first sound track is the one played.
#[test]
fn an_interrupted_recording_of_the_older_writer_is_finished_too() {
    let path = scratch("whole-older.mp4");
    record(&path, 9).finish().unwrap();
    let i = inspect_file(&path).unwrap();
    let flags: Vec<(bool, u16)> = i.audio().map(|t| (t.enabled, t.group)).collect();
    assert_eq!(flags, [(true, 1), (false, 1)], "the first sound track played, both in one group");
    assert_eq!(i.mix().map(|t| t.name.as_str()), Some("Desktop"));
    let mut torn = torn_copy(&std::fs::read(&path).unwrap(), 3, true);
    // the older writer's sound tracks: enabled, no group (the tkhd boxes: the picture's, then the sound's)
    let tkhds: Vec<usize> = torn.windows(4).enumerate().filter(|(_, w)| *w == b"tkhd").map(|(at, _)| at).take(3).collect();
    for at in &tkhds[1..] {
        assert_eq!(torn[at + 4], 1, "version 1");
        torn[at + 7] = 0x03;
        torn[at + 4 + 46..at + 4 + 48].copy_from_slice(&[0, 0]);
    }
    let older = inspect(&torn);
    assert!(older.audio().all(|t| t.enabled && t.group == 0) && older.mix().is_none(), "they all play");
    let p = scratch("interrupted-older.mp4");
    std::fs::write(&p, &torn).unwrap();
    let keep = test_root().join("cast-mux").join(".recuperação-antiga");
    let _ = std::fs::remove_dir_all(&keep);
    assert!(cast_mux::recover::check(&p).unwrap().is_some(), "an unfinished recording of ours");
    let r = cast_mux::recover::finish_interrupted(&p, &keep).unwrap();
    assert!((r.duration_s - 6.0).abs() < 0.05, "{r:?}");
    assert!(inspect_file(&p).unwrap().has_mfra);
    // one flag of another value is not the writer's
    let mut other = torn.clone();
    other[tkhds[1] + 7] = 0x07;
    let q = scratch("interrupted-other.mp4");
    std::fs::write(&q, &other).unwrap();
    assert!(cast_mux::recover::check(&q).unwrap().is_none());
}

/// A recording of ours with only its header (nothing recorded, never finished: an ISO track whose sound never came) is
/// set aside in the keep folder, never deleted; never one with something recorded, one being written, one with two
/// names, nor one whose header is not exactly the writer's (round 25: a `moov` whose size claims the whole file read as
/// "nothing recorded", and a 10 s recording was deleted).
#[test]
fn only_a_provably_empty_leftover_is_set_aside() {
    let keep = scratch(".recuperação-vazio");
    let _ = std::fs::remove_dir_all(&keep);
    let empty = scratch("empty-leftover · ISO microfone.mp4");
    drop(record_sound(&empty, 0));
    released(&empty);
    assert!(cast_mux::recover::header_only(&std::fs::File::open(&empty).unwrap()));
    let moved = cast_mux::recover::set_aside_if_nothing(&empty, &keep, false).unwrap().unwrap();
    assert!(!empty.exists() && moved == keep.join("empty-leftover · ISO microfone.mp4.vazio") && moved.exists());

    let something = scratch("something-leftover.mp4");
    drop(record_sound(&something, 5));
    released(&something);
    assert_eq!(cast_mux::recover::set_aside_if_nothing(&something, &keep, true).unwrap(), None, "something was recorded: kept");
    assert!(something.exists());

    // its moov's size claims the whole file: a recording, not a header
    let bytes = std::fs::read(&something).unwrap();
    let ftyp = u32::from_be_bytes(bytes[0..4].try_into().unwrap()) as usize;
    let mut claims = bytes.clone();
    claims[ftyp..ftyp + 4].copy_from_slice(&((bytes.len() - ftyp) as u32).to_be_bytes());
    let forged = scratch("moov-claims-all.mp4");
    std::fs::write(&forged, &claims).unwrap();
    assert!(!cast_mux::recover::header_only(&std::fs::File::open(&forged).unwrap()));
    assert_eq!(cast_mux::recover::set_aside_if_nothing(&forged, &keep, true).unwrap(), None);
    assert_eq!(std::fs::read(&forged).unwrap(), claims, "untouched");

    // a header with one word changed, or one byte more, is not the writer's
    let header = scratch("header-forged.mp4");
    drop(record_sound(&header, 0));
    released(&header);
    let good = std::fs::read(&header).unwrap();
    for at in [0usize, 20, good.len() / 2, good.len() - 1] {
        let mut b = good.clone();
        b[at] ^= 0x10;
        std::fs::write(&header, &b).unwrap();
        assert!(!cast_mux::recover::header_only(&std::fs::File::open(&header).unwrap()), "byte {at}");
    }
    let mut b = good.clone();
    b.push(0);
    std::fs::write(&header, &b).unwrap();
    assert!(!cast_mux::recover::header_only(&std::fs::File::open(&header).unwrap()));

    let live = scratch("live-leftover.mp4");
    let w = record_sound(&live, 0);
    assert!(cast_mux::recover::set_aside_if_nothing(&live, &keep, true).is_err(), "being written: refused");
    assert!(live.exists());
    drop(w);

    let named = scratch("named-leftover.mp4");
    let other = scratch("named-leftover-2.mp4");
    drop(record_sound(&named, 0));
    released(&named);
    std::fs::hard_link(&named, &other).unwrap();
    assert!(cast_mux::recover::set_aside_if_nothing(&named, &keep, true).is_err(), "two names: refused");
    assert!(named.exists() && other.exists());

    // set aside again with the same name: never over the first
    let again = scratch("empty-leftover · ISO microfone.mp4");
    drop(record_sound(&again, 0));
    released(&again);
    let second = cast_mux::recover::set_aside_if_nothing(&again, &keep, false).unwrap().unwrap();
    assert!(second != moved && moved.exists() && second.exists());
    let _ = std::fs::remove_dir_all(&keep);
}

/// The file up to the end of its `n`-th fragment (no seek index: a recording interrupted there), and the next
/// sequence number.
fn cut_after(data: &[u8], n: usize) -> (Vec<u8>, u32) {
    let (mut i, mut seen) = (0, 0);
    while i + 8 <= data.len() {
        let size = u32::from_be_bytes(data[i..i + 4].try_into().unwrap()) as usize;
        if &data[i + 4..i + 8] == b"mdat" {
            seen += 1;
            if seen == n {
                return (data[..i + size].to_vec(), n as u32 + 1);
            }
        }
        i += size;
    }
    panic!("not {n} fragments")
}

/// A fragment index as the writer makes it, unpublished (`free`), for one track starting at `start` (ticks): `samples`
/// as (duration, size, flags), its data right after it.
fn crafted_index(seq: u32, track: u32, start: u64, samples: &[(u32, u32, u32)]) -> Vec<u8> {
    let bx = |t: &[u8; 4], body: Vec<u8>| {
        let mut b = ((body.len() + 8) as u32).to_be_bytes().to_vec();
        b.extend_from_slice(t);
        b.extend(body);
        b
    };
    let full = |t: &[u8; 4], vf: u32, body: Vec<u8>| {
        let mut b = vf.to_be_bytes().to_vec();
        b.extend(body);
        bx(t, b)
    };
    let mfhd = full(b"mfhd", 0, seq.to_be_bytes().to_vec());
    let tfhd = full(b"tfhd", 0x02_0000, track.to_be_bytes().to_vec());
    let tfdt = full(b"tfdt", 1 << 24, start.to_be_bytes().to_vec());
    let mut run = (samples.len() as u32).to_be_bytes().to_vec();
    let offset_at = run.len();
    run.extend(0u32.to_be_bytes());
    for (duration, size, flags) in samples {
        run.extend(duration.to_be_bytes());
        run.extend(size.to_be_bytes());
        run.extend(flags.to_be_bytes());
    }
    // the data offset (from the index's first byte): right after the index and the mdat header
    let len = 8 + mfhd.len() + 8 + tfhd.len() + tfdt.len() + 8 + 4 + run.len();
    run[offset_at..offset_at + 4].copy_from_slice(&((len + 8) as u32).to_be_bytes());
    let trun = full(b"trun", 0x0001 | 0x0100 | 0x0200 | 0x0400, run);
    let traf = bx(b"traf", [tfhd, tfdt, trun].concat());
    let mut moof = bx(b"moof", [mfhd, traf].concat());
    assert_eq!(moof.len(), len);
    moof[4..8].copy_from_slice(b"free");
    moof
}

fn mdat(payload: &[u8]) -> Vec<u8> {
    let mut b = ((payload.len() + 8) as u32).to_be_bytes().to_vec();
    b.extend_from_slice(b"mdat");
    b.extend_from_slice(payload);
    b
}

const SYNC: u32 = 0x0200_0000;

/// Recovery never publishes a fragment that is not whole and real, and never writes to a file that is not an
/// unfinished recording of ours (round 24's variants): each such fragment is cut as the tail, the file plays as before
/// and nothing of another program's file changes. Also the checks each one relies on: the next sequence number, the
/// data size, the index size limit.
#[test]
fn recovery_never_publishes_what_does_not_fit() {
    let path = scratch("variants-base.mp4");
    record(&path, 9).finish().unwrap();
    let data = std::fs::read(&path).unwrap();
    let (base, next) = cut_after(&data, 2);
    let tracks = inspect(&base).tracks.iter().map(|t| (t.handler.clone(), t.id, t.end_ticks)).collect::<Vec<_>>();
    let (_, video, vend) = tracks.iter().find(|t| t.0 == "vide").unwrap().clone();
    let (_, sound, send) = tracks.iter().find(|t| t.0 == "soun").unwrap().clone();
    // a sample as the writer stores it: one IDR NAL of 20 bytes
    let mut idr = 20u32.to_be_bytes().to_vec();
    idr.push(0x65);
    idr.extend([7u8; 19]);
    let good = |seq: u32| [crafted_index(seq, video, vend, &[(1500, idr.len() as u32, SYNC)]), mdat(&idr)].concat();
    let keep = test_root().join("cast-mux").join(".recuperação-variants");
    // (fresh each run: kept tails of earlier runs would fill its names)
    let _ = std::fs::remove_dir_all(&keep);
    let recover = |name: &str, tail: Vec<u8>| {
        let p = scratch(&format!("variant-{name}.mp4"));
        std::fs::write(&p, [base.clone(), tail].concat()).unwrap();
        let r = cast_mux::recover::finish_interrupted(&p, &keep).unwrap();
        let i = inspect_file(&p).unwrap();
        (r, i.fragments, p)
    };
    // the control: a whole fragment of ours is published
    let (r, frags, _) = recover("good", good(next));
    assert_eq!((r.cut_bytes, frags), (0, 3), "{r:?}");
    // R2: not the next sequence number
    let (r, frags, _) = recover("seq", good(next + 1));
    assert!(r.cut_bytes > 0 && frags == 2, "{r:?}");
    // R3: the data is not the size the index lists
    let short = [crafted_index(next, video, vend, &[(1500, idr.len() as u32 + 4, SYNC)]), mdat(&idr)].concat();
    let (r, frags, _) = recover("size", short);
    assert!(r.cut_bytes > 0 && frags == 2, "{r:?}");
    // v5: a track the file does not have; the file still plays
    let v5 = [crafted_index(next, 99, vend, &[(1500, idr.len() as u32, SYNC)]), mdat(&idr)].concat();
    let (r, frags, p) = recover("track", v5);
    assert!(r.cut_bytes > 0 && frags == 2, "{r:?}");
    if let Some((ok, packets, _)) = ffprobe_packets(&p, "v:0") {
        assert!(ok);
        assert_eq!(packets, 240);
    }
    // v3: data with plausible lengths that is not a whole access unit (a NAL running past the sample, a bad type)
    let mut bad = 10u32.to_be_bytes().to_vec();
    bad.extend([0x65; 6]);
    bad.extend(12u32.to_be_bytes());
    bad.extend([0x5f; 6]);
    let v3 = [crafted_index(next, video, vend, &[(1500, bad.len() as u32, SYNC)]), mdat(&bad)].concat();
    let (r, frags, _) = recover("random", v3);
    assert!(r.cut_bytes > 0 && frags == 2, "{r:?}");
    // a sync sample with no IDR picture
    let mut p_frame = 20u32.to_be_bytes().to_vec();
    p_frame.push(0x41);
    p_frame.extend([7u8; 19]);
    let no_idr = [crafted_index(next, video, vend, &[(1500, p_frame.len() as u32, SYNC)]), mdat(&p_frame)].concat();
    let (r, frags, _) = recover("no-idr", no_idr);
    assert!(r.cut_bytes > 0 && frags == 2, "{r:?}");
    // R5: an index over 1 MB (90 000 one-byte sound samples: well formed, but no index of ours is that large)
    let many: Vec<(u32, u32, u32)> = vec![(960, 1, SYNC); 90_000];
    let big = [crafted_index(next, sound, send, &many), mdat(&[0xfcu8; 90_000])].concat();
    let (r, frags, _) = recover("big-index", big);
    assert!(r.cut_bytes > 0 && frags == 2, "{r:?}");
    // the same well formed sound fragment, small: published (the limit is what refused the large one)
    let few: Vec<(u32, u32, u32)> = vec![(960, 1, SYNC); 100];
    let (r, frags, _) = recover("small-index", [crafted_index(next, sound, send, &few), mdat(&[0xfcu8; 100])].concat());
    assert_eq!((r.cut_bytes, frags), (0, 3), "{r:?}");
    // v4: another program's file (no Kalango Cast mark, no Kalango Cast track): refused, and not one byte changes
    let mut theirs_data = [base.clone(), good(next)].concat();
    while let Some(at) = theirs_data.windows(12).position(|w| w == b"Kalango Cast") {
        theirs_data[at..at + 12].copy_from_slice(b"Other Tool  ");
    }
    let theirs = scratch("variant-theirs.mp4");
    std::fs::write(&theirs, &theirs_data).unwrap();
    assert!(cast_mux::recover::finish_interrupted(&theirs, &keep).is_err());
    assert!(std::fs::read(&theirs).unwrap() == theirs_data, "nothing written to another program's file");
}

/// v2: an index declaring ~4 GB of data on a sparse file of a few kB: nothing large is read or allocated, it is cut,
/// and the kept tail stores no more than the data really there (the holes stay holes).
#[test]
fn a_huge_sparse_tail_is_cut_cheaply() {
    use std::os::unix::fs::MetadataExt;
    let path = scratch("sparse-base.mp4");
    record(&path, 9).finish().unwrap();
    let data = std::fs::read(&path).unwrap();
    let (base, next) = cut_after(&data, 2);
    let (video, vend) = inspect(&base).video().map(|v| (v.id, v.end_ticks)).unwrap();
    let p = scratch("variant-sparse.mp4");
    let mut head = [base.clone(), crafted_index(next, video, vend, &[(1500, 0xffff_0000, SYNC)])].concat();
    head.extend(0xffff_0008u32.to_be_bytes());
    head.extend_from_slice(b"mdat");
    head.extend([0u8; 16_000]);
    std::fs::write(&p, &head).unwrap();
    // the declared data, a hole
    std::fs::OpenOptions::new().write(true).open(&p).unwrap().set_len(head.len() as u64 + 0xffff_0000 - 16_000).unwrap();
    let keep = test_root().join("cast-mux").join(".recuperação-sparse");
    // (fresh each run: kept tails of earlier runs would fill its names)
    let _ = std::fs::remove_dir_all(&keep);
    let t = std::time::Instant::now();
    let r = cast_mux::recover::finish_interrupted(&p, &keep).unwrap();
    assert!(t.elapsed() < std::time::Duration::from_secs(20), "{:?}", t.elapsed());
    assert!(r.cut_bytes > 4_000_000_000, "{r:?}");
    let kept = std::fs::metadata(r.kept.as_ref().unwrap()).unwrap();
    assert_eq!(kept.len(), r.cut_bytes, "the tail's length");
    assert!(kept.blocks() * 512 < 8 << 20, "only what is really there is stored: {} bytes", kept.blocks() * 512);
    assert_eq!(inspect_file(&p).unwrap().fragments, 2);
    let _ = std::fs::remove_file(r.kept.unwrap());
}

/// An empty file is set aside by `recover` only when it is a recording's name (`.mp4`), this user's, with one name and
/// not being written, and only when asked for it: `recover notas.txt` never moves a note (round 24); never deleted.
#[test]
fn only_an_empty_recording_is_set_aside() {
    let keep = scratch(".recuperação-zero");
    let _ = std::fs::remove_dir_all(&keep);
    let mp4 = scratch("empty-zero.mp4");
    std::fs::write(&mp4, b"").unwrap();
    assert_eq!(cast_mux::recover::set_aside_if_nothing(&mp4, &keep, false).unwrap(), None, "not asked for empty files");
    let moved = cast_mux::recover::set_aside_if_nothing(&mp4, &keep, true).unwrap().unwrap();
    assert!(!mp4.exists() && moved.exists());
    let note = scratch("notas.txt");
    std::fs::write(&note, b"").unwrap();
    assert_eq!(cast_mux::recover::set_aside_if_nothing(&note, &keep, true).unwrap(), None);
    assert!(note.exists(), "not a recording's name: kept");
    let full = scratch("cheio.mp4");
    std::fs::write(&full, b"x").unwrap();
    assert_eq!(cast_mux::recover::set_aside_if_nothing(&full, &keep, true).unwrap(), None);
    assert!(full.exists());
    let _ = std::fs::remove_dir_all(&keep);
}

/// A torn tail larger than any fragment (70 MB of data that is no box) is kept whole: nothing cut from a recording is
/// ever lost (round 27: a 73 MB tail kept only 64 MB).
#[test]
fn a_tail_larger_than_a_fragment_is_kept_whole() {
    use std::os::unix::fs::MetadataExt;
    let path = scratch("kept-cap-base.mp4");
    record(&path, 5).finish().unwrap();
    let (base, _) = cut_after(&std::fs::read(&path).unwrap(), 2);
    let p = scratch("kept-cap.mp4");
    let mut f = std::fs::File::create(&p).unwrap();
    std::io::Write::write_all(&mut f, &base).unwrap();
    let block = vec![0x5au8; 1 << 20];
    for _ in 0..70 {
        std::io::Write::write_all(&mut f, &block).unwrap();
    }
    drop(f);
    let keep = test_root().join("cast-mux").join(".recuperação-cap");
    // (fresh each run: kept tails of earlier runs would fill its names)
    let _ = std::fs::remove_dir_all(&keep);
    // (in its own thread: a copy that never stops at the cap fails here instead of hanging the suite)
    let (tx, rx) = std::sync::mpsc::channel();
    let (p2, keep2) = (p.clone(), keep.clone());
    std::thread::spawn(move || tx.send(cast_mux::recover::finish_interrupted(&p2, &keep2)));
    let r = rx.recv_timeout(std::time::Duration::from_secs(60)).expect("the tail is copied in time").unwrap();
    assert_eq!(r.cut_bytes, 70 << 20);
    let kept = std::fs::metadata(r.kept.as_ref().unwrap()).unwrap();
    assert_eq!(kept.len(), 70 << 20, "the tail's length");
    let stored = kept.blocks() * 512;
    assert!(stored >= 70 << 20, "{stored} bytes stored");
    assert!(std::fs::read(r.kept.as_ref().unwrap()).unwrap().iter().all(|b| *b == 0x5a), "every byte of it");
    let _ = std::fs::remove_file(r.kept.unwrap());
    let _ = std::fs::remove_file(&p);
}

/// A crash in the first 2 s (its first fragment torn: header, the index still `free`, part of its data): nothing plays,
/// so it is not "finished" to 0 s; it is set aside whole, never deleted (round 26).
#[test]
fn a_crash_in_the_first_fragment_is_set_aside_not_finished() {
    let path = scratch("first-fragment-base.mp4");
    // (interrupted: its durations still 0, as a crash leaves them)
    drop(record(&path, 5));
    released(&path);
    let data = std::fs::read(&path).unwrap();
    let unpublished = whole_unpublished(&data, 0);
    let torn = &unpublished[..unpublished.len() - 5000];
    let p = scratch("first-fragment-torn.mp4");
    std::fs::write(&p, torn).unwrap();
    let keep = test_root().join("cast-mux").join(".recuperação-first");
    let _ = std::fs::remove_dir_all(&keep);
    assert!(cast_mux::recover::check(&p).unwrap().is_none(), "nothing to finish");
    assert!(cast_mux::recover::finish_interrupted(&p, &keep).is_err());
    assert_eq!(std::fs::read(&p).unwrap(), torn, "not finished to 0 s");
    assert!(cast_mux::recover::nothing_plays(&std::fs::File::open(&p).unwrap()).unwrap());
    let moved = cast_mux::recover::set_aside_if_nothing(&p, &keep, false).unwrap().expect("set aside");
    assert!(!p.exists());
    assert_eq!(std::fs::read(&moved).unwrap(), torn, "whole, never deleted");
    // with its first fragment whole, something plays: never set aside
    let whole = scratch("first-fragment-whole.mp4");
    std::fs::write(&whole, &unpublished).unwrap();
    assert!(!cast_mux::recover::nothing_plays(&std::fs::File::open(&whole).unwrap()).unwrap());
    assert_eq!(cast_mux::recover::set_aside_if_nothing(&whole, &keep, false).unwrap(), None);
    let _ = std::fs::remove_dir_all(&keep);
}

/// A video-only recording whose last fragment on disk holds one frame for `hold_s` (a still screen, then the crash):
/// keyframes at 0, 2 and 4 s, the frame at 4 s lasting until the next comes.
fn still_then_crash(name: &str, hold_s: u64) -> PathBuf {
    still_frames(name, &[0, 2, 4, 4 + hold_s])
}

/// A video-only recording of a frame at each of `at_s` (keyframes), dropped without finishing: each frame is the only
/// one of its fragment, lasting until the next; the last one's fragment never written.
fn still_frames(name: &str, at_s: &[u64]) -> PathBuf {
    let path = scratch(name);
    let config = Config {
        video: Some(VideoTrack { codec: VideoCodec::H264, width: 640, height: 360, config: avc::avcc(PARAMS).unwrap() }),
        audio: vec![],
        fragment_ns: 2_000_000_000,
        sync: false,
    };
    let mut w = Writer::create(&path, &config, true).unwrap();
    let mut sample = Vec::new();
    for pts in at_s.iter().copied() {
        let mut au = vec![0, 0, 0, 1, 0x65];
        au.extend([7u8; 30]);
        avc::annexb_to_sample(VideoCodec::H264, &au, &mut sample);
        w.write_video(&sample, pts * 1_000_000_000, true).unwrap();
    }
    drop(w);
    released(&path);
    path
}

/// A still screen holds a frame for as long as it is still: its fragment plays in full however long that is, the last
/// one too (rounds 27 and 28: never refused nor cut for how long frames last).
#[test]
fn a_still_frame_of_any_length_plays() {
    let keep = test_root().join("cast-mux").join(".recuperação-held");
    let _ = std::fs::remove_dir_all(&keep);
    for (hold, plays) in [(59, 63.0), (61, 65.0), (600, 604.0)] {
        let r = cast_mux::recover::finish_interrupted(&still_then_crash(&format!("held-{hold}.mp4"), hold), &keep).unwrap();
        assert!((r.duration_s - plays).abs() < 0.01 && r.cut_bytes == 0, "{hold}: {r:?}");
    }
    let r = cast_mux::recover::finish_interrupted(&still_frames("held-many.mp4", &[0, 2, 4, 74, 135, 900]), &keep).unwrap();
    assert!((r.duration_s - 900.0).abs() < 0.01 && r.cut_bytes == 0, "{r:?}");
    let _ = std::fs::remove_dir_all(&keep);
}

/// At most 4 unpublished fragments are published (the writer leaves one; a few are tolerated): of 5, the 5th is cut.
#[test]
fn at_most_four_unpublished_fragments_are_published() {
    let path = scratch("five-pending-base.mp4");
    record(&path, 15).finish().unwrap();
    let mut data = std::fs::read(&path).unwrap();
    let mut moofs = Vec::new();
    let mut i = 0;
    while i + 8 <= data.len() {
        let size = u32::from_be_bytes(data[i..i + 4].try_into().unwrap()) as usize;
        match &data[i + 4..i + 8] {
            b"moof" => moofs.push(i),
            b"mfra" => {
                data.truncate(i);
                break;
            }
            _ => {}
        }
        i += size;
    }
    assert!(moofs.len() >= 7, "{} fragments", moofs.len());
    let first_pending = moofs.len() - 5;
    for at in &moofs[first_pending..] {
        data[at + 4..at + 8].copy_from_slice(b"free");
    }
    let p = scratch("five-pending.mp4");
    std::fs::write(&p, &data).unwrap();
    let keep = test_root().join("cast-mux").join(".recuperação-five");
    let _ = std::fs::remove_dir_all(&keep);
    let r = cast_mux::recover::finish_interrupted(&p, &keep).unwrap();
    assert!(r.cut_bytes > 0, "{r:?}");
    assert_eq!(inspect_file(&p).unwrap().fragments as usize, first_pending + 4);
    let _ = std::fs::remove_dir_all(&keep);
}

/// A forged frame of 70 s in the last fragment, then a fragment of sound going on: nothing the writer guarantees says
/// otherwise, so all of it plays, and what is said to play is what the index says (round 28).
#[test]
fn a_self_consistent_forged_length_plays_as_its_index_says() {
    let path = scratch("unproven-base.mp4");
    drop(record(&path, 6));
    released(&path);
    let mut data = std::fs::read(&path).unwrap();
    let before = inspect(&data);
    // the last fragment's video run: its last frame forged to 70 s
    let mut moofs = Vec::new();
    let mut i = 0;
    while i + 8 <= data.len() {
        let size = u32::from_be_bytes(data[i..i + 4].try_into().unwrap()) as usize;
        if &data[i + 4..i + 8] == b"moof" {
            moofs.push((i, size));
        }
        i += size;
    }
    let (m, size) = *moofs.last().unwrap();
    let trun = m + data[m..m + size].windows(4).position(|w| w == b"trun").unwrap() - 4;
    let n = u32::from_be_bytes(data[trun + 12..trun + 16].try_into().unwrap()) as usize;
    let last = trun + 20 + (n - 1) * 12;
    data[last..last + 4].copy_from_slice(&(70 * 90_000u32).to_be_bytes());
    // then a fragment of sound only, going on exactly where the first sound track ended
    let sound = before.tracks.iter().find(|t| t.handler == "soun").unwrap();
    let samples: Vec<(u32, u32, u32)> = vec![(960, 1, SYNC); 50];
    data.extend(crafted_index(moofs.len() as u32 + 1, sound.id, sound.end_ticks, &samples));
    data.extend(mdat(&[0xfc; 50]));
    let p = scratch("unproven.mp4");
    std::fs::write(&p, &data).unwrap();
    let keep = test_root().join("cast-mux").join(".recuperação-unproven");
    let _ = std::fs::remove_dir_all(&keep);
    let r = cast_mux::recover::finish_interrupted(&p, &keep).unwrap();
    let i = inspect_file(&p).unwrap();
    assert_eq!(i.fragments as usize, moofs.len() + 1, "{r:?}");
    assert!((r.duration_s - i.duration_s()).abs() < 1e-6 && r.duration_s > before.duration_s() + 60.0, "{r:?}");
    let _ = std::fs::remove_dir_all(&keep);
}

/// A sparse torn tail with data, a hole, then data again: every run of its data is kept, the hole stays a hole.
#[test]
fn every_run_of_a_sparse_tail_is_kept() {
    use std::os::unix::fs::FileExt;
    let path = scratch("runs-base.mp4");
    record(&path, 5).finish().unwrap();
    let (base, _) = cut_after(&std::fs::read(&path).unwrap(), 2);
    let p = scratch("runs.mp4");
    std::fs::write(&p, &base).unwrap();
    let f = std::fs::OpenOptions::new().write(true).open(&p).unwrap();
    let hole: u64 = 16 << 20;
    f.write_all_at(&[0x11; 4096], base.len() as u64).unwrap();
    f.write_all_at(&[0x22; 4096], base.len() as u64 + 4096 + hole).unwrap();
    drop(f);
    let keep = test_root().join("cast-mux").join(".recuperação-runs");
    let _ = std::fs::remove_dir_all(&keep);
    let r = cast_mux::recover::finish_interrupted(&p, &keep).unwrap();
    let kept = std::fs::read(r.kept.as_ref().unwrap()).unwrap();
    assert_eq!(kept.len() as u64, 4096 + hole + 4096);
    assert!(kept[..4096].iter().all(|b| *b == 0x11) && kept[kept.len() - 4096..].iter().all(|b| *b == 0x22), "both runs of data");
    let _ = std::fs::remove_dir_all(&keep);
}

/// A recording whose frames each last 13.25 hours (the longest a frame's length can say), 20 of them: a forged file
/// can be consistent this way, and then it plays that long in any player. It is finished, saying what its index says,
/// and nothing is written anywhere but in it (round 28: "906774 s" is not a lie when players read the same).
#[test]
fn a_consistent_very_long_recording_plays_as_its_index_says() {
    let at: Vec<u64> = (0..20).map(|k| k * 47_721).collect();
    let p = still_frames("very-long.mp4", &at);
    let keep = test_root().join("cast-mux").join(".recuperação-very-long");
    let _ = std::fs::remove_dir_all(&keep);
    let said = cast_mux::recover::check(&p).unwrap().expect("finishable");
    let r = cast_mux::recover::finish_interrupted(&p, &keep).unwrap();
    let i = inspect_file(&p).unwrap();
    assert_eq!(r.duration_s, said);
    assert!((r.duration_s - i.duration_s()).abs() < 1e-6 && r.duration_s > 900_000.0, "{r:?}");
    assert!(r.cut_bytes == 0 && !keep.exists(), "nothing written outside it");
    if let Some((ok, _, duration)) = ffprobe_packets(&p, "v:0") {
        assert!(ok);
        assert!((duration - r.duration_s).abs() < 1.0, "ffprobe {duration} s");
    }
}

/// What the recovery says of a file: an interrupted recording of ours is finishable; a finished one is none to speak
/// of (never listed as "not recovered"); one of ours it will not finish is refused with why; another program's is none.
#[test]
fn the_verdict_on_each_kind_of_file() {
    use cast_mux::recover::{verdict, Verdict};
    let cut = scratch("verdict-cut.mp4");
    drop(record(&cut, 5));
    released(&cut);
    assert!(matches!(verdict(&cut).unwrap(), Verdict::Finishable(s) if s > 3.0));
    let done = scratch("verdict-done.mp4");
    record(&done, 3).finish().unwrap();
    assert_eq!(verdict(&done).unwrap(), Verdict::NotOne, "a finished recording");
    let iso = scratch("verdict-done-iso.mp4");
    record_sound(&iso, 3).finish().unwrap();
    assert_eq!(verdict(&iso).unwrap(), Verdict::NotOne, "a finished sound track");
    let mut data = std::fs::read(&cut).unwrap();
    let moof = data.windows(4).position(|w| w == b"moof").unwrap() - 4;
    data[moof + 20..moof + 24].copy_from_slice(&7u32.to_be_bytes());
    let refused = scratch("verdict-refused.mp4");
    std::fs::write(&refused, &data).unwrap();
    assert!(matches!(verdict(&refused).unwrap(), Verdict::Refused(_)));
    let theirs = scratch("verdict-theirs.mp4");
    std::fs::write(&theirs, b"\0\0\0\x08ftyp").unwrap();
    assert_eq!(verdict(&theirs).unwrap(), Verdict::NotOne);
}

/// Each protection of what was set aside, alone (round 30: one masked the other's mutant): a file moved into the keep
/// folder keeps its old time but is aged by when it got there (its inode's time); and setting aside gives the file the
/// time it was set aside.
#[test]
fn what_was_set_aside_is_aged_by_when_it_got_there() {
    let keep = test_root().join("cast-mux").join(".recuperação-aged");
    let _ = std::fs::remove_dir_all(&keep);
    std::fs::create_dir_all(&keep).unwrap();
    let weeks_ago = std::time::SystemTime::now() - std::time::Duration::from_secs(30 * 24 * 3600);
    // moved in by a plain rename (its own time stays weeks old)
    let outside = scratch("aged-outside.mp4.vazio");
    std::fs::write(&outside, b"x").unwrap();
    std::fs::OpenOptions::new().write(true).open(&outside).unwrap().set_modified(weeks_ago).unwrap();
    let inside = keep.join("aged.mp4.vazio");
    std::fs::rename(&outside, &inside).unwrap();
    assert_eq!(cast_mux::recover::clean_kept(&keep, std::time::Duration::from_secs(7 * 24 * 3600)), 0);
    assert!(inside.exists(), "aged by when it got there, not by its own time");
    // set aside: its time is now
    let header = scratch("aged-header.mp4");
    drop(record_sound(&header, 0));
    released(&header);
    std::fs::OpenOptions::new().write(true).open(&header).unwrap().set_modified(weeks_ago).unwrap();
    let moved = cast_mux::recover::set_aside_if_nothing(&header, &keep, false).unwrap().unwrap();
    let age = std::fs::metadata(&moved).unwrap().modified().unwrap().elapsed().unwrap_or_default();
    assert!(age < std::time::Duration::from_secs(60), "its time is when it was set aside: {age:?} ago");
    let _ = std::fs::remove_dir_all(&keep);
}

/// A video recording in which no picture reached the disk (every frame lost, the sound kept) is said to be sound only;
/// one with pictures is not (round 30: "6.01 s playable" with no image).
#[test]
fn a_recording_without_pictures_is_said_to_be_sound_only() {
    let keep = test_root().join("cast-mux").join(".recuperação-sound-only");
    let _ = std::fs::remove_dir_all(&keep);
    let p = scratch("sound-only-video.mp4");
    let mut w = Writer::create(&p, &config(), true).unwrap();
    for i in 0..300u64 {
        for track in 0..2 {
            w.write_audio(track, &[0xfc, 0xff, 0xfe, 1], i * 20_000_000, 960).unwrap();
        }
    }
    drop(w);
    released(&p);
    let r = cast_mux::recover::finish_interrupted(&p, &keep).unwrap();
    assert!(r.sound_only && r.duration_s > 3.0, "{r:?}");
    let q = scratch("with-pictures.mp4");
    drop(record(&q, 5));
    released(&q);
    assert!(!cast_mux::recover::finish_interrupted(&q, &keep).unwrap().sound_only);
    let _ = std::fs::remove_dir_all(&keep);
}

/// A torn tail kept while the clock is not synchronized carries the mark too (as a file set aside does): its time then
/// is not to be trusted.
#[test]
fn a_tail_kept_with_the_clock_wrong_is_marked() {
    use cast_mux::recover::{with_clock_synced, UNSYNCED};
    let base = scratch("clock-tail-base.mp4");
    record(&base, 5).finish().unwrap();
    let (mut data, _) = cut_after(&std::fs::read(&base).unwrap(), 2);
    data.extend_from_slice(&[0x5a; 4096]);
    let torn = scratch("clock-tail.mp4");
    std::fs::write(&torn, &data).unwrap();
    let keep = test_root().join("cast-mux").join(".recuperação-clock-tail");
    let _ = std::fs::remove_dir_all(&keep);
    let r = with_clock_synced(false, || cast_mux::recover::finish_interrupted(&torn, &keep)).unwrap();
    let kept = r.kept.unwrap();
    assert_eq!(kept.file_name().unwrap().to_string_lossy(), format!("clock-tail.mp4.cauda{UNSYNCED}"));
    let _ = std::fs::remove_dir_all(&keep);
}

/// A marked file whose mark cannot come off (every name without it taken) stays, whatever its time says: its age is
/// not known until the mark comes off.
#[test]
fn a_marked_file_whose_mark_cannot_come_off_stays() {
    use cast_mux::recover::{clean_kept_with, UNSYNCED};
    const EXT4: i64 = 0xef53;
    let week = std::time::Duration::from_secs(7 * 24 * 3600);
    let keep = test_root().join("cast-mux").join(".recuperação-stuck-mark");
    let _ = std::fs::remove_dir_all(&keep);
    std::fs::create_dir_all(&keep).unwrap();
    let marked = keep.join(format!("a.mp4.cauda{UNSYNCED}"));
    std::fs::write(&marked, b"tail").unwrap();
    // every name it could take is taken (by folders: the cleaning never removes one)
    for n in 1..100 {
        let name = if n == 1 { "a.mp4.cauda".to_string() } else { format!("a.mp4.cauda.{n}") };
        std::fs::create_dir(keep.join(name)).unwrap();
    }
    let later = std::time::SystemTime::now() + 4 * week;
    clean_kept_with(&keep, week, later, Some(EXT4), true);
    assert!(marked.exists(), "its age is not known: it stays");
    let _ = std::fs::remove_dir_all(&keep);
}
