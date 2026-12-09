//! What is said goes out only when it was said on the air (`cast_engine::speech`), on real recordings: a scene of
//! pictures alone (no screen), on the GPU and with the machine's encoder (skipped where there is none), the caption a
//! blue picture over a red one, and the live to a local ffmpeg.
//!
//! By hand, with a virtual microphone in the session's PipeWire and ffmpeg:
//! `cargo test -p cast-testkit --test speech -- --ignored --nocapture`.

use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use cast_core::clock::{monotonic_ns, Spoken};
use cast_core::{Rect, Source};
use cast_engine::live::Destination;
use cast_engine::recorder::{AudioChoice, RecordOptions, Recorder};
use cast_engine::scene::{Layer, Scene};

const MS: u64 = 1_000_000;

fn write(dir: &Path, name: &str, header: Vec<u8>, rgba: [u8; 4]) -> PathBuf {
    let (p, tmp) = (dir.join(name), dir.join("new"));
    std::fs::write(&tmp, [header, rgba.repeat(256)].concat()).unwrap();
    std::fs::set_permissions(&tmp, std::os::unix::fs::PermissionsExt::from_mode(0o600)).unwrap();
    std::fs::rename(&tmp, &p).unwrap();
    p
}

/// The captions' picture as the app draws it: its words (blue) said then, or none.
fn caption(dir: &Path, spoken: Option<Spoken>) -> PathBuf {
    let blue = if spoken.is_some() { [0, 0, 255, 255] } else { [0; 4] };
    write(dir, "legenda.kci", cast_core::picture::captions_header(16, 16, spoken), blue)
}

