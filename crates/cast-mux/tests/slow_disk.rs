//! A slow disk never holds the writer back: its fragments are published (data synced, index made `moof`) on a thread
//! of its own, in order (round 31: a mux with two ISO files waited six syncs a fragment and dropped half its frames).
//! Alone in its own test binary: the held disk is the process's.

use std::time::Duration;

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

/// Every sync held (a disk that finishes nothing): the new file and the writes of two fragments all come back, and
/// nothing is published meanwhile, so none of them waited for a sync. By what happened, never by the clock (round 37:
/// a bound of 300 ms on each write failed 4 times in 50 on a loaded machine). The disk back, all of it is published, in
/// order.
#[test]
fn a_slow_disk_never_holds_the_writer_back() {
    use std::sync::atomic::Ordering;
    use std::sync::mpsc;
    let d = test_root().join("cast-mux-slow-disk");
    let _ = std::fs::remove_dir_all(&d);
    std::fs::create_dir_all(&d).unwrap();
    let path = d.join("slow.mp4");
    let config = Config {
        video: Some(VideoTrack { codec: VideoCodec::H264, width: 640, height: 360, config: avc::avcc(PARAMS).unwrap() }),
        audio: vec![AudioTrack { channels: 2, pre_skip: 312, input_sample_rate: 48_000, name: "Som".into() }],
        fragment_ns: 1_000_000_000,
        sync: true,
    };
    // (an answer that never comes is a write that waited for a sync: the bound only keeps a broken writer from
    // hanging the tests, it measures nothing)
    let never = Duration::from_secs(120);
    let frame = |w: &mut Writer, k: u64| {
        let pts = k * 1_000_000_000 / 30;
        let key = k % 30 == 0;
        let mut au = vec![0, 0, 0, 1, if key { 0x65 } else { 0x41 }];
        au.extend([7u8; 50]);
        let mut sample = Vec::new();
        avc::annexb_to_sample(VideoCodec::H264, &au, &mut sample);
        w.write_video(&sample, pts, key).unwrap();
        for a in 0..2u64 {
            let at = pts + a * 16_666_666;
            if at / 20_000_000 != (at + 16_666_666) / 20_000_000 {
                w.write_audio(0, &[0xfc, 0xff, 0xfe, 1], at / 20_000_000 * 20_000_000, 960).unwrap();
            }
        }
    };
    cast_mux::SYNC_HELD.store(true, Ordering::Release);
    // the new file: its header is synced off the writer's thread (three files at a recording's start held the mux for
    // seconds)
    let (tx, rx) = mpsc::channel();
    let (p2, c2) = (path.clone(), config.clone());
    std::thread::spawn(move || tx.send(Writer::create(&p2, &c2, true).unwrap()).unwrap());
    let mut w = rx.recv_timeout(never).expect("the new file waited for its header's sync");
    // two fragments' worth (each sealed by the next keyframe), handed to the publisher while it can sync nothing
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || {
        for k in 0..=60u64 {
            frame(&mut w, k);
        }
        tx.send(w).unwrap();
    });
    let mut w = rx.recv_timeout(never).expect("a write waited for a sync");
    assert_eq!(w.fragments(), 0, "nothing published while every sync is held: so nothing waited for one");
    // the disk back: the rest, then all of it published, in order
    cast_mux::SYNC_HELD.store(false, Ordering::Release);
    for k in 61..90u64 {
        frame(&mut w, k);
    }
    let summary = w.finish().unwrap();
    // all of it published, in order: no index left `free`, every fragment read
    let i = cast_mux::inspect::inspect_file(&path).unwrap();
    assert_eq!(i.fragments, summary.fragments, "{i:?}");
    assert!((i.duration_s() - 3.0).abs() < 0.1, "{}", i.duration_s());
    let data = std::fs::read(&path).unwrap();
    assert!(!data.windows(4).any(|w| w == b"free"), "an index left unpublished");
    let _ = std::fs::remove_dir_all(&d);
}
