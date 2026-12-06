//! The writer's byte-level guarantees (offsets, where fragments are cut) and the safe opening of the output file.

use std::io::ErrorKind;
use std::os::unix::fs::{symlink, PermissionsExt};
use std::path::{Path, PathBuf};

use cast_core::VideoCodec;
use cast_mux::{avc, open_output, remove_if_ours_and_empty, Config, VideoTrack, Writer};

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

fn scratch(name: &str) -> PathBuf {
    // (under this binary's folder, which goes when it ends: round 36, each run left these in /tmp)
    let dir = test_root().join(name);
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn config(fragment_ns: u64) -> Config {
    Config {
        video: Some(VideoTrack { codec: VideoCodec::H264, width: 1920, height: 1080, config: avc::avcc(PARAMS).unwrap() }),
        audio: vec![],
        fragment_ns,
        sync: false,
    }
}

/// The top-level boxes of a file: (type, start, size).
fn top_boxes(data: &[u8]) -> Vec<([u8; 4], usize, usize)> {
    let mut out = Vec::new();
    let mut i = 0;
    while i + 8 <= data.len() {
        let size = u32::from_be_bytes(data[i..i + 4].try_into().unwrap()) as usize;
        out.push((data[i + 4..i + 8].try_into().unwrap(), i, size));
        i += size.max(8);
    }
    out
}

/// Writes `frames` video samples at 30 fps; sample `i` is 100 bytes of `(i + 1) as u8`; keyframes at `keys`.
fn write(path: &Path, fragment_ns: u64, frames: u64, keys: &[u64]) {
    let mut w = Writer::create(path, &config(fragment_ns), false).unwrap();
    for i in 0..frames {
        w.write_video(&[(i + 1) as u8; 100], i * 1_000_000_000 / 30, keys.contains(&i)).unwrap();
    }
    w.finish().unwrap();
}

#[test]
fn the_trun_data_offset_points_at_the_samples_bytes() {
    let dir = scratch("offset");
    let path = dir.join("a.mp4");
    // a keyframe at 0 and at 2 s: the second flushes the first fragment (60 samples)
    write(&path, 2_000_000_000, 90, &[0, 60]);
    let data = std::fs::read(&path).unwrap();
    let moofs: Vec<_> = top_boxes(&data).into_iter().filter(|b| &b.0 == b"moof").collect();
    assert_eq!(moofs.len(), 2);
    for (n, (_, start, size)) in moofs.iter().enumerate() {
        let moof = &data[*start..start + size];
        let at = moof.windows(4).position(|w| w == b"trun").expect("trun");
        // after the type: version+flags (4), sample_count (4), data_offset (4)
        let offset = u32::from_be_bytes(moof[at + 12..at + 16].try_into().unwrap()) as usize;
        let first = if n == 0 { 1u8 } else { 61u8 };
        assert_eq!(data[start + offset], first, "fragment {n}: the first sample's byte");
        assert_eq!(&data[start + offset..start + offset + 100], &[first; 100]);
        // and the mdat header sits right before it
        assert_eq!(&data[start + offset - 4..start + offset], b"mdat");
    }
}

/// The first sample's byte of each fragment (the frames' bytes are their number from 1).
fn fragment_starts(path: &Path) -> Vec<u8> {
    let data = std::fs::read(path).unwrap();
    top_boxes(&data)
        .into_iter()
        .filter(|b| &b.0 == b"moof")
        .map(|(_, start, size)| {
            let moof = &data[start..start + size];
            let at = moof.windows(4).position(|w| w == b"trun").expect("trun");
            data[start + u32::from_be_bytes(moof[at + 12..at + 16].try_into().unwrap()) as usize]
        })
        .collect()
}

/// Fragments are cut at keyframes (every fragment); without keyframes, never more than a fragment and a quarter waits
/// (docs/GRAVADOR-TEMPO.md: the bound on a crash's loss); after such a cut, the next keyframe half a fragment on is a
/// cut again, so the fragments are back at keyframes.
#[test]
fn fragments_are_cut_at_keyframes_and_never_wait_long() {
    let dir = scratch("cut");
    // 5 s at 30 fps, a keyframe every 2 s, 2 s fragments: cut at each keyframe
    let path = dir.join("a.mp4");
    write(&path, 2_000_000_000, 150, &[0, 60, 120]);
    assert_eq!(fragment_starts(&path), [1, 61, 121]);
    // a single keyframe and 1 s fragments: cut every 1.27 s (38 frames), never more waiting
    let path = dir.join("b.mp4");
    write(&path, 1_000_000_000, 150, &[0]);
    assert_eq!(fragment_starts(&path), [1, 39, 77, 115]);
    // a second keyframe at 2.5 s: a cut there, back on the keyframe
    let path = dir.join("c.mp4");
    write(&path, 1_000_000_000, 150, &[0, 75]);
    assert_eq!(fragment_starts(&path), [1, 39, 76, 114]);
}

#[test]
fn a_new_file_is_private_and_exclusive() {
    let dir = scratch("new");
    let p = dir.join("a.mp4");
    let f = open_output(&p, false).unwrap();
    assert_eq!(f.metadata().unwrap().permissions().mode() & 0o777, 0o600);
    assert_eq!(open_output(&p, false).unwrap_err().kind(), ErrorKind::AlreadyExists);
}

#[test]
fn overwrite_only_replaces_our_own_recordings() {
    let dir = scratch("over");
    // an MP4 of ours is replaced (truncated)
    let mp4 = dir.join("old.mp4");
    std::fs::write(&mp4, b"\0\0\0\x18ftypisom\0\0\0\0isomiso2").unwrap();
    let mut f = open_output(&mp4, true).unwrap();
    assert_eq!(std::fs::metadata(&mp4).unwrap().len(), 0);
    // the new recording starts at byte 0 (no hole left by the check that read the old header)
    std::io::Write::write_all(&mut f, b"new").unwrap();
    assert_eq!(std::fs::read(&mp4).unwrap(), b"new");
    // an empty file too
    let empty = dir.join("empty.mp4");
    std::fs::write(&empty, b"").unwrap();
    open_output(&empty, true).unwrap();
    // anything else is refused and left untouched, like a shell profile
    let rc = dir.join(".bashrc");
    std::fs::write(&rc, b"export PATH=$HOME/bin:$PATH\n").unwrap();
    assert_eq!(open_output(&rc, true).unwrap_err().kind(), ErrorKind::PermissionDenied);
    assert_eq!(std::fs::read(&rc).unwrap(), b"export PATH=$HOME/bin:$PATH\n");
}

#[test]
fn a_symlink_at_the_path_is_never_followed() {
    let dir = scratch("link");
    let victim = dir.join("victim.txt");
    std::fs::write(&victim, b"precious").unwrap();
    for (name, overwrite) in [("l1.mp4", false), ("l2.mp4", true)] {
        let link = dir.join(name);
        // as if planted between a check and the open: the open itself must refuse
        symlink(&victim, &link).unwrap();
        assert!(open_output(&link, overwrite).is_err(), "{name}");
        assert_eq!(std::fs::read(&victim).unwrap(), b"precious");
    }
    // nor a link to a recording of ours (it would pass the content check if it were followed)
    let own = dir.join("own.mp4");
    let own_bytes = b"\0\0\0\x18ftypisom\0\0\0\0isomiso2".to_vec();
    std::fs::write(&own, &own_bytes).unwrap();
    let to_own = dir.join("to-own.mp4");
    symlink(&own, &to_own).unwrap();
    assert!(open_output(&to_own, true).is_err());
    assert!(open_output(&to_own, false).is_err());
    assert_eq!(std::fs::read(&own).unwrap(), own_bytes, "our own recording is untouched");
    // a dangling link is not created through either
    let dangling = dir.join("dangling.mp4");
    symlink(dir.join("nowhere"), &dangling).unwrap();
    assert!(open_output(&dangling, false).is_err());
    assert!(!dir.join("nowhere").exists());
    // a hard link (a second name for someone's file) is refused too
    let hard = dir.join("hard.mp4");
    std::fs::write(dir.join("other.mp4"), b"").unwrap();
    std::fs::hard_link(dir.join("other.mp4"), &hard).unwrap();
    assert!(open_output(&hard, true).is_err());
}

#[test]
fn the_folder_must_be_a_real_folder_of_ours() {
    let dir = scratch("folder");
    let real = dir.join("real");
    std::fs::create_dir(&real).unwrap();
    let via_link = dir.join("link");
    symlink(&real, &via_link).unwrap();
    assert!(open_output(&via_link.join("a.mp4"), false).is_err(), "the folder itself is a link");
    // the root folder belongs to root (unless the tests run as root)
    // SAFETY: geteuid has no preconditions.
    if unsafe { libc::geteuid() } != 0 {
        assert_eq!(open_output(Path::new("/kalango-cast-test.mp4"), false).unwrap_err().kind(), ErrorKind::PermissionDenied);
    }
    assert!(open_output(Path::new("relative.mp4"), false).is_err());
    // a folder of someone else (root's /usr) is refused with the reason, and nothing is created there
    // SAFETY: geteuid has no preconditions.
    if unsafe { libc::geteuid() } != 0 {
        let e = open_output(Path::new("/usr/kalango-cast-test.mp4"), false).unwrap_err();
        assert_eq!(e.kind(), ErrorKind::PermissionDenied);
        let why = cast_core::trf("the folder {path} is not yours: record into a folder you own (for example ~/Videos)", &[("path", "/usr".into())]);
        assert_eq!(e.to_string(), why);
        assert!(!Path::new("/usr/kalango-cast-test.mp4").exists());
    }
}

#[test]
fn an_empty_output_is_removed_by_identity_not_by_name() {
    let dir = scratch("identity");
    let p = dir.join("a.mp4");
    // ours and empty: removed
    let f = open_output(&p, false).unwrap();
    assert!(remove_if_ours_and_empty(&f, &p));
    assert!(!p.exists());
    // the name was taken by someone else's file meanwhile (ours was unlinked): theirs stays
    let f = open_output(&p, false).unwrap();
    std::fs::remove_file(&p).unwrap();
    std::fs::write(&p, b"").unwrap();
    assert!(!remove_if_ours_and_empty(&f, &p), "a different empty file at the same name is not ours");
    assert!(p.exists());
    // a link at the name is never followed
    let f = open_output(&dir.join("b.mp4"), false).unwrap();
    std::fs::remove_file(dir.join("b.mp4")).unwrap();
    symlink(&p, dir.join("b.mp4")).unwrap();
    assert!(!remove_if_ours_and_empty(&f, &dir.join("b.mp4")));
    assert!(p.exists());
    // a file with content (an overwritten recording that got data) is kept
    let q = dir.join("c.mp4");
    let mut f = open_output(&q, false).unwrap();
    std::io::Write::write_all(&mut f, b"data").unwrap();
    assert!(!remove_if_ours_and_empty(&f, &q));
    assert!(q.exists());
}

/// Replacing a recording: the old file stays as it was until the new one is put in its place (one rename), and only a
/// recording of ours is ever replaced.
#[test]
fn a_replacement_keeps_the_old_recording_until_it_takes_its_place() {
    let dir = scratch("replacement");
    let old = dir.join("old.mp4");
    let old_bytes = b"\0\0\0\x18ftypisom\0\0\0\0isomiso2old".to_vec();
    std::fs::write(&old, &old_bytes).unwrap();
    let (mut f, tmp) = cast_mux::open_replacement(&old).unwrap();
    assert_eq!(tmp.parent(), old.parent(), "next to it (the rename stays in one folder)");
    assert!(tmp.file_name().unwrap().to_string_lossy().starts_with('.'), "hidden while it is not in place");
    std::io::Write::write_all(&mut f, b"new").unwrap();
    assert_eq!(std::fs::read(&old).unwrap(), old_bytes, "untouched until the commit");
    assert_eq!(std::fs::metadata(&tmp).unwrap().permissions().mode() & 0o777, 0o600);
    cast_mux::commit_replacement(&tmp, &old).unwrap();
    assert_eq!(std::fs::read(&old).unwrap(), b"new");
    assert!(!tmp.exists());

    // not a recording of ours: refused before anything is created
    let notes = dir.join("notes.mp4");
    std::fs::write(&notes, b"#!/bin/sh\necho hi\n").unwrap();
    assert_eq!(cast_mux::open_replacement(&notes).unwrap_err().kind(), ErrorKind::PermissionDenied);
    let target = dir.join("target.mp4");
    std::fs::write(&target, b"\0\0\0\x18ftypisom").unwrap();
    let link = dir.join("link.mp4");
    symlink(&target, &link).unwrap();
    assert!(cast_mux::open_replacement(&link).is_err(), "a link is never followed");
    // the old file became something else meanwhile: the replacement does not go over it
    let (_f, tmp2) = cast_mux::open_replacement(&target).unwrap();
    std::fs::write(&target, b"not a recording any more").unwrap();
    assert!(cast_mux::commit_replacement(&tmp2, &target).is_err());
    assert_eq!(std::fs::read(&target).unwrap(), b"not a recording any more");
    assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 5, "old, notes, target, link and the replacement that was not put in place");
    let _ = std::fs::remove_dir_all(&dir);
}

