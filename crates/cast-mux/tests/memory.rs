//! The recovery's memory budget (round 26): what it reads into memory is bounded by its limits, never by what a file's
//! size fields claim. Alone in its own test binary, so the process's peak memory is this test's.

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

fn scratch(name: &str) -> PathBuf {
    let d = test_root().join("cast-mux-memory");
    std::fs::create_dir_all(&d).unwrap();
    let p = d.join(name);
    let _ = std::fs::remove_file(&p);
    p
}

/// The process's peak resident memory so far, in bytes.
fn peak() -> u64 {
    let status = std::fs::read_to_string("/proc/self/status").unwrap();
    let line = status.lines().find(|l| l.starts_with("VmHWM:")).unwrap();
    line.split_whitespace().nth(1).unwrap().parse::<u64>().unwrap() * 1024
}

/// The header the writer puts in a new recording (video and one sound track), as bytes.
fn header() -> Vec<u8> {
    let path = scratch("header.mp4");
    let config = Config {
        video: Some(VideoTrack { codec: VideoCodec::H264, width: 640, height: 360, config: avc::avcc(PARAMS).unwrap() }),
        audio: vec![AudioTrack { channels: 2, pre_skip: 312, input_sample_rate: 48_000, name: "Som".into() }],
        fragment_ns: 2_000_000_000,
        sync: false,
    };
    drop(Writer::create(&path, &config, false).unwrap());
    let until = std::time::Instant::now() + std::time::Duration::from_secs(10);
    while cast_mux::being_recorded(&std::fs::File::open(&path).unwrap()) && std::time::Instant::now() < until {}
    let b = std::fs::read(&path).unwrap();
    let _ = std::fs::remove_file(&path);
    b
}

/// A `moov` whose size claims 3 GB (a sparse file that long), and a published fragment index claiming 3 GB followed by
/// its data: neither is read into memory (the header is read only up to 64 kB, an index up to 1 MB), and both are
/// refused, untouched.
#[test]
fn size_fields_never_size_what_is_read() {
    const CLAIM: u64 = 3 << 30;
    let head = header();
    let ftyp = u32::from_be_bytes(head[0..4].try_into().unwrap()) as usize;
    let keep = scratch("keep");
    let before = peak();

    // the moov claims 3 GB
    let p = scratch("moov-3gb.mp4");
    let mut moov = head.clone();
    moov[ftyp..ftyp + 4].copy_from_slice(&((CLAIM - ftyp as u64) as u32).to_be_bytes());
    std::fs::write(&p, &moov).unwrap();
    std::fs::OpenOptions::new().write(true).open(&p).unwrap().set_len(CLAIM).unwrap();
    assert!(cast_mux::recover::check(&p).unwrap().is_none());
    assert!(cast_mux::recover::finish_interrupted(&p, &keep).is_err());
    let _ = std::fs::remove_file(&p);

    // a published index claiming 3 GB, then an mdat
    let p = scratch("moof-3gb.mp4");
    let mut moof = head.clone();
    moof.extend_from_slice(&(CLAIM as u32).to_be_bytes());
    moof.extend_from_slice(b"moof");
    std::fs::write(&p, &moof).unwrap();
    let f = std::fs::OpenOptions::new().write(true).open(&p).unwrap();
    use std::os::unix::fs::FileExt;
    f.write_all_at(&[0, 0, 0, 16, b'm', b'd', b'a', b't', 1, 2, 3, 4, 5, 6, 7, 8], head.len() as u64 + CLAIM).unwrap();
    drop(f);
    let _ = cast_mux::recover::check(&p);
    let _ = cast_mux::recover::finish_interrupted(&p, &keep);
    let _ = std::fs::remove_file(&p);
    let _ = std::fs::remove_dir_all(&keep);

    let grew = peak().saturating_sub(before);
    assert!(grew < 256 << 20, "the reading grew the memory by {} MB", grew >> 20);
}
