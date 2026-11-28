//! Live captions (design "Legendas ao vivo"): the microphone, 4 seconds at a time, transcribed by the local voice model
//! (LFM3-Audio through `kalango-agente transcrever`, the same as the system's dictation; nothing leaves the computer).
//! The text shows on the page as it comes; while Kalango Cast records, each piece is also a cue of `<file>.vtt` next to
//! the recording, at the recording's media time. The microphone is read only while captions are on; each piece of
//! sound lives in the person's private runtime folder only until it is transcribed.

use std::io::Write as _;
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use cast_core::{tr, trf};
use serde_json::{json, Value};

/// Seconds of sound per piece.
pub const PIECE_S: usize = 4;
/// The capture's rate and channels (cast_capture::audio).
const RATE: usize = 48_000;
const CHANNELS: usize = 2;

/// The transcriber: `$KALANGO_AGENTE`, the system's, or `kalango-agente` on the PATH.
pub fn transcriber() -> Option<PathBuf> {
    if let Some(p) = std::env::var_os("KALANGO_AGENTE").filter(|p| !p.is_empty()) {
        return Some(p.into());
    }
    let mut candidates = vec![PathBuf::from("/usr/lib/kalango/kalango-agente"), PathBuf::from("/usr/bin/kalango-agente")];
    candidates.extend(std::env::var_os("PATH").iter().flat_map(std::env::split_paths).map(|d| d.join("kalango-agente")));
    candidates.into_iter().find(|p| p.is_file())
}

/// A WAV of 16 kHz mono 16-bit from 48 kHz stereo float samples (averaged down: what the voice model takes).
pub fn wav_16k_mono(pcm: &[f32]) -> Vec<u8> {
    let frames = pcm.len() / CHANNELS;
    let out_frames = frames / 3;
    let mut data = Vec::with_capacity(44 + out_frames * 2);
    let bytes = (out_frames * 2) as u32;
    data.extend_from_slice(b"RIFF");
    data.extend_from_slice(&(36 + bytes).to_le_bytes());
    data.extend_from_slice(b"WAVEfmt ");
    data.extend_from_slice(&16u32.to_le_bytes());
    data.extend_from_slice(&1u16.to_le_bytes());
    data.extend_from_slice(&1u16.to_le_bytes());
    data.extend_from_slice(&16_000u32.to_le_bytes());
    data.extend_from_slice(&32_000u32.to_le_bytes());
    data.extend_from_slice(&2u16.to_le_bytes());
    data.extend_from_slice(&16u16.to_le_bytes());
    data.extend_from_slice(b"data");
    data.extend_from_slice(&bytes.to_le_bytes());
    for f in 0..out_frames {
        let mut sum = 0.0f32;
        for k in 0..3 {
            let i = (f * 3 + k) * CHANNELS;
            sum += (pcm[i] + pcm[i + 1]) * 0.5;
        }
        let v = (sum / 3.0).clamp(-1.0, 1.0);
        data.extend_from_slice(&((v * 32767.0) as i16).to_le_bytes());
    }
    data
}

/// Whether a piece is too quiet to hold speech (RMS under about -46 dBFS): it is not sent to the model, which would
/// otherwise make up words out of silence and noise ("Obrigado.") and spend the GPU for nothing.
pub fn is_quiet(pcm: &[f32]) -> bool {
    if pcm.is_empty() {
        return true;
    }
    let sum: f64 = pcm.iter().map(|v| f64::from(*v) * f64::from(*v)).sum();
    (sum / pcm.len() as f64).sqrt() < 0.005
}