/// With a video track but no frame for a while (a still screen, an encoder that lost them), the sound goes to disk on
/// time anyway (a crash never loses it), and those fragments do not count as having a picture.
#[test]
fn sound_without_frames_reaches_the_disk_on_time() {
    let dir = test_root().join("cast-sound-no-frames");
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("s.mp4");
    let video = cast_mux::VideoTrack {
        codec: cast_core::VideoCodec::H264,
        width: 1280,
        height: 720,
        config: cast_mux::avc::avcc(&[
            0, 0, 0, 1, 0x67, 0x64, 0x00, 0x28, 0xac, 0xd9, 0x40, 0x78, 0x02, 0x27, 0xe5, 0x84, 0, 0, 0, 1, 0x68, 0xeb, 0xe3, 0xcb, 0x22, 0xc0,
        ])
        .unwrap(),
    };
    let audio = vec![cast_mux::AudioTrack { channels: 2, pre_skip: 312, input_sample_rate: 48_000, name: "Microphone".into() }];
    let config = cast_mux::Config { video: Some(video), audio, fragment_ns: 2_000_000_000, sync: true };
    let mut w = cast_mux::Writer::create(&path, &config, false).unwrap();
    for i in 0..400u64 {
        w.write_audio(0, &[0xfc, 0xff, 0xfe], i * 20_000_000, 960).unwrap();
    }
    // not finished (as after a crash): the sound of the first seconds is on disk (every 2 s; published off the writer's
    // thread a moment after it is written)
    let on_disk = || cast_mux::inspect::inspect_file(&path).unwrap().audio().next().map(|a| a.samples).unwrap_or(0);
    // (the disk decides how long publishing takes: a busy one is given time, never a reason to fail)
    let until = std::time::Instant::now() + std::time::Duration::from_secs(120);
    while on_disk() < 300 && std::time::Instant::now() < until {
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
    assert!(on_disk() >= 300, "{}", on_disk());
    assert!(w.fragments() > 0);
    assert_eq!(w.video_fragments(), 0, "no picture yet");
    let mut sample = Vec::new();
    for k in 0..120u64 {
        let au = [&[0u8, 0, 0, 1, if k % 30 == 0 { 0x65 } else { 0x41 }][..], &[7u8; 100][..]].concat();
        cast_mux::avc::annexb_to_sample(cast_core::VideoCodec::H264, &au, &mut sample);
        w.write_video(&sample, 8_000_000_000 + k * 33_000_000, k % 30 == 0).unwrap();
    }
    assert!(w.wait_published(std::time::Duration::from_secs(120)));
    assert!(w.video_fragments() > 0, "now one holds a picture");
    w.finish().unwrap();
    let _ = std::fs::remove_dir_all(&dir);
}

/// A start that recorded nothing leaves no file with only our header; a file with something in it is never removed.
#[test]
fn an_unrecorded_file_goes_and_a_recorded_one_stays() {
    let dir = test_root().join("cast-unrecorded");
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let audio = vec![cast_mux::AudioTrack { channels: 2, pre_skip: 312, input_sample_rate: 48_000, name: "Microphone".into() }];
    let config = cast_mux::Config { video: None, audio, fragment_ns: 2_000_000_000, sync: true };
    let empty = dir.join("empty.mp4");
    let f = cast_mux::open_output(&empty, false).unwrap();
    let ours = f.try_clone().unwrap();
    cast_mux::Writer::from_file(f, &config).unwrap();
    assert!(std::fs::metadata(&empty).unwrap().len() > 0, "our header is in it");
    assert!(cast_mux::remove_if_ours_and_unrecorded(&ours, &empty));
    assert!(!empty.exists());
    let full = dir.join("full.mp4");
    let f = cast_mux::open_output(&full, false).unwrap();
    let ours = f.try_clone().unwrap();
    let mut w = cast_mux::Writer::from_file(f, &config).unwrap();
    for i in 0..10u64 {
        w.write_audio(0, &[0xfc, 0xff, 0xfe], i * 20_000_000, 960).unwrap();
    }
    w.finish().unwrap();
    assert!(!cast_mux::remove_if_ours_and_unrecorded(&ours, &full), "something was recorded");
    assert!(full.exists());
    let _ = std::fs::remove_dir_all(&dir);
}

/// Some frames, then the screen stops (no frame for a minute): the sound still reaches the disk on time.
#[test]
fn sound_after_some_frames_and_a_still_screen_reaches_the_disk() {
    let dir = test_root().join("cast-still-screen");
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("s.mp4");
    let video = cast_mux::VideoTrack {
        codec: cast_core::VideoCodec::H264,
        width: 1280,
        height: 720,
        config: cast_mux::avc::avcc(&[
            0, 0, 0, 1, 0x67, 0x64, 0x00, 0x28, 0xac, 0xd9, 0x40, 0x78, 0x02, 0x27, 0xe5, 0x84, 0, 0, 0, 1, 0x68, 0xeb, 0xe3, 0xcb, 0x22, 0xc0,
        ])
        .unwrap(),
    };
    let audio = vec![cast_mux::AudioTrack { channels: 2, pre_skip: 312, input_sample_rate: 48_000, name: "Microphone".into() }];
    let config = cast_mux::Config { video: Some(video), audio, fragment_ns: 2_000_000_000, sync: true };
    let mut w = cast_mux::Writer::create(&path, &config, false).unwrap();
    let mut sample = Vec::new();
    for k in 0..10u64 {
        let au = [&[0u8, 0, 0, 1, if k == 0 { 0x65 } else { 0x41 }][..], &[7u8; 100][..]].concat();
        cast_mux::avc::annexb_to_sample(cast_core::VideoCodec::H264, &au, &mut sample);
        w.write_video(&sample, k * 33_000_000, k == 0).unwrap();
    }
    for i in 0..3000u64 {
        w.write_audio(0, &[0xfc; 320], i * 20_000_000, 960).unwrap();
    }
    let i = cast_mux::inspect::inspect_file(&path).unwrap();
    assert!(i.audio().next().map(|a| a.samples).unwrap_or(0) >= 2500, "on disk: {:?}", i.audio().next().map(|a| a.samples));
    w.finish().unwrap();
    let _ = std::fs::remove_dir_all(&dir);
}

/// A torn first fragment (what a full disk leaves: data written, the index not published) is not removed as
/// "unrecorded": a recovery can read it. A link at the name is never removed either.
#[test]
fn a_torn_fragment_or_a_link_is_not_removed() {
    use std::io::Write;
    let dir = test_root().join("cast-torn-unrecorded");
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let audio = vec![cast_mux::AudioTrack { channels: 2, pre_skip: 312, input_sample_rate: 48_000, name: "Microphone".into() }];
    let config = cast_mux::Config { video: None, audio, fragment_ns: 2_000_000_000, sync: true };
    let torn = dir.join("torn.mp4");
    let f = cast_mux::open_output(&torn, false).unwrap();
    let ours = f.try_clone().unwrap();
    cast_mux::Writer::from_file(f, &config).unwrap();
    let mut a = std::fs::OpenOptions::new().append(true).open(&torn).unwrap();
    a.write_all(&[0, 0, 0x10, 0, b'f', b'r', b'e', b'e', 1, 2, 3, 4]).unwrap();
    assert!(!cast_mux::remove_if_ours_and_unrecorded(&ours, &torn), "a torn fragment is kept");
    assert!(torn.exists());
    let empty = dir.join("empty.mp4");
    let f = cast_mux::open_output(&empty, false).unwrap();
    let ours = f.try_clone().unwrap();
    cast_mux::Writer::from_file(f, &config).unwrap();
    let link = dir.join("link.mp4");
    std::os::unix::fs::symlink(&empty, &link).unwrap();
    assert!(!cast_mux::remove_if_ours_and_unrecorded(&ours, &link), "never a link");
    assert!(empty.exists());
    let other = dir.join("other.mp4");
    std::fs::copy(&empty, &other).unwrap();
    assert!(!cast_mux::remove_if_ours_and_unrecorded(&ours, &other), "never another file");
    let _ = std::fs::remove_dir_all(&dir);
}

/// A slide (a keyframe), then a still screen with speech: the picture reaches the disk with the sound (a crash keeps
/// it); the frames after it start again at their own time; a fragment that starts between keyframes is no place to seek.
#[test]
fn a_still_screen_keeps_its_picture_on_disk() {
    let dir = test_root().join("cast-still-picture");
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("p.mp4");
    let video = cast_mux::VideoTrack {
        codec: cast_core::VideoCodec::H264,
        width: 1280,
        height: 720,
        config: cast_mux::avc::avcc(&[
            0, 0, 0, 1, 0x67, 0x64, 0x00, 0x28, 0xac, 0xd9, 0x40, 0x78, 0x02, 0x27, 0xe5, 0x84, 0, 0, 0, 1, 0x68, 0xeb, 0xe3, 0xcb, 0x22, 0xc0,
        ])
        .unwrap(),
    };
    let audio = vec![cast_mux::AudioTrack { channels: 2, pre_skip: 312, input_sample_rate: 48_000, name: "Microphone".into() }];
    let config = cast_mux::Config { video: Some(video), audio, fragment_ns: 2_000_000_000, sync: true };
    let mut w = cast_mux::Writer::create(&path, &config, false).unwrap();
    let mut sample = Vec::new();
    let mut frame = |w: &mut cast_mux::Writer, ms: u64, key: bool| {
        let au = [&[0u8, 0, 0, 1, if key { 0x65 } else { 0x41 }][..], &[9u8; 100][..]].concat();
        cast_mux::avc::annexb_to_sample(cast_core::VideoCodec::H264, &au, &mut sample);
        w.write_video(&sample, ms * 1_000_000, key).unwrap();
    };
    let sound = |w: &mut cast_mux::Writer, from_ms: u64, to_ms: u64| {
        for t in (from_ms..to_ms).step_by(20) {
            w.write_audio(0, &[0xfc; 40], t * 1_000_000, 960).unwrap();
        }
    };
    // the slide and a few frames, then 8 s of speech over the still screen
    frame(&mut w, 0, true);
    for k in 1..5 {
        frame(&mut w, k * 33, false);
    }
    sound(&mut w, 0, 8000);
    let i = cast_mux::inspect::inspect_file(&path).unwrap();
    assert_eq!(i.video().map(|v| v.samples), Some(5), "the picture on screen is on disk too");
    // a few more frames (no keyframe), and more speech: a fragment that starts between keyframes
    for k in 0..5 {
        frame(&mut w, 8000 + k * 33, false);
    }
    sound(&mut w, 8000, 16000);
    let i = cast_mux::inspect::inspect_file(&path).unwrap();
    assert_eq!(i.video().map(|v| v.samples), Some(10));
    assert_eq!(i.keyframes.len(), 1, "only the fragment that starts on a keyframe is a place to seek: {:?}", i.keyframes);
    w.finish().unwrap();
    let i = cast_mux::inspect::inspect_file(&path).unwrap();
    assert_eq!(i.video().map(|v| v.samples), Some(10));
    let _ = std::fs::remove_dir_all(&dir);
}

/// Right after a still screen's frame went early: a keyframe that took long to encode (stamped before where the early
/// frame was made to end) is kept, never dropped; one stamped shortly before the sound's end keeps its own time; and the
/// last frame of the file keeps a frame's duration, not the still period's.
#[test]
fn frames_after_a_still_screen_are_kept_with_their_times() {
    let dir = test_root().join("cast-late-frame");
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let video = cast_mux::VideoTrack {
        codec: cast_core::VideoCodec::H264,
        width: 1280,
        height: 720,
        config: cast_mux::avc::avcc(&[
            0, 0, 0, 1, 0x67, 0x64, 0x00, 0x28, 0xac, 0xd9, 0x40, 0x78, 0x02, 0x27, 0xe5, 0x84, 0, 0, 0, 1, 0x68, 0xeb, 0xe3, 0xcb, 0x22, 0xc0,
        ])
        .unwrap(),
    };
    let audio = vec![cast_mux::AudioTrack { channels: 2, pre_skip: 312, input_sample_rate: 48_000, name: "Microphone".into() }];
    let config = cast_mux::Config { video: Some(video), audio, fragment_ns: 2_000_000_000, sync: true };
    let mut sample = Vec::new();
    let mut frame = |w: &mut cast_mux::Writer, ms: u64, key: bool| {
        let au = [&[0u8, 0, 0, 1, if key { 0x65 } else { 0x41 }][..], &[9u8; 100][..]].concat();
        cast_mux::avc::annexb_to_sample(cast_core::VideoCodec::H264, &au, &mut sample);
        w.write_video(&sample, ms * 1_000_000, key).unwrap();
    };
    let sound = |w: &mut cast_mux::Writer, from_ms: u64, to_ms: u64| {
        for t in (from_ms..to_ms).step_by(20) {
            w.write_audio(0, &[0xfc; 40], t * 1_000_000, 960).unwrap();
        }
    };
    // a slide, a still screen of 6 s (the cut), then a keyframe stamped 300 ms before the sound's end
    let path = dir.join("late.mp4");
    let mut w = cast_mux::Writer::create(&path, &config, false).unwrap();
    frame(&mut w, 0, true);
    frame(&mut w, 33, false);
    sound(&mut w, 0, 6000);
    frame(&mut w, 5700, true);
    frame(&mut w, 5733, false);
    w.finish().unwrap();
    let i = cast_mux::inspect::inspect_file(&path).unwrap();
    assert_eq!(i.video().map(|v| v.samples), Some(4), "the late keyframe and the frame after it are kept");
    assert_eq!(i.video().map(|v| v.sync_samples), Some(2), "it is still a keyframe");
    // a keyframe stamped 150 ms before the sound's end and the frame after it: both kept at their own times (with a
    // smaller margin the first would be moved and the second dropped)
    let path = dir.join("margin150.mp4");
    let mut w = cast_mux::Writer::create(&path, &config, false).unwrap();
    frame(&mut w, 0, true);
    sound(&mut w, 0, 6000);
    frame(&mut w, 5850, true);
    frame(&mut w, 5883, false);
    w.finish().unwrap();
    let v = cast_mux::inspect::inspect_file(&path).unwrap();
    assert_eq!(v.video().map(|v| v.samples), Some(3), "the still frame and both after it");
    let end = v.video().map(|v| v.end_s()).unwrap_or(0.0);
    assert!((end - 5.916).abs() < 0.005, "at their own times, the last a frame long: video ends at {end}");
    // a frame stamped 100 ms before the sound's end keeps its own time
    let path = dir.join("margin.mp4");
    let mut w = cast_mux::Writer::create(&path, &config, false).unwrap();
    frame(&mut w, 0, true);
    sound(&mut w, 0, 6000);
    frame(&mut w, 5880, true);
    frame(&mut w, 5913, false);
    w.finish().unwrap();
    let v = cast_mux::inspect::inspect_file(&path).unwrap();
    let end = v.video().map(|v| v.end_s()).unwrap_or(0.0);
    assert!((end - 5.946).abs() < 0.03, "video ends at {end}");
    // a still screen, then one frame at 9 s and the end: the last frame lasts a frame, not the still period
    let path = dir.join("last.mp4");
    let mut w = cast_mux::Writer::create(&path, &config, false).unwrap();
    frame(&mut w, 0, true);
    frame(&mut w, 33, false);
    sound(&mut w, 0, 6000);
    frame(&mut w, 9000, true);
    w.finish().unwrap();
    let end = cast_mux::inspect::inspect_file(&path).unwrap().video().map(|v| v.end_s()).unwrap_or(0.0);
    assert!(end < 9.2, "the video ends at {end}, not seconds later");
    let _ = std::fs::remove_dir_all(&dir);
}

/// The picture on screen when the recording stopped lasts until the stop: a still screen at the end is not cut short (no
/// sound: the frame still held; with sound: a keyframe that went to disk early is shown again until the stop). What a
/// cancelled start created is removed only while it is still ours.
#[test]
fn the_last_picture_lasts_until_the_stop() {
    let dir = test_root().join("cast-end-at");
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let video = cast_mux::VideoTrack {
        codec: cast_core::VideoCodec::H264,
        width: 1280,
        height: 720,
        config: cast_mux::avc::avcc(&[
            0, 0, 0, 1, 0x67, 0x64, 0x00, 0x28, 0xac, 0xd9, 0x40, 0x78, 0x02, 0x27, 0xe5, 0x84, 0, 0, 0, 1, 0x68, 0xeb, 0xe3, 0xcb, 0x22, 0xc0,
        ])
        .unwrap(),
    };
    let audio = vec![cast_mux::AudioTrack { channels: 2, pre_skip: 312, input_sample_rate: 48_000, name: "Microphone".into() }];
    let mut sample = Vec::new();
    let mut frame = |w: &mut cast_mux::Writer, ms: u64, key: bool| {
        let au = [&[0u8, 0, 0, 1, if key { 0x65 } else { 0x41 }][..], &[9u8; 100][..]].concat();
        cast_mux::avc::annexb_to_sample(cast_core::VideoCodec::H264, &au, &mut sample);
        w.write_video(&sample, ms * 1_000_000, key).unwrap();
    };
    let end = |p: &std::path::Path| cast_mux::inspect::inspect_file(p).unwrap().video().map(|v| v.end_s()).unwrap_or(0.0);
    // no sound: two frames, then nothing until the stop at 3.5 s
    let config = cast_mux::Config { video: Some(video.clone()), audio: vec![], fragment_ns: 2_000_000_000, sync: true };
    let path = dir.join("still.mp4");
    let mut w = cast_mux::Writer::create(&path, &config, false).unwrap();
    frame(&mut w, 0, true);
    frame(&mut w, 33, false);
    w.end_at(3_500_000_000);
    w.finish().unwrap();
    assert!((end(&path) - 3.5).abs() < 0.01, "the picture lasts until the stop: {}", end(&path));
    // without the stop's time, a frame long as before
    let path = dir.join("unknown.mp4");
    let mut w = cast_mux::Writer::create(&path, &config, false).unwrap();
    frame(&mut w, 0, true);
    frame(&mut w, 33, false);
    w.finish().unwrap();
    assert!(end(&path) < 0.1);
    // with sound: the slide (a keyframe) went to disk early with it; the stop at 9.5 s
    let config = cast_mux::Config { video: Some(video), audio, fragment_ns: 2_000_000_000, sync: true };
    let path = dir.join("still-sound.mp4");
    let mut w = cast_mux::Writer::create(&path, &config, false).unwrap();
    frame(&mut w, 0, true);
    for t in (0..9500).step_by(20) {
        w.write_audio(0, &[0xfc; 40], t * 1_000_000, 960).unwrap();
    }
    w.end_at(9_500_000_000);
    w.finish().unwrap();
    assert!((end(&path) - 9.5).abs() < 0.01, "the picture lasts until the stop: {}", end(&path));
    // the picture that went early is not a keyframe: never repeated (a P-frame decoded twice would break the picture);
    // its own length on disk lasts until the stop
    let path = dir.join("still-sound-p.mp4");
    let mut w = cast_mux::Writer::create(&path, &config, false).unwrap();
    frame(&mut w, 0, true);
    frame(&mut w, 33, false);
    for t in (0..9500).step_by(20) {
        w.write_audio(0, &[0xfc; 40], t * 1_000_000, 960).unwrap();
    }
    w.end_at(9_500_000_000);
    w.finish().unwrap();
    let v = cast_mux::inspect::inspect_file(&path).unwrap();
    assert_eq!(v.video().map(|v| v.samples), Some(2), "no repeated P-frame");
    assert!((end(&path) - 9.5).abs() < 0.01, "{}", end(&path));
    // what a cancelled start created goes, only while it is ours
    let mine = dir.join("mine.mp4");
    let f = cast_mux::open_output(&mine, false).unwrap();
    assert!(cast_mux::remove_if_ours(&f, &mine));
    assert!(!mine.exists());
    std::fs::write(&mine, b"someone else's").unwrap();
    assert!(!cast_mux::remove_if_ours(&f, &mine), "another file at that name is not touched");
    let _ = std::fs::remove_dir_all(&dir);
}

/// A sound packet whose time is already covered (sent again) is left out: what comes after stays at its time, and the
/// sound never runs ahead of the picture (round 32).
#[test]
fn sound_keeps_its_time_when_a_packet_repeats() {
    let dir = scratch("repeat");
    let path = dir.join("a.mp4");
    let audio = vec![cast_mux::AudioTrack { channels: 2, pre_skip: 312, input_sample_rate: 48_000, name: "Som".into() }];
    let config = cast_mux::Config { video: None, audio, fragment_ns: 2_000_000_000, sync: false };
    let mut w = Writer::create(&path, &config, false).unwrap();
    for (ms, b) in [(0u64, 1u8), (20, 2), (40, 3), (20, 9), (60, 4)] {
        w.write_audio(0, &[0xfc, 0xff, 0xfe, b], ms * 1_000_000, 960).unwrap();
    }
    w.finish().unwrap();
    let i = cast_mux::inspect::inspect_file(&path).unwrap();
    let sound = i.audio().next().unwrap();
    assert_eq!(sound.samples, 4, "the repeated one left out");
    assert_eq!(sound.end_ticks, 4 * 960, "the last at 60 ms, ending at 80 ms");
    let data = std::fs::read(&path).unwrap();
    assert!(!data.windows(4).any(|w| w == [0xfc, 0xff, 0xfe, 9]), "the repeated packet is not in the file");
}

/// A repeat of the last packet (the one that ends where the track ends) is left out too, mid-recording and as the very
/// last packet: written, it would go after it and push the next one 20 ms late, or be dropped in its place (round 33:
/// the `<=` made `<` survived, the test repeated only an earlier packet).
#[test]
fn sound_keeps_its_time_when_the_last_packet_repeats() {
    let dir = scratch("repeat-last");
    for (name, packets, kept) in [
        ("mid", &[(0u64, 1u8), (20, 2), (40, 3), (40, 9), (60, 4)][..], &[1u8, 2, 3, 4][..]),
        ("end", &[(0, 1), (20, 2), (40, 3), (40, 9)][..], &[1, 2, 3][..]),
        ("twice", &[(0, 1), (0, 9), (20, 2), (20, 9), (40, 3)][..], &[1, 2, 3][..]),
    ] {
        let path = dir.join(format!("{name}.mp4"));
        let audio = vec![cast_mux::AudioTrack { channels: 2, pre_skip: 312, input_sample_rate: 48_000, name: "Som".into() }];
        let config = cast_mux::Config { video: None, audio, fragment_ns: 2_000_000_000, sync: false };
        let mut w = Writer::create(&path, &config, true).unwrap();
        for (ms, b) in packets {
            w.write_audio(0, &[0xfc, 0xff, 0xfe, *b], ms * 1_000_000, 960).unwrap();
        }
        w.finish().unwrap();
        let sound = cast_mux::inspect::inspect_file(&path).unwrap().audio().next().unwrap().clone();
        assert_eq!(sound.samples, kept.len() as u64, "{name}: the repeats left out");
        assert_eq!(sound.end_ticks, 960 * kept.len() as u64, "{name}: each at its own time");
        let data = std::fs::read(&path).unwrap();
        let found: Vec<u8> = data.windows(4).filter(|w| w[..3] == [0xfc, 0xff, 0xfe]).map(|w| w[3]).collect();
        assert_eq!(found, kept, "{name}: the packets in the file, in order");
    }
}

/// A slow source whose keyframes do not come (an encoder's keyframes by count): between two of its frames, the time going
/// on cuts the fragment once a fragment and a quarter waits (docs/GRAVADOR-TEMPO.md, item 4), not only the next frame.
#[test]
fn a_slow_source_is_cut_by_the_time_between_its_frames() {
    let dir = scratch("slow-cut");
    let path = dir.join("a.mp4");
    let mut w = Writer::create(&path, &config(2_000_000_000), false).unwrap();
    for (ms, key) in [(0u64, true), (900, false), (1_800, false)] {
        w.write_video(&[(ms / 100) as u8 + 1; 100], ms * 1_000_000, key).unwrap();
    }
    // 2.6 s: 2.6 s wait since the fragment's start, the picture on screen only 0.8 s
    w.tick(2_600_000_000).unwrap();
    let data = std::fs::read(&path).unwrap();
    assert_eq!(top_boxes(&data).iter().filter(|b| &b.0 == b"moof").count(), 1, "cut by the time, before the next frame");
}

/// The picture's size and the sound's channels read back as written (the project files for other editors need them):
/// from `tkhd`, and from the sample entry when `tkhd` says 0 (another writer's file).
#[test]
fn the_picture_size_and_the_sound_channels_read_back() {
    let path = scratch("size").join("a.mp4");
    let mut config = config(1_000_000_000);
    config.video = config.video.map(|v| VideoTrack { width: 1366, height: 768, ..v });
    config.audio = vec![
        cast_mux::AudioTrack { channels: 2, pre_skip: 312, input_sample_rate: 48_000, name: "Desktop".into() },
        cast_mux::AudioTrack { channels: 1, pre_skip: 312, input_sample_rate: 48_000, name: "Microphone".into() },
    ];
    let mut w = Writer::create(&path, &config, false).unwrap();
    for i in 0..30u64 {
        w.write_video(&[(i + 1) as u8; 100], i * 1_000_000_000 / 30, i == 0).unwrap();
        for a in 0..2 {
            w.write_audio(a, &[0xfc, 0xff, 0xfe, 1], i * 1_000_000_000 / 30, 960).unwrap();
        }
    }
    w.finish().unwrap();
    let i = cast_mux::inspect::inspect_file(&path).unwrap();
    let v = i.video().unwrap();
    assert_eq!((v.width, v.height, v.channels), (1366, 768, 0));
    let sound: Vec<(String, u16, u32)> = i.audio().map(|t| (t.name.clone(), t.channels, t.width)).collect();
    assert_eq!(sound, [("Desktop".to_string(), 2, 0), ("Microphone".to_string(), 1, 0)]);

    // tkhd's width and height zeroed (the 16.16 fields right after its matrix): the sample entry's size is read
    let mut data = std::fs::read(&path).unwrap();
    let tkhd = data.windows(4).position(|w| w == b"tkhd").unwrap() - 4;
    assert_eq!(data[tkhd + 8], 1, "version 1");
    let at = tkhd + 8 + 88;
    assert_eq!(u32::from_be_bytes(data[at..at + 4].try_into().unwrap()), 1366 << 16);
    data[at..at + 8].fill(0);
    let v = cast_mux::inspect::inspect(&data).video().cloned().unwrap();
    assert_eq!((v.width, v.height), (1366, 768));
}

/// A screen that stood still for a second before frames came at 30 a second: the usual frame interval says 33 ms, the
/// average (25 frames a second) would not.
#[test]
fn the_usual_frame_interval_reads_back() {
    let path = scratch("interval").join("a.mp4");
    let mut w = Writer::create(&path, &config(1_000_000_000), false).unwrap();
    w.write_video(&[1; 100], 0, true).unwrap();
    for i in 0..150u64 {
        w.write_video(&[(i % 250) as u8 + 2; 100], 1_000_000_000 + i * 1_000_000_000 / 30, i % 30 == 0).unwrap();
    }
    w.finish().unwrap();
    let i = cast_mux::inspect::inspect_file(&path).unwrap();
    let v = i.video().unwrap();
    assert!(v.samples as f64 / v.duration_s() < 27.0, "the average is far from 30: {}", v.samples as f64 / v.duration_s());
    assert_eq!(v.usual_frame_ms(), Some(33), "{:?}", v.frame_ms);
    assert_eq!(v.frame_ms.get(&1000), Some(&1), "the still second, once");
    assert!(i.audio().all(|t| t.frame_ms.is_empty()));
}
