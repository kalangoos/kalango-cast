//! `kalango-cast recover` with the real program: a recording torn by a crash is finished, and the markers its process
//! left in a temporary file (a write its disk held when the process ended) are adopted, as the app's scan does (round
//! 36: the program's adoption could go and no test said so).

use std::path::{Path, PathBuf};
use std::process::Command;

/// This test binary's folder (one per run), removed when the binary ends, pass or fail.
static TEST_ROOT: std::sync::OnceLock<PathBuf> = std::sync::OnceLock::new();

fn test_root() -> &'static Path {
    TEST_ROOT.get_or_init(|| {
        extern "C" fn clean() {
            if let Some(d) = TEST_ROOT.get() {
                let _ = std::fs::remove_dir_all(d);
            }
        }
        let d = Path::new(env!("CARGO_TARGET_TMPDIR")).join(format!("{}-{}", env!("CARGO_CRATE_NAME"), std::process::id()));
        let _ = std::fs::create_dir_all(&d);
        // SAFETY: registers a plain function with no arguments, run once at the process's end
        unsafe { libc::atexit(clean) };
        d
    })
}

const CLI: &str = env!("CARGO_BIN_EXE_kalango-cast");

/// A recording cut short: 4 s of pictures and sound written, never finished (its process ended).
fn torn(path: &Path) {
    const PARAMS: &[u8] =
        &[0, 0, 0, 1, 0x67, 0x64, 0x00, 0x28, 0xac, 0xd9, 0x40, 0x78, 0x02, 0x27, 0xe5, 0x84, 0, 0, 0, 1, 0x68, 0xeb, 0xe3, 0xcb, 0x22, 0xc0];
    let video = cast_mux::VideoTrack { codec: cast_core::VideoCodec::H264, width: 640, height: 360, config: cast_mux::avc::avcc(PARAMS).unwrap() };
    let audio = vec![cast_mux::AudioTrack { channels: 2, pre_skip: 312, input_sample_rate: 48_000, name: "Som".into() }];
    let config = cast_mux::Config { video: Some(video), audio, fragment_ns: 1_000_000_000, sync: false };
    let mut w = cast_mux::Writer::create(path, &config, false).unwrap();
    for i in 0..200u64 {
        w.write_audio(0, &[0xfc, 0xff, 0xfe], i * 20_000_000, 960).unwrap();
        if i % 2 == 0 {
            let key = i % 50 == 0;
            w.write_video(&[0, 0, 0, 4, if key { 0x65 } else { 0x41 }, 1, 2, 3], i * 20_000_000, key).unwrap();
        }
    }
    drop(w);
}

/// A process that has ended (its pid names the temporary file it left).
fn ended_pid() -> u32 {
    let mut c = Command::new("true").spawn().unwrap();
    let pid = c.id();
    c.wait().unwrap();
    pid
}

#[test]
fn recover_finishes_a_torn_recording_and_adopts_the_markers_its_process_left() {
    use std::os::unix::fs::MetadataExt;
    let dir = test_root().join("torn");
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("aula.mp4");
    torn(&path);
    assert!(cast_mux::inspect::inspect_file(&path).unwrap().is_unfinished(), "torn");
    // what its process was writing when it ended: two markers, in its temporary file; the markers file has one
    let ino = std::fs::metadata(&path).unwrap().ino();
    let marker = |at: f64, label: &str| serde_json::json!({"at_s": at, "label": label});
    cast_core::markers::write(&path, ino, &[cast_core::markers::Marker { at_s: 1.0, label: "Abertura".into() }]).unwrap();
    let leftover = dir.join(format!(".aula.mp4.marcadores.json.{}.tmp", ended_pid()));
    let body = serde_json::json!({"ino": ino, "marcadores": [marker(1.0, "Abertura"), marker(3.0, "Pergunta")]});
    std::fs::write(&leftover, serde_json::to_vec(&body).unwrap()).unwrap();
    let out = Command::new(CLI).arg("recover").arg("--").arg(&path).env("LANG", "C").output().unwrap();
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    assert!(!cast_mux::inspect::inspect_file(&path).unwrap().is_unfinished(), "finished");
    let markers = cast_core::markers::read(&path);
    assert_eq!(markers.iter().map(|m| m.label.as_str()).collect::<Vec<_>>(), ["Abertura", "Pergunta"], "the newest list is the recording's");
    assert!(!leftover.exists(), "the temporary file is gone (adopted)");
}
