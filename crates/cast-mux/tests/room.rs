//! A torn tail the disk cannot hold is never cut (round 27): the recovery refuses before writing anything. Alone in its
//! own test binary: it sets the room the recovery leaves on the disk for the whole process.

use cast_core::VideoCodec;
use cast_mux::{avc, Config, VideoTrack, Writer};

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
fn a_tail_the_disk_cannot_hold_is_never_cut() {
    let dir = test_root().join("cast-mux-room");
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("rec.mp4");
    let _ = std::fs::remove_file(&path);
    let config = Config {
        video: Some(VideoTrack { codec: VideoCodec::H264, width: 640, height: 360, config: avc::avcc(PARAMS).unwrap() }),
        audio: vec![],
        fragment_ns: 2_000_000_000,
        sync: false,
    };
    let mut w = Writer::create(&path, &config, false).unwrap();
    let mut sample = Vec::new();
    for i in 0..5 * 60u64 {
        let mut au = vec![0, 0, 0, 1, if i % 120 == 0 { 0x65 } else { 0x41 }];
        au.extend([9u8; 40]);
        avc::annexb_to_sample(VideoCodec::H264, &au, &mut sample);
        w.write_video(&sample, i * 1_000_000_000 / 60, i % 120 == 0).unwrap();
    }
    drop(w);
    let until = std::time::Instant::now() + std::time::Duration::from_secs(10);
    while cast_mux::being_recorded(&std::fs::File::open(&path).unwrap()) && std::time::Instant::now() < until {}
    // a torn end of 1 MB
    let mut data = std::fs::read(&path).unwrap();
    data.extend(std::iter::repeat_n(0x33u8, 1 << 20));
    std::fs::write(&path, &data).unwrap();
    let keep = dir.join(".recuperação");
    // no disk has that much room
    cast_mux::recover::leave_spare_bytes(u64::MAX / 2);
    let e = cast_mux::recover::finish_interrupted(&path, &keep).unwrap_err();
    assert_eq!(e.kind(), std::io::ErrorKind::StorageFull, "{e}");
    assert_eq!(std::fs::read(&path).unwrap(), data, "not a byte written");
    // with room, it is cut and kept
    cast_mux::recover::leave_spare_bytes(0);
    let r = cast_mux::recover::finish_interrupted(&path, &keep).unwrap();
    assert_eq!(r.cut_bytes, 1 << 20);
    let _ = std::fs::remove_dir_all(&dir);
}