/// Whether a piece sounds like speech: loud enough and with the ups and downs of syllables (the loudness of its 20 ms
/// frames varies: a steady tone, a hum or a fan barely do). The model would otherwise write words out of them (a pure
/// tone became "Obrigado.").
pub fn is_speech_like(pcm: &[f32]) -> bool {
    if is_quiet(pcm) {
        return false;
    }
    let frame = RATE / 50 * CHANNELS;
    let rms: Vec<f64> = pcm
        .chunks(frame)
        .filter(|c| c.len() == frame)
        .map(|c| (c.iter().map(|v| f64::from(*v) * f64::from(*v)).sum::<f64>() / c.len() as f64).sqrt())
        .collect();
    if rms.len() < 10 {
        return false;
    }
    let mean = rms.iter().sum::<f64>() / rms.len() as f64;
    let var = rms.iter().map(|r| (r - mean) * (r - mean)).sum::<f64>() / rms.len() as f64;
    mean > 0.0 && var.sqrt() / mean >= 0.25
}

/// The text of the transcriber's `--json` answer, cleaned for showing (None when there is no speech).
pub fn text_of(answer: &str) -> Option<String> {
    let v: Value = serde_json::from_str(answer.lines().last()?).ok()?;
    let t = v.get("texto")?.as_str()?.trim();
    // the model writes an ellipsis or nothing when nobody spoke
    let meaningful = t.chars().filter(|c| c.is_alphanumeric()).count() >= 2;
    meaningful.then(|| cast_core::text::escape_unsafe(&t.chars().take(400).collect::<String>()))
}

/// "00:01:02.500" (WebVTT).
fn vtt_time(s: f64) -> String {
    let ms = (s.max(0.0) * 1000.0).round() as u64;
    format!("{:02}:{:02}:{:02}.{:03}", ms / 3_600_000, ms / 60_000 % 60, ms / 1000 % 60, ms % 1000)
}

/// A cue: (start, end) in media seconds and its text.
#[derive(Clone, Debug, PartialEq)]
pub struct Cue {
    pub start: f64,
    pub end: f64,
    pub text: String,
}

/// The WebVTT file of the cues.
pub fn vtt(cues: &[Cue]) -> String {
    let mut out = String::from("WEBVTT\n\n");
    for (i, c) in cues.iter().enumerate() {
        // a cue's text never ends it early: no blank lines and no "-->" inside
        let text = c.text.replace("-->", "→").lines().filter(|l| !l.trim().is_empty()).collect::<Vec<_>>().join("\n");
        out.push_str(&format!("{}\n{} --> {}\n{}\n\n", i + 1, vtt_time(c.start), vtt_time(c.end), text));
    }
    out
}

/// `<file>.vtt` next to a recording (`a.mp4` → `a.vtt`).
pub fn vtt_path(recording: &Path) -> PathBuf {
    recording.with_extension("vtt")
}

/// Writes the cues next to the recording: a new private file, then renamed over (never half-written, never by link).
pub fn write_vtt(recording: &Path, cues: &[Cue]) -> std::io::Result<()> {
    let target = vtt_path(recording);
    let tmp = target.with_extension(format!("vtt.{}.tmp", std::process::id()));
    let _ = std::fs::remove_file(&tmp);
    let mut f = std::fs::OpenOptions::new().write(true).create_new(true).mode(0o600).custom_flags(libc::O_NOFOLLOW).open(&tmp)?;
    f.write_all(vtt(cues).as_bytes())?;
    f.sync_all()?;
    std::fs::rename(tmp, target)
}

/// The language the transcriber writes, as the locale it reads.
pub fn locale_for(language: &str) -> &'static str {
    match language {
        "en" => "en_US.UTF-8",
        "es" => "es_ES.UTF-8",
        _ => "pt_BR.UTF-8",
    }
}

/// Transcribes one piece (blocking: for a worker thread). The piece goes to a private file in the runtime folder and is
/// deleted right after. Returns the text (None: no speech) and how long it took.
pub fn transcribe(bin: &Path, pcm: &[f32], language: &str) -> Result<(Option<String>, Duration), String> {
    let dir = std::env::var_os("XDG_RUNTIME_DIR").filter(|d| !d.is_empty()).map(PathBuf::from).ok_or("XDG_RUNTIME_DIR")?.join("kalango-cast");
    transcribe_in(&dir, bin, pcm, language)
}

