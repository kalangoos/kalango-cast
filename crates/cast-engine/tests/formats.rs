//! A scene recorded in three formats at once (16:9, 9:16, 1:1), on the GPU and with the machine's encoder (skipped where
//! there is none), with no screen and no sound at all: a red picture over the whole canvas and a blue one in its
//! bottom-right corner; in 9:16 the blue one has a place of its own (the top band), in 1:1 none (the 16:9 canvas fitted).
//! The three files must be there with their sizes, as long as each other (within a frame), with their frames, and show
//! each layer where its format puts it. By hand (`-- --ignored --nocapture`): what each encoder costs per frame.

use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

use cast_core::{Format, FormatPlaces, Rect, Source};
use cast_engine::recorder::{RecordOptions, Recorder};
use cast_engine::scene::{Layer, Scene};

#[path = "gpu/mod.rs"]
mod gpu;

fn picture(dir: &Path, name: &str, rgba: [u8; 4]) -> PathBuf {
    let p = dir.join(name);
    std::fs::write(&p, cast_core::picture::encode(16, 16, &rgba.repeat(256))).unwrap();
    std::fs::set_permissions(&p, std::os::unix::fs::PermissionsExt::from_mode(0o600)).unwrap();
    p
}

/// The scene, its files' folder and the recording's options (no sound: neither the desktop's nor a microphone).
fn options(name: &str, formats: Vec<Format>, fps: u32) -> (PathBuf, RecordOptions) {
    let dir = Path::new(env!("CARGO_TARGET_TMPDIR")).join(format!("formats-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let (red, blue) = (picture(&dir, "red.kci", [255, 0, 0, 255]), picture(&dir, "blue.kci", [0, 0, 255, 255]));
    let r = |x, y, w, h| Rect { x, y, width: w, height: h };
    let scene = Scene {
        width: 1920,
        height: 1080,
        layers: vec![
            Layer::plain(Source::Image { path: red.clone() }, r(0, 0, 1920, 1080)),
            Layer {
                places: FormatPlaces { vertical: Some(r(0, 0, 1080, 600).into()), square: None },
                ..Layer::plain(Source::Image { path: blue }, r(1408, 778, 480, 270))
            },
        ],
    };
    let mut o = RecordOptions::new(Source::Image { path: red }, dir.join("cena.mp4"));
    o.scene = Some(scene);
    o.formats = formats;
    o.fps = fps;
    // never a sound of the machine's
    o.desktop_audio = None;
    o.mic = None;
    (dir, o)
}

fn have(tool: &str) -> bool {
    Command::new(tool).arg("-version").output().is_ok_and(|o| o.status.success())
}

/// (width, height, frames, duration s) of the video stream of `path`, as ffprobe reads it.
fn probe(path: &Path) -> (u32, u32, u64, f64) {
    let out = Command::new("ffprobe")
        .args([
            "-v",
            "error",
            "-select_streams",
            "v:0",
            "-count_frames",
            "-show_entries",
            "stream=width,height,nb_read_frames:format=duration",
            "-of",
        ])
        .arg("default=noprint_wrappers=1")
        .arg(path)
        .output()
        .unwrap();
    let text = String::from_utf8_lossy(&out.stdout).to_string();
    let get = |k: &str| text.lines().find_map(|l| l.strip_prefix(&format!("{k}="))).unwrap_or("0").trim().to_string();
    (get("width").parse().unwrap(), get("height").parse().unwrap(), get("nb_read_frames").parse().unwrap(), get("duration").parse().unwrap())
}

/// The (r, g, b) of `path`'s picture at `at_s` seconds and (x, y).
fn pixel(path: &Path, at_s: f64, x: u32, y: u32) -> (u8, u8, u8) {
    let out = Command::new("ffmpeg")
        .args(["-v", "error", "-ss", &at_s.to_string(), "-i"])
        .arg(path)
        .args(["-frames:v", "1", "-vf", &format!("crop=2:2:{x}:{y}"), "-f", "rawvideo", "-pix_fmt", "rgb24", "-"])
        .output()
        .unwrap();
    (out.stdout[0], out.stdout[1], out.stdout[2])
}

fn red(p: (u8, u8, u8)) -> bool {
    p.0 > 200 && p.1 < 60 && p.2 < 60
}

fn blue(p: (u8, u8, u8)) -> bool {
    p.2 > 200 && p.0 < 60 && p.1 < 60
}

fn black(p: (u8, u8, u8)) -> bool {
    p.0 < 40 && p.1 < 40 && p.2 < 40
}

#[test]
fn a_scene_is_recorded_in_three_formats_from_the_same_frames() {
    let (dir, o) = options("three", vec![Format::Landscape, Format::Vertical, Format::Square], 30);
    let rec = match Recorder::start(o) {
        Ok(r) => r,
        Err(e) => {
            let _ = std::fs::remove_dir_all(&dir);
            gpu::could_not_start("formats", &e.to_string());
            return;
        }
    };
    std::thread::sleep(Duration::from_millis(2500));
    let live = rec.status();
    // (the first format's session opened and a later one's did not, with the GPU full: another program's doing)
    let free = gpu::free_mib();
    if let Some(why) = live.outputs.iter().filter_map(|o| o.error.as_deref()).find_map(|e| gpu::gpu_taken(e, free)) {
        let _ = rec.stop();
        let _ = std::fs::remove_dir_all(&dir);
        return gpu::skip("formats", &why);
    }
    assert_eq!(live.outputs.iter().map(|o| o.format).collect::<Vec<_>>(), [Format::Landscape, Format::Vertical, Format::Square]);
    for out in &live.outputs {
        assert!(out.recording && out.frames > 30 && out.error.is_none(), "{out:?}");
        assert!(out.bitrate_kbps > 0.0, "{out:?}");
    }
    assert_eq!((live.outputs[1].width, live.outputs[1].height), (1080, 1920));
    let (_, status) = rec.stop().unwrap();
    let names = ["cena.mp4", "cena · 9x16.mp4", "cena · 1x1.mp4"];
    let files: Vec<PathBuf> = names.iter().map(|n| dir.join(n)).collect();
    for (f, out) in files.iter().zip(&status.outputs) {
        assert!(f.exists(), "{f:?}");
        assert_eq!(Path::new(&out.path), f.as_path());
    }
    // every file is a finished recording of ours, with as many frames as the others
    let inspected: Vec<_> = files.iter().map(|f| cast_mux::inspect::inspect_file(f).unwrap()).collect();
    let frames: Vec<u64> = inspected.iter().map(|i| i.video().unwrap().samples).collect();
    assert!(inspected.iter().all(|i| i.has_mfra && i.audio().next().is_none()), "finished, and no sound in any");
    assert!(frames.iter().all(|n| n.abs_diff(frames[0]) <= 1), "the same frames in every file: {frames:?}");
    if !(have("ffprobe") && have("ffmpeg")) {
        eprintln!("no ffprobe/ffmpeg: sizes and pixels not checked");
        std::fs::remove_dir_all(&dir).unwrap();
        return;
    }
    let probed: Vec<_> = files.iter().map(|f| probe(f)).collect();
    assert_eq!(probed.iter().map(|p| (p.0, p.1)).collect::<Vec<_>>(), [(1920, 1080), (1080, 1920), (1080, 1080)]);
    let d: Vec<f64> = probed.iter().map(|p| p.3).collect();
    assert!(d.iter().all(|x| (x - d[0]).abs() <= 1.0 / 30.0 + 1e-3), "as long as each other within a frame: {d:?}");
    // each layer where its format puts it
    let (wide, tall, square) = (&files[0], &files[1], &files[2]);
    assert!(red(pixel(wide, 1.0, 400, 300)) && blue(pixel(wide, 1.0, 1600, 900)), "16:9: red, blue in the corner");
    assert!(blue(pixel(tall, 1.0, 540, 300)), "9:16: blue in its own place, the top band");
    assert!(red(pixel(tall, 1.0, 200, 900)), "9:16: the red canvas fitted in the middle");
    assert!(black(pixel(tall, 1.0, 540, 1700)), "9:16: nothing under the fitted canvas");
    assert!(red(pixel(square, 1.0, 300, 540)) && blue(pixel(square, 1.0, 900, 750)), "1:1: the 16:9 fitted, blue in its corner");
    assert!(black(pixel(square, 1.0, 540, 100)), "1:1: nothing over the fitted canvas");
    std::fs::remove_dir_all(&dir).unwrap();
}

/// What each encoder costs per frame with 1, 2 and 3 formats (60 fps, 8 s each), as `record.status` says it, and the
/// process's CPU.
#[test]
#[ignore]
fn encoder_cost() {
    let all = [Format::Landscape, Format::Vertical, Format::Square];
    for n in 1..=3 {
        let (dir, o) = options(&format!("cost{n}"), all[..n].to_vec(), 60);
        let rec = match Recorder::start(o) {
            Ok(r) => r,
            Err(e) => {
                eprintln!("skipped: {e}");
                return;
            }
        };
        std::thread::sleep(Duration::from_secs(8));
        let st = rec.status();
        for out in &st.outputs {
            eprintln!(
                "{n} format(s): {} {}×{} by {}: {} frames, {} dropped, encode {:.2} ms avg, {:.0} kbit/s{}",
                out.format.name(),
                out.width,
                out.height,
                out.encoder,
                out.frames,
                out.dropped,
                out.encode_ms_avg,
                out.bitrate_kbps,
                out.warning.as_deref().map(|w| format!(" ({w})")).unwrap_or_default()
            );
        }
        eprintln!("{n} format(s): process CPU {:.1} % of a core, GPU {:?} %, NVENC {:?} %", st.cpu_percent, st.gpu_percent, st.gpu_encoder_percent);
        let _ = rec.stop();
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