/// A recording of a red picture with the captions' picture over it (`stale`: with words of before it); None where nothing
/// can record.
fn start(name: &str, mic: Option<AudioChoice>, stale: bool) -> Option<(PathBuf, PathBuf, Recorder)> {
    let dir = Path::new(env!("CARGO_TARGET_TMPDIR")).join(format!("speech-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let red = write(&dir, "red.kci", cast_core::picture::encode(16, 16, &[]), [255, 0, 0, 255]);
    let caption = caption(&dir, stale.then(|| said(800, 100)));
    let whole = Rect { x: 0, y: 0, width: 640, height: 360 };
    let layers = vec![Layer::plain(Source::Image { path: red.clone() }, whole), Layer::plain(Source::Image { path: caption.clone() }, whole)];
    let mut o = RecordOptions::new(Source::Image { path: red }, dir.join("cena.mp4"));
    o.scene = Some(Scene { width: 640, height: 360, layers });
    o.fps = 30;
    o.desktop_audio = None;
    o.mic = mic;
    match Recorder::start(o) {
        Ok(r) => Some((dir, caption, r)),
        Err(e) => {
            eprintln!("no GPU or no encoder here ({e}): skipped");
            let _ = std::fs::remove_dir_all(&dir);
            None
        }
    }
}

fn wait(ms: u64) {
    std::thread::sleep(Duration::from_millis(ms));
}

/// Words said from `from` ms ago until `to` ms ago.
fn said(from: u64, to: u64) -> Spoken {
    let now = monotonic_ns();
    Spoken { from_ns: now - from * MS, to_ns: now - to * MS }
}

/// Whether the caption (blue) shows in the file at `at_s`.
fn shows(file: &Path, at_s: f64) -> bool {
    let out = Command::new("ffmpeg")
        .args(["-v", "error", "-ss", &format!("{at_s:.3}"), "-i"])
        .arg(file)
        .args(["-frames:v", "1", "-vf", "crop=2:2:320:180", "-f", "rawvideo", "-pix_fmt", "rgb24", "-"])
        .output()
        .unwrap()
        .stdout;
    assert_eq!(out.len(), 12, "a picture at {at_s}");
    assert_ne!(out[0] > 180, out[2] > 180, "red or blue at {at_s}: {out:?}");
    out[2] > 180
}

/// A recording without the microphone lets no word out: not the ones its captions' picture already had when it started, not
/// the ones drawn since, not on the live.
#[test]
fn a_recording_without_the_microphone_lets_no_word_out() {
    let Some((dir, path, rec)) = start("no-mic", None, true) else { return };
    let (view, file) = (rec.view(), dir.join("cena.mp4"));
    wait(1500);
    let at_start = rec.status().duration_s - 0.3;
    caption(&dir, Some(said(800, 100)));
    assert!(view.refresh_picture(&path).is_err());
    wait(800);
    let since = rec.status().duration_s - 0.3;
    // (a server that is not there: the live tries on)
    view.live_start(vec![Destination { name: "x".into(), url: "rtmp://127.0.0.1:9/live".into(), key: "k".into() }], None).unwrap();
    wait(400);
    assert!(view.live_caption("palavras", false, said(300, 100)).is_err());
    view.live_stop().unwrap();
    assert_eq!(rec.status().speech_since_ns, 0);
    rec.stop().unwrap();
    if Command::new("ffmpeg").arg("-version").output().is_ok() {
        assert!(!shows(&file, at_start), "the words it had when it started");
        assert!(!shows(&file, since), "the words drawn since");
    }
    let _ = std::fs::remove_dir_all(&dir);
}

fn server(port: u16, out: &Path) -> Child {
    let child = cast_core::fork::spawn(
        Command::new("ffmpeg")
            .args(["-loglevel", "error", "-listen", "1", "-i", &format!("rtmp://127.0.0.1:{port}/live/chave"), "-c", "copy", "-f", "flv", "-y"])
            .arg(out)
            .stdin(Stdio::null()),
    )
    .expect("ffmpeg");
    wait(1500);
    child
}

/// Only what is said on the air goes out: on the picture and on the live's captions track, never what was said in a pause
/// (then resumed), before a pause but written after it, or just before going live.
#[test]
#[ignore = "needs a GPU, ffmpeg and a virtual microphone in the session's PipeWire"]
fn only_what_is_said_on_the_air_goes_out() {
    let mic = cast_testkit::NullSink::create_source("kalango-cast-test-fala").expect("a virtual microphone");
    let Some((dir, path, rec)) = start("air", Some(AudioChoice::Named(mic.name.clone())), true) else { panic!("cannot record") };
    let (view, file, flv) = (rec.view(), dir.join("cena.mp4"), dir.join("live.flv"));
    let now = || rec.status().duration_s;
    // the captions drawn again, with words said then (or none)
    let show = |spoken| {
        caption(&dir, spoken);
        view.refresh_picture(&path)
    };
    let mut marks = Vec::new();
    wait(2500);
    marks.push((now() - 0.2, false, "the words of before it, there when it started"));
    assert!(rec.status().captures_mic, "{:?}", rec.status().audio_error);
    // recording: what is said shows
    assert_eq!(show(Some(said(800, 100))), Ok(1));
    wait(800);
    marks.push((now() - 0.2, true, "said while it records"));
    // said in a pause: not then, not when it resumes; nor what was said before the pause, written after it
    let before_pause = said(600, 100);
    view.pause().unwrap();
    wait(1000);
    let in_pause = said(800, 100);
    assert!(show(Some(in_pause)).is_err() && show(Some(before_pause)).is_err());
    view.resume().unwrap();
    for s in [in_pause, before_pause, said(300, 0)] {
        assert!(show(Some(s)).is_err(), "{s:?}");
    }
    wait(1000);
    marks.push((now() - 0.4, false, "said in the pause, or before it"));
    assert_eq!(show(Some(said(700, 100))), Ok(1));
    wait(800);
    marks.push((now() - 0.2, true, "said since it resumed"));
    // muted: what shows goes, and nothing said meanwhile comes back with the sound
    view.set_muted(None, Some(true));
    wait(800);
    marks.push((now() - 0.2, false, "muted"));
    let muted = said(600, 100);
    assert!(show(Some(muted)).is_err());
    view.set_muted(None, Some(false));
    assert!(show(Some(muted)).is_err());
    wait(800);
    marks.push((now() - 0.2, false, "said muted"));
    assert_eq!(show(Some(said(600, 100))), Ok(1));
    wait(600);
    marks.push((now() - 0.2, true, "said since the mute"));
    // a pause takes it off by itself, and its file, still there, does not bring it back
    view.pause().unwrap();
    wait(300);
    view.resume().unwrap();
    assert!(view.refresh_picture(&path).is_err());
    wait(800);
    marks.push((now() - 0.2, false, "taken off by the pause"));
    assert_eq!(show(Some(said(600, 100))), Ok(1));
    // going live: what was said just before is not for it
    let port = 23_000 + (std::process::id() % 1000) as u16;
    let mut srv = server(port, &flv);
    let before_live = said(800, 50);
    view.live_start(vec![Destination { name: "local".into(), url: format!("rtmp://127.0.0.1:{port}/live"), key: "chave".into() }], None).unwrap();
    assert!(show(Some(before_live)).is_err());
    assert!(view.live_caption("dito antes da live", false, before_live).is_err());
    wait(1000);
    marks.push((now() - 0.4, false, "said before the live"));
    let t = Instant::now();
    while view.live_status().first().is_none_or(|d| d.state != "live") && t.elapsed() < Duration::from_secs(20) {
        wait(100);
    }
    wait(1500);
    view.live_caption("dito ao vivo, porra", false, said(700, 100)).unwrap();
    wait(4000);
    // let through, then a pause at once: it stops going out; said in the pause, or before it and late: refused
    view.live_caption("dito logo antes da pausa e ainda saindo", false, said(700, 100)).unwrap();
    let late = said(300, 50);
    view.pause().unwrap();
    wait(1000);
    let in_pause = said(800, 100);
    assert!(view.live_caption("dito na pausa", false, in_pause).is_err());
    view.resume().unwrap();
    for s in [in_pause, late] {
        assert!(view.live_caption("dito na pausa", false, s).is_err());
    }
    wait(2000);
    view.live_caption("dito depois da pausa", false, said(700, 100)).unwrap();
    wait(5000);
    view.live_stop().unwrap();
    rec.stop().unwrap();
    let t = Instant::now();
    while srv.try_wait().unwrap().is_none() && t.elapsed() < Duration::from_secs(20) {
        wait(100);
    }
    let _ = srv.kill();
    let _ = srv.wait();
    for (at, blue, what) in marks {
        assert_eq!(shows(&file, at), blue, "{what} ({at:.2} s)");
    }
    let srt = dir.join("live.srt");
    let movie = format!("movie={}[out0+subcc]", flv.display());
    assert!(Command::new("ffmpeg").args(["-v", "error", "-y", "-f", "lavfi", "-i", &movie, "-map", "0:1"]).arg(&srt).status().unwrap().success());
    let text = std::fs::read_to_string(&srt).unwrap().replace("\\h", " ");
    let flat = text.split_whitespace().collect::<Vec<_>>().join(" ");
    eprintln!("{flat}");
    assert!(flat.contains("dito ao vivo, porra") && flat.contains("dito depois da pausa"), "{flat}");
    assert!(!flat.contains("antes") && !flat.contains("na pausa"), "{flat}");
    let _ = std::fs::remove_dir_all(&dir);
}