/// [`transcribe`] with the piece's private file in `dir`.
fn transcribe_in(dir: &Path, bin: &Path, pcm: &[f32], language: &str) -> Result<(Option<String>, Duration), String> {
    use std::os::unix::fs::DirBuilderExt;
    std::fs::DirBuilder::new().recursive(true).mode(0o700).create(dir).map_err(|e| e.to_string())?;
    let file = dir.join(format!("legenda-{}.wav", std::process::id()));
    let _ = std::fs::remove_file(&file);
    {
        let mut f = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW)
            .open(&file)
            .map_err(|e| e.to_string())?;
        f.write_all(&wav_16k_mono(pcm)).map_err(|e| e.to_string())?;
    }
    let t0 = Instant::now();
    let out = std::process::Command::new(bin)
        .args(["--json", "transcrever"])
        .arg(&file)
        .env("LANG", locale_for(language))
        .env("LC_ALL", locale_for(language))
        .output();
    let _ = std::fs::remove_file(&file);
    let out = out.map_err(|e| e.to_string())?;
    if !out.status.success() {
        return Err(String::from_utf8_lossy(&out.stderr).lines().last().unwrap_or_default().chars().take(200).collect());
    }
    Ok((text_of(&String::from_utf8_lossy(&out.stdout)), t0.elapsed()))
}

/// Collects the microphone into pieces of [`PIECE_S`] seconds (on the capture thread: one buffer reused, a full piece is
/// handed over; if the transcriber is still busy the piece is dropped rather than piling up).
pub struct PieceSink {
    pub buf: Vec<f32>,
    pub tx: async_channel::Sender<Vec<f32>>,
}

impl cast_capture::audio::AudioSink for PieceSink {
    fn samples(&mut self, _index: usize, pcm: &[f32], _frames: usize, _first_ns: i64) {
        let want = RATE * CHANNELS * PIECE_S;
        let take = (want - self.buf.len()).min(pcm.len());
        self.buf.extend_from_slice(&pcm[..take]);
        if self.buf.len() >= want {
            let full = std::mem::replace(&mut self.buf, Vec::with_capacity(want));
            let _ = self.tx.try_send(full);
            self.buf.extend_from_slice(&pcm[take..]);
        }
    }
}

/// The engine's recording now: (its file, its media seconds), or None.
/// The engine's recording now, when it is capturing: (its file, its media seconds). None with no recording, or a paused
/// one: what is said in a pause is not the recording's and is never kept.
pub fn recording_now() -> Option<(PathBuf, f64)> {
    let socket = crate::client::default_socket()?;
    recording_of(&crate::client::call(&socket, "record.status", json!({}), Duration::from_secs(2)).ok()?)
}

/// [`recording_now`] from a `record.status` answer.
pub fn recording_of(v: &Value) -> Option<(PathBuf, f64)> {
    (v["recording"] == json!(true) && v["paused"] != json!(true))
        .then(|| (PathBuf::from(v["path"].as_str().unwrap_or_default()), v["duration_s"].as_f64().unwrap_or(0.0)))
}

/// "Atraso da legenda": how far behind the speech the text comes.
pub fn delay_text(took: Duration) -> String {
    trf("Caption delay {s} s", &[("s", format!("{:.1}", PIECE_S as f64 + took.as_secs_f64()).replace('.', ","))])
}

/// Why captions cannot start, for the page.
pub fn unavailable() -> &'static str {
    tr("The local voice model (kalango-agente) is not installed here: captions need it.")
}

/// Who hears a caption: its moment in the recording and its text.
type Listener = Box<dyn Fn(f64, &str)>;

