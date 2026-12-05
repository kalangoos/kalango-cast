//! A slow disk (each fdatasync 600 ms longer) never holds the writer back: its fragments are published (data synced,
//! index made `moof`) on a thread of its own, in order (round 31: a mux with two ISO files waited six syncs a
//! fragment and dropped half its frames). Alone in its own test binary: the delay is the process's.

use std::time::{Duration, Instant};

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

#[test]
fn a_slow_disk_never_holds_the_writer_back() {
    cast_mux::SYNC_DELAY_MS.store(600, std::sync::atomic::Ordering::Relaxed);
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
    // (the header too is synced off the writer's thread: three files at a recording's start held the mux for seconds)
    let t = Instant::now();
    let mut w = Writer::create(&path, &config, true).unwrap();
    assert!(t.elapsed() < Duration::from_millis(300), "the new file waited {:?}", t.elapsed());
    let mut sample = Vec::new();
    let start = Instant::now();
    let mut worst = Duration::ZERO;
    let mut published_late = false;
    // 3 s at 30 fps with sound, in real time: a fragment every second, each published 0.6 s later (a write that waits for
    // a sync waits that long; the disk's own hiccups are shorter)
    for k in 0..90u64 {
        let pts = k * 1_000_000_000 / 30;
        while start.elapsed() < Duration::from_nanos(pts) {
            std::thread::sleep(Duration::from_millis(1));
        }
        let key = k % 30 == 0;
        let mut au = vec![0, 0, 0, 1, if key { 0x65 } else { 0x41 }];
        au.extend([7u8; 50]);
        avc::annexb_to_sample(VideoCodec::H264, &au, &mut sample);
        let fragments = w.fragments();
        let t = Instant::now();
        w.write_video(&sample, pts, key).unwrap();
        for a in 0..2u64 {
            let at = pts + a * 16_666_666;
            if at / 20_000_000 != (at + 16_666_666) / 20_000_000 {
                w.write_audio(0, &[0xfc, 0xff, 0xfe, 1], at / 20_000_000 * 20_000_000, 960).unwrap();
            }
        }
        worst = worst.max(t.elapsed());
        // (a fragment written is not counted until it is published)
        published_late |= key && k > 0 && w.fragments() == fragments;
    }
    assert!(worst < Duration::from_millis(300), "a write waited {worst:?}");
    assert!(published_late, "fragments are published after they are written");
    let summary = w.finish().unwrap();
    // all of it published, in order: no index left `free`, every fragment read
    let i = cast_mux::inspect::inspect_file(&path).unwrap();
    assert_eq!(i.fragments, summary.fragments, "{i:?}");
    assert!((i.duration_s() - 3.0).abs() < 0.1, "{}", i.duration_s());
    let data = std::fs::read(&path).unwrap();
    assert!(!data.windows(4).any(|w| w == b"free"), "an index left unpublished");
    let _ = std::fs::remove_dir_all(&d);
}