thread_local! {
    /// Who wants each caption said during a recording (the Director): its moment in the recording and its text.
    static LISTENERS: std::cell::RefCell<Vec<Listener>> = const { std::cell::RefCell::new(Vec::new()) };
    /// Whether the captions are on (the microphone is being read).
    static ON: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// Each caption said during a recording goes to `f` too (on the GTK thread).
pub fn on_line(f: impl Fn(f64, &str) + 'static) {
    LISTENERS.with(|l| l.borrow_mut().push(Box::new(f)));
}

pub(crate) fn tell(at_s: f64, text: &str) {
    LISTENERS.with(|l| {
        for f in l.borrow().iter() {
            f(at_s, text);
        }
    });
}

/// Whether the captions are on.
pub fn listening() -> bool {
    ON.with(|o| o.get())
}

/// The cues written so far, per recording (its path and its inode): turning the captions off and on again (a new
/// language) goes on with the same file, and a new recording at the same name (a new file) starts a new one.
static CUES: std::sync::Mutex<Option<(PathBuf, u64, Vec<Cue>)>> = std::sync::Mutex::new(None);

/// Adds `cue` to the recording's captions and writes its `.vtt` again.
fn add_cue(recording: &Path, cue: Cue) -> std::io::Result<()> {
    use std::os::unix::fs::MetadataExt;
    let ino = std::fs::metadata(recording).map(|m| m.ino()).unwrap_or(0);
    let mut slot = CUES.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    if !slot.as_ref().is_some_and(|(p, i, _)| p == recording && *i == ino) {
        *slot = Some((recording.to_path_buf(), ino, Vec::new()));
    }
    let Some((_, _, cues)) = slot.as_mut() else { return Ok(()) };
    cues.push(cue);
    write_vtt(recording, cues)
}

/// One piece of the microphone: transcribed only when it sounds like speech; its caption goes to the `.vtt` (when
/// asked) and to the page, at its moment in the recording. `recording` says the recording now (None: none, or paused:
/// what is said in a pause is never kept); `transcribe` is the model.
fn process_piece(
    piece: &[f32],
    recording: impl FnOnce() -> Option<(PathBuf, f64)>,
    transcribe: impl FnOnce(&[f32]) -> Result<(Option<String>, Duration), String>,
    write_vtt_on: bool,
) -> Option<Heard> {
    if !is_speech_like(piece) {
        return None;
    }
    let rec = recording();
    Some(match transcribe(piece) {
        Ok((text, took)) => {
            // the piece ended about when it was handed over (before the transcription time)
            let at_s = rec.as_ref().map(|(_, media)| (media - PIECE_S as f64).max(0.0));
            if let (Some(t), Some((path, media)), true) = (&text, &rec, write_vtt_on) {
                let _ = add_cue(path, Cue { start: (media - PIECE_S as f64).max(0.0), end: media.max(0.0), text: t.clone() });
            }
            Heard { at_s, text, took, error: None }
        }
        Err(e) => Heard { at_s: None, text: None, took: Duration::ZERO, error: Some(e) },
    })
}

/// What the worker tells the page about a piece.
struct Heard {
    /// Where it was said in the recording (seconds), when one is running.
    at_s: Option<f64>,
    text: Option<String>,
    took: Duration,
    error: Option<String>,
}

/// The page (design "Legendas ao vivo"): on, it listens (the microphone only while on), shows and writes.
pub fn page() -> gtk::Box {
    use gtk::glib;
    use gtk::prelude::*;
    use std::cell::{Cell, RefCell};
    use std::rc::Rc;

    use crate::ui::widgets::{hbox, label, line_height, spacer, vbox};

    let root = vbox(0);
    root.add_css_class("after-page");
    let head = hbox(8);
    head.add_css_class("after-head");
    let titles = vbox(3);
    titles.set_valign(gtk::Align::Center);
    let t = label(tr("Live captions"), &["t16", "semibold"]);
    line_height(&t, 19);
    titles.append(&t);
    titles.append(&crate::ui::widgets::subtitle(tr(
        "Local transcription (LFM3-Audio on this computer), on the page and as a .vtt next to the recording",
    )));
    head.append(&titles);
    head.append(&spacer());
    let delay = label(tr("Caption delay —"), &["t11", "medium", "perf-chip"]);
    delay.set_valign(gtk::Align::Center);
    head.append(&delay);
    let on = gtk::Switch::builder().valign(gtk::Align::Center).tooltip_text(tr("Captions on: the microphone is read while this is on")).build();
    head.append(&on);
    root.append(&head);
    let line = hbox(0);
    line.add_css_class("hline");
    root.append(&line);

    let body = hbox(16);
    body.add_css_class("perf-body");
    body.set_vexpand(true);
    let left = vbox(12);
    left.set_hexpand(true);
    let preview = vbox(0);
    preview.add_css_class("plan-canvas");
    preview.set_vexpand(true);
    preview.set_size_request(-1, 280);
    let caption = label(tr("…the captions appear here, over the picture."), &["t13", "plan-caption"]);
    caption.set_wrap(true);
    caption.set_max_width_chars(60);
    caption.set_justify(gtk::Justification::Center);
    caption.set_valign(gtk::Align::End);
    caption.set_halign(gtk::Align::Center);
    caption.set_vexpand(true);
    caption.set_margin_bottom(24);
    preview.append(&caption);
    left.append(&preview);
    let note = label(if transcriber().is_some() { tr("Off: the microphone is not read.") } else { unavailable() }, &["t11", "muted"]);
    note.set_wrap(true);
    note.set_max_width_chars(1);
    note.set_hexpand(true);
    left.append(&note);
    body.append(&left);

    let right = vbox(10);
    right.set_size_request(320, -1);
    right.set_hexpand(false);
    right.append(&label(tr("Language"), &["t13", "semibold"]));
    let seg = hbox(2);
    seg.add_css_class("approve-seg");
    seg.set_halign(gtk::Align::Start);
    let language = Rc::new(RefCell::new(String::from("pt")));
    let mut lang_btns: Vec<gtk::Button> = Vec::new();
    for (code, name) in [("pt", "Português"), ("en", "English"), ("es", "Español")] {
        let b = gtk::Button::builder().label(name).css_classes(["approve-opt"]).build();
        if code == "pt" {
            b.add_css_class("on");
        }
        b.set_widget_name(code);
        seg.append(&b);
        lang_btns.push(b);
    }
    for b in &lang_btns {
        let (language, all) = (language.clone(), lang_btns.clone());
        b.connect_clicked(move |me| {
            *language.borrow_mut() = me.widget_name().to_string();
            for x in &all {
                x.remove_css_class("on");
            }
            me.add_css_class("on");
        });
    }
    right.append(&seg);
    right.append(&label(tr("Output"), &["t13", "semibold"]));
    let vtt_check = gtk::CheckButton::builder().label(tr(".vtt file with the recording")).active(true).build();
    right.append(&vtt_check);
    for t in [tr("Burn into the video"), tr("Separate track on the live")] {
        right.append(&gtk::CheckButton::builder().label(t).sensitive(false).tooltip_text(tr("Not in the engine yet.")).build());
    }
    right.append(&label(tr("Live transcription"), &["t13", "semibold"]));
    let history = vbox(4);
    let scroll = gtk::ScrolledWindow::builder().hscrollbar_policy(gtk::PolicyType::Never).vexpand(true).child(&history).build();
    scroll.set_size_request(-1, 200);
    right.append(&scroll);
    body.append(&right);
    root.append(&body);
    crate::ui::widgets::reflow(&body, 1100, vec![(right.clone().upcast(), 320)]);

    // the listening: the capture (microphone) and the worker that transcribes; a new start makes the old one's
    // results stale (generation)
    let capture: Rc<RefCell<Option<cast_capture::audio::AudioCapture>>> = Rc::new(RefCell::new(None));
    let generation = Rc::new(Cell::new(0u64));
    {
        let (capture, generation) = (capture.clone(), generation.clone());
        let (caption, delay, note, history, language, vtt_check) =
            (caption.clone(), delay.clone(), note.clone(), history.clone(), language.clone(), vtt_check.clone());
        on.connect_active_notify(move |sw| {
            if let Some(c) = capture.borrow_mut().take() {
                c.stop();
            }
            generation.set(generation.get() + 1);
            ON.with(|o| o.set(sw.is_active()));
            if !sw.is_active() {
                note.set_label(tr("Off: the microphone is not read."));
                return;
            }
            let Some(bin) = transcriber() else {
                note.set_label(unavailable());
                sw.set_active(false);
                return;
            };
            let (piece_tx, piece_rx) = async_channel::bounded::<Vec<f32>>(1);
            let sink = PieceSink { buf: Vec::with_capacity(RATE * CHANNELS * PIECE_S), tx: piece_tx };
            match cast_capture::audio::AudioCapture::start(vec![cast_capture::audio::AudioTarget::Mic { source: None }], Box::new(sink)) {
                Ok(c) => *capture.borrow_mut() = Some(c),
                Err(e) => {
                    note.set_label(&trf("The microphone could not be read: {why}", &[("why", cast_core::text::escape_unsafe(&e.0))]));
                    sw.set_active(false);
                    return;
                }
            }
            note.set_label(tr("Listening: each 4 s of speech becomes a caption."));
            let (heard_tx, heard_rx) = async_channel::unbounded::<Heard>();
            let (lang, write_vtt_on) = (language.borrow().clone(), vtt_check.is_active());
            std::thread::spawn(move || {
                while let Ok(piece) = piece_rx.recv_blocking() {
                    let Some(heard) = process_piece(&piece, recording_now, |p| transcribe(&bin, p, &lang), write_vtt_on) else { continue };
                    if heard_tx.send_blocking(heard).is_err() {
                        return;
                    }
                }
            });
            let (gen_now, generation) = (generation.get(), generation.clone());
            let (caption, delay, note, history) = (caption.clone(), delay.clone(), note.clone(), history.clone());
            glib::spawn_future_local(async move {
                while let Ok(h) = heard_rx.recv().await {
                    if generation.get() != gen_now {
                        return;
                    }
                    if let Some(e) = h.error {
                        note.set_label(&trf("The voice model did not answer: {why}", &[("why", cast_core::text::escape_unsafe(&e))]));
                        continue;
                    }
                    delay.set_label(&delay_text(h.took));
                    if let (Some(t), Some(at)) = (&h.text, h.at_s) {
                        tell(at, t);
                    }
                    if let Some(t) = h.text {
                        caption.set_label(&t);
                        let row = label(&t, &["t12", "text2"]);
                        row.set_wrap(true);
                        row.set_max_width_chars(1);
                        row.set_hexpand(true);
                        history.prepend(&row);
                        // the last 200 lines
                        let mut n = 0;
                        let mut c = history.first_child();
                        while let Some(x) = c {
                            n += 1;
                            c = x.next_sibling();
                            if n > 200 {
                                history.remove(&x);
                            }
                        }
                    }
                }
            });
        });
    }
    root
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tone(hz: f32, amp: f32) -> Vec<f32> {
        (0..RATE * PIECE_S)
            .flat_map(|i| {
                let v = (i as f32 * hz * std::f32::consts::TAU / RATE as f32).sin() * amp;
                [v, v]
            })
            .collect()
    }

    /// Something like speech: a voice-like tone whose loudness goes up and down 4 times a second (syllables).
    fn syllables() -> Vec<f32> {
        (0..RATE * PIECE_S)
            .flat_map(|i| {
                let t = i as f32 / RATE as f32;
                let env = ((t * 4.0 * std::f32::consts::TAU).sin() * 0.5 + 0.5).powi(2);
                let v = (t * 180.0 * std::f32::consts::TAU).sin() * 0.3 * env;
                [v, v]
            })
            .collect()
    }

    #[test]
    fn only_speech_like_pieces_go_to_the_model() {
        assert!(!is_speech_like(&tone(220.0, 0.3)), "a steady tone (it became \"Obrigado.\")");
        assert!(!is_speech_like(&vec![0.0; RATE * CHANNELS * PIECE_S]));
        assert!(!is_speech_like(&tone(50.0, 0.003)), "a hum");
        assert!(is_speech_like(&syllables()));
        let asked = std::cell::Cell::new(0);
        let r = process_piece(
            &tone(220.0, 0.3),
            || None,
            |_| {
                asked.set(asked.get() + 1);
                Ok((Some("x".into()), Duration::ZERO))
            },
            false,
        );
        assert!(r.is_none() && asked.get() == 0, "never asked");
    }

    #[test]
    fn what_is_said_in_a_pause_is_never_kept() {
        assert_eq!(
            recording_of(&json!({"recording": true, "paused": false, "path": "/v/a.mp4", "duration_s": 12.0})),
            Some((PathBuf::from("/v/a.mp4"), 12.0))
        );
        assert_eq!(recording_of(&json!({"recording": true, "paused": true, "path": "/v/a.mp4", "duration_s": 12.0})), None);
        assert_eq!(recording_of(&json!({"recording": false})), None);
        // paused: no moment, no .vtt
        let h = process_piece(&syllables(), || None, |_| Ok((Some("segredo".into()), Duration::ZERO)), true).unwrap();
        assert!(h.at_s.is_none(), "not told to the Director");
    }

    #[test]
    fn the_captions_go_on_in_the_same_file_and_a_new_recording_starts_its_own() {
        use std::os::unix::fs::PermissionsExt;
        let dir = std::env::temp_dir().join(format!("kalango-cast-vtt-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let rec = dir.join("a.mp4");
        std::fs::write(&rec, b"one").unwrap();
        let say =
            |t: &str, at: f64| process_piece(&syllables(), || Some((rec.clone(), at)), |_| Ok((Some(t.to_string()), Duration::ZERO)), true).unwrap();
        let h = say("primeira", 8.0);
        assert_eq!(h.at_s, Some(4.0));
        // the captions turned off and on again (a new worker): the file goes on
        say("segunda", 12.0);
        let text = std::fs::read_to_string(vtt_path(&rec)).unwrap();
        assert!(text.contains("primeira") && text.contains("segunda"), "{text}");
        assert_eq!(std::fs::metadata(vtt_path(&rec)).unwrap().permissions().mode() & 0o777, 0o600);
        // a new recording at that name (a new file): its own captions
        std::fs::remove_file(&rec).unwrap();
        std::fs::write(dir.join("other"), b"x").unwrap();
        std::fs::write(&rec, b"two").unwrap();
        say("nova", 4.0);
        let text = std::fs::read_to_string(vtt_path(&rec)).unwrap();
        assert!(text.contains("nova") && !text.contains("primeira"), "{text}");
        // a link where the .vtt goes is replaced, never followed
        let outside = dir.join("outside.txt");
        std::fs::write(&outside, b"keep").unwrap();
        std::fs::remove_file(vtt_path(&rec)).unwrap();
        std::os::unix::fs::symlink(&outside, vtt_path(&rec)).unwrap();
        say("depois", 8.0);
        assert_eq!(std::fs::read(&outside).unwrap(), b"keep");
        assert!(std::fs::symlink_metadata(vtt_path(&rec)).unwrap().is_file());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn the_piece_of_sound_is_deleted_after_the_model() {
        let dir = std::env::temp_dir().join(format!("kalango-cast-wav-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let r = transcribe_in(&dir, Path::new("/bin/true"), &syllables(), "pt").unwrap();
        assert_eq!(r.0, None, "no answer, no text");
        assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 0, "no sound left behind");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_piece_becomes_a_16k_mono_wav() {
        // 0,1 s of 48 kHz stereo: left 1.0, right 0.0 → mono 0.5
        let pcm: Vec<f32> = (0..4800).flat_map(|_| [1.0f32, 0.0]).collect();
        let w = wav_16k_mono(&pcm);
        assert_eq!(&w[..4], b"RIFF");
        assert_eq!(u32::from_le_bytes(w[24..28].try_into().unwrap()), 16_000);
        assert_eq!(u16::from_le_bytes(w[22..24].try_into().unwrap()), 1, "mono");
        assert_eq!(w.len(), 44 + 1600 * 2, "a third of the frames");
        let first = i16::from_le_bytes(w[44..46].try_into().unwrap());
        assert!((first - 16383).abs() <= 1, "{first}");
    }

    #[test]
    fn answers_and_cues_read_right() {
        assert_eq!(text_of(r#"{"texto":"  Olá, turma ","tipo":"transcricao"}"#).as_deref(), Some("Olá, turma"));
        assert_eq!(text_of(r#"{"texto":"E...","tipo":"transcricao"}"#), None, "no speech");
        assert_eq!(text_of("· iniciando\n{\"texto\":\"ok, vamos\"}").as_deref(), Some("ok, vamos"));
        assert_eq!(text_of("not json"), None);
        let v = vtt(&[Cue { start: 62.5, end: 66.5, text: "a --> b\n\nc".into() }]);
        assert_eq!(v, "WEBVTT\n\n1\n00:01:02.500 --> 00:01:06.500\na → b\nc\n\n");
        assert_eq!(vtt_path(Path::new("/x/Aula 42.mp4")), PathBuf::from("/x/Aula 42.vtt"));
        assert_eq!(locale_for("en"), "en_US.UTF-8");
        assert_eq!(locale_for("pt"), "pt_BR.UTF-8");
    }

    #[test]
    fn quiet_pieces_are_not_transcribed() {
        assert!(is_quiet(&[]));
        assert!(is_quiet(&vec![0.0f32; 48_000]));
        assert!(is_quiet(&vec![0.002f32; 48_000]), "a fan, a hum");
        assert!(!is_quiet(&vec![0.05f32; 48_000]), "speech is louder");
    }

    #[test]
    fn the_sink_hands_over_whole_pieces() {
        use cast_capture::audio::AudioSink;
        let (tx, rx) = async_channel::bounded(2);
        let mut s = PieceSink { buf: Vec::new(), tx };
        let chunk = vec![0.1f32; 960 * 2];
        for _ in 0..199 {
            s.samples(0, &chunk, 960, 0);
        }
        assert!(rx.try_recv().is_err(), "under 4 s");
        s.samples(0, &chunk, 960, 0);
        let piece = rx.try_recv().unwrap();
        assert_eq!(piece.len(), RATE * CHANNELS * PIECE_S);
    }

    /// The real local voice model (LFM3-Audio through kalango-agente), when it is installed: a piece is transcribed and
    /// its file does not stay behind. `KALANGO_AGENTE=… cargo test -p kalango-cast-app captions -- --ignored`.
    #[test]
    #[ignore = "needs kalango-agente and the LFM3-Audio model"]
    fn the_local_model_transcribes_a_piece() {
        let bin = transcriber().expect("kalango-agente");
        let pcm: Vec<f32> = (0..RATE * PIECE_S)
            .flat_map(|i| {
                let v = (i as f32 * 220.0 * std::f32::consts::TAU / RATE as f32).sin() * 0.1;
                [v, v]
            })
            .collect();
        let (text, took) = transcribe(&bin, &pcm, "pt").unwrap();
        println!("texto: {text:?} em {took:?}");
        let dir = PathBuf::from(std::env::var_os("XDG_RUNTIME_DIR").unwrap()).join("kalango-cast");
        assert!(!dir.join(format!("legenda-{}.wav", std::process::id())).exists(), "the piece of sound is deleted");
    }
}
