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

/// Whether a piece sounds like speech: loud enough and with the ups and downs of syllables. Its 20 ms frames are measured
/// against the piece's own floor and top, so speech over a fan, noise or music in the background still counts: speech
/// falls back to that floor between syllables, several times a second; a steady tone, a hum or a fan barely move, and
/// a chord that swells and fades does it slowly. The model would otherwise write words out of them (a pure tone became
/// "Obrigado.").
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
    // smoothed over 60 ms: the beating of two notes (tens of times a second) is not syllables
    let rms: Vec<f64> = rms.windows(3).map(|w| (w[0] + w[1] + w[2]) / 3.0).collect();
    let mut sorted = rms.clone();
    sorted.sort_by(f64::total_cmp);
    let (floor, top) = (sorted[sorted.len() / 10], sorted[sorted.len() * 9 / 10]);
    // at least 6 dB between the quiet and the loud frames (a steady sound, however loud, has no syllables)
    if top <= 0.0 || top < 2.0 * floor {
        return false;
    }
    // speech falls back near its floor between syllables and words: a good share of its frames, and often (each run
    // of quiet frames is one fall; syllables come 3 to 8 a second, a swelling chord less than one)
    let quiet = floor + 0.25 * (top - floor);
    let gaps = rms.iter().filter(|r| **r < quiet).count() as f64 / rms.len() as f64;
    // a fall is a loud frame then at least two quiet ones (40 ms: a gap between syllables, not a flicker)
    let falls = rms.windows(3).filter(|w| w[0] >= quiet && w[1] < quiet && w[2] < quiet).count() as f64;
    let seconds = rms.len() as f64 / 50.0;
    gaps >= 0.15 && falls >= 1.5 * seconds
}

/// Words the voice model makes up out of noise or music, never kept as a caption: the closing words of videos it learnt
/// from, or one sound repeated ("O, o, o, o.").
pub fn looks_made_up(text: &str) -> bool {
    let words: Vec<String> = text.split(|c: char| !c.is_alphanumeric()).filter(|w| !w.is_empty()).map(str::to_lowercase).collect();
    let joined = words.join(" ");
    const MADE_UP: [&str; 8] = [
        "obrigado",
        "obrigada",
        "thank you",
        "thanks for watching",
        "tchau",
        "legendas pela comunidade amara org",
        "gracias",
        "subtitles by the amara org community",
    ];
    if MADE_UP.contains(&joined.as_str()) {
        return true;
    }
    words.len() >= 3 && words.iter().all(|w| *w == words[0])
}

/// The text of the transcriber's `--json` answer, cleaned for showing (None when there is no speech).
pub fn text_of(answer: &str) -> Option<String> {
    let v: Value = serde_json::from_str(answer.lines().last()?).ok()?;
    let t = v.get("texto")?.as_str()?.trim();
    // the model writes an ellipsis or nothing when nobody spoke
    let meaningful = t.chars().filter(|c| c.is_alphanumeric()).count() >= 2;
    (meaningful && !looks_made_up(t)).then(|| cast_core::text::escape_unsafe(&t.chars().take(400).collect::<String>()))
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

/// The WebVTT file of the cues (no owner).
#[cfg(test)]
pub fn vtt(cues: &[Cue]) -> String {
    vtt_of(cues, None)
}

/// Who a recording is, for its captions: its file's inode and the engine's start of it (`origin_ns`, one per
/// recording). A new recording at the same name is another one, even when the file system gives its file the inode the
/// old one had (ext4 does); the app restarting is not a new one.
fn identity(recording: &Path, origin_ns: u64) -> String {
    use std::os::unix::fs::MetadataExt;
    format!("{}-{origin_ns}", std::fs::metadata(recording).map(|m| m.ino()).unwrap_or(0))
}

/// The WebVTT file of the cues, with the recording's identity in a NOTE (who it belongs to, after the app restarts).
fn vtt_of(cues: &[Cue], id: Option<&str>) -> String {
    let mut out = String::from("WEBVTT\n\n");
    if let Some(i) = id {
        out.push_str(&format!("NOTE kalango-id {i}\n\n"));
    }
    for (i, c) in cues.iter().enumerate() {
        // a cue's text never ends it early: no blank lines and no "-->" inside
        let text = c.text.replace("-->", "→").lines().filter(|l| !l.trim().is_empty()).collect::<Vec<_>>().join("\n");
        out.push_str(&format!("{}\n{} --> {}\n{}\n\n", i + 1, vtt_time(c.start), vtt_time(c.end), text));
    }
    out
}

fn vtt_seconds(t: &str) -> Option<f64> {
    let mut parts = t.trim().split(':').rev();
    let (sec, min, hour) =
        (parts.next()?.parse::<f64>().ok()?, parts.next()?.parse::<f64>().ok()?, parts.next().map(|h| h.parse::<f64>().ok()).unwrap_or(Some(0.0))?);
    Some(hour * 3600.0 + min * 60.0 + sec)
}

/// The cues of a `.vtt` of ours, and the recording it was written for (None when it is not ours).
pub fn read_vtt(text: &str) -> Option<(String, Vec<Cue>)> {
    let id = text.lines().find_map(|l| l.strip_prefix("NOTE kalango-id ")).map(|i| i.trim().to_string()).filter(|i| !i.is_empty())?;
    let mut cues = Vec::new();
    for block in text.split("\n\n") {
        let mut lines = block.lines().skip_while(|l| !l.contains(" --> "));
        let Some(times) = lines.next() else { continue };
        let Some((a, b)) = times.split_once(" --> ") else { continue };
        let (Some(start), Some(end)) = (vtt_seconds(a), vtt_seconds(b)) else { continue };
        let text = lines.collect::<Vec<_>>().join("\n");
        if !text.is_empty() {
            cues.push(Cue { start, end, text });
        }
    }
    Some((id, cues))
}

/// The largest `.vtt` read back to go on with (hours of captions are far less; anything bigger is not ours to load).
const MAX_VTT_BYTES: u64 = 2 << 20;

/// The text of the `.vtt` next to a recording, to go on with it: only a regular file of at most [`MAX_VTT_BYTES`],
/// opened without following a link and without waiting (a pipe or a device there is never read).
fn read_vtt_file(path: &Path) -> Option<String> {
    use std::io::Read as _;
    let f = std::fs::OpenOptions::new().read(true).custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK).open(path).ok()?;
    let m = f.metadata().ok()?;
    if !m.is_file() || m.len() > MAX_VTT_BYTES {
        return None;
    }
    let mut text = String::new();
    f.take(MAX_VTT_BYTES).read_to_string(&mut text).ok()?;
    Some(text)
}

/// `<file>.vtt` next to a recording (`a.mp4` → `a.vtt`).
pub fn vtt_path(recording: &Path) -> PathBuf {
    recording.with_extension("vtt")
}

/// Writes the cues next to the recording: a new private file, then renamed over (never half-written, never by link).
pub fn write_vtt(recording: &Path, id: &str, cues: &[Cue]) -> std::io::Result<()> {
    let target = vtt_path(recording);
    let tmp = target.with_extension(format!("vtt.{}.tmp", std::process::id()));
    let _ = std::fs::remove_file(&tmp);
    let mut f = std::fs::OpenOptions::new().write(true).create_new(true).mode(0o600).custom_flags(libc::O_NOFOLLOW).open(&tmp)?;
    f.write_all(vtt_of(cues, Some(id)).as_bytes())?;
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
    /// When the first sample of the piece being filled was captured (CLOCK_MONOTONIC ns; None: not known).
    pub start_ns: Option<u64>,
    pub tx: async_channel::Sender<(Vec<f32>, Option<u64>)>,
}

impl cast_capture::audio::AudioSink for PieceSink {
    fn samples(&mut self, _index: usize, pcm: &[f32], _frames: usize, first_ns: i64) {
        let want = RATE * CHANNELS * PIECE_S;
        let known = u64::try_from(first_ns).ok().filter(|n| *n > 0);
        if self.buf.is_empty() {
            self.start_ns = known;
        }
        let take = (want - self.buf.len()).min(pcm.len());
        self.buf.extend_from_slice(&pcm[..take]);
        if self.buf.len() >= want {
            let full = std::mem::replace(&mut self.buf, Vec::with_capacity(want));
            let _ = self.tx.try_send((full, self.start_ns));
            self.buf.extend_from_slice(&pcm[take..]);
            // what is left starts the next piece, that much later than this buffer's first sample
            self.start_ns = known.filter(|_| !self.buf.is_empty()).map(|n| n + (take / CHANNELS) as u64 * 1_000_000_000 / RATE as u64);
        }
    }
}

/// The engine's recording now: (its file, its media seconds), or None.
/// The engine's recording now, when it is capturing: (its file, its media seconds). None with no recording, or a paused
/// one: what is said in a pause is not the recording's and is never kept.
pub fn recording_now() -> Option<Look> {
    let socket = crate::client::default_socket()?;
    let v = crate::client::call(&socket, "record.status", json!({}), Duration::from_secs(2)).ok()?;
    recording_of(&v, cast_core::clock::monotonic_ns())
}

/// A look at the engine's recording, taken at `at_ns` (CLOCK_MONOTONIC).
#[derive(Clone, Debug, PartialEq)]
pub struct Look {
    pub path: PathBuf,
    /// Its media seconds then.
    pub media_s: f64,
    /// Since when it has recorded without a pause (its start or its last resume).
    pub running_since_ns: u64,
    /// The engine's start of this recording (one per recording: who its captions belong to).
    pub origin_ns: u64,
    pub at_ns: u64,
}

/// [`recording_now`] from a `record.status` answer: None when nothing records, it is paused, or the answer does not
/// say since when it runs (then nothing heard can be placed in it).
pub fn recording_of(v: &Value, at_ns: u64) -> Option<Look> {
    if v["recording"] != json!(true) || v["paused"] == json!(true) {
        return None;
    }
    Some(Look {
        path: PathBuf::from(v["path"].as_str().filter(|p| !p.is_empty())?),
        media_s: v["duration_s"].as_f64().filter(|d| d.is_finite() && *d >= 0.0)?,
        running_since_ns: v["running_since_ns"].as_u64().filter(|n| *n > 0)?,
        origin_ns: v["origin_ns"].as_u64().filter(|n| *n > 0)?,
        at_ns,
    })
}

/// Where in the recording a piece that began at `start_ns` goes: only when the recording ran without a pause through
/// all of it (started or resumed before its first sample, with a margin, and still running at the look). The
/// microphone's 4 s know nothing of pauses: what was said in a pause, or before the recording, is never kept.
pub fn place(look: &Look, start_ns: Option<u64>) -> Option<f64> {
    const MARGIN_NS: u64 = 250_000_000;
    let start = start_ns?;
    if look.running_since_ns.saturating_add(MARGIN_NS) > start || start > look.at_ns {
        return None;
    }
    Some((look.media_s - (look.at_ns - start) as f64 / 1e9).max(0.0))
}

/// "Atraso da legenda": how far behind the speech the text comes.
pub fn delay_text(took: Duration) -> String {
    trf("Caption delay {s} s", &[("s", format!("{:.1}", PIECE_S as f64 + took.as_secs_f64()).replace('.', ","))])
}

/// Why captions cannot start, for the page.
pub fn unavailable() -> &'static str {
    tr("The local voice model (kalango-agente) is not installed here: captions need it.")
}

/// Who hears a caption: its recording, its moment in it and its text.
type Listener = Box<dyn Fn(&Path, f64, &str)>;

thread_local! {
    /// Who wants each caption said during a recording (the Director): its moment in the recording and its text.
    static LISTENERS: std::cell::RefCell<Vec<Listener>> = const { std::cell::RefCell::new(Vec::new()) };
    /// Whether the captions are on (the microphone is being read).
    static ON: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// Each caption said during a recording goes to `f` too (on the GTK thread), with the recording it is in.
pub fn on_line(f: impl Fn(&Path, f64, &str) + 'static) {
    LISTENERS.with(|l| l.borrow_mut().push(Box::new(f)));
}

pub(crate) fn tell(recording: &Path, at_s: f64, text: &str) {
    LISTENERS.with(|l| {
        for f in l.borrow().iter() {
            f(recording, at_s, text);
        }
    });
}

/// Whether the captions are on.
pub fn listening() -> bool {
    ON.with(|o| o.get())
}

/// The cues written so far, per recording (its path and its identity): turning the captions off and on again (a new
/// language) goes on with the same file, and a new recording at the same name (a new file) starts a new one.
static CUES: std::sync::Mutex<Option<(PathBuf, String, Vec<Cue>)>> = std::sync::Mutex::new(None);

/// Adds `cue` to the captions of the recording `id` ([`identity`]) and writes its `.vtt` again.
fn add_cue(recording: &Path, id: &str, cue: Cue) -> std::io::Result<()> {
    let mut slot = CUES.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    if !slot.as_ref().is_some_and(|(p, i, _)| p == recording && i == id) {
        // the app may have restarted while the recording went on: its .vtt (ours, for this very recording) goes on
        let earlier = read_vtt_file(&vtt_path(recording)).and_then(|t| read_vtt(&t)).filter(|(i, _)| i == id).map(|(_, c)| c);
        *slot = Some((recording.to_path_buf(), id.to_string(), earlier.unwrap_or_default()));
    }
    let Some((_, _, cues)) = slot.as_mut() else { return Ok(()) };
    cues.push(cue);
    write_vtt(recording, id, cues)
}

/// One piece of the microphone (its first sample captured at `start_ns`): transcribed only when it sounds like speech;
/// its caption goes to the `.vtt` (when asked) and to the page, at its moment in the recording. `recording` looks at the
/// recording now (None: none, or paused); the piece is kept in it only when it ran without a pause through all of the
/// piece ([`place`]). `transcribe` is the model.
fn process_piece(
    piece: &[f32],
    start_ns: Option<u64>,
    recording: impl FnOnce() -> Option<Look>,
    transcribe: impl FnOnce(&[f32]) -> Result<(Option<String>, Duration), String>,
    write_vtt_on: bool,
) -> Option<Heard> {
    if !is_speech_like(piece) {
        return None;
    }
    let kept = recording().and_then(|look| place(&look, start_ns).map(|at| (identity(&look.path, look.origin_ns), look.path, at)));
    Some(match transcribe(piece) {
        Ok((text, took)) => {
            if let (Some(t), Some((id, path, at)), true) = (&text, &kept, write_vtt_on) {
                let _ = add_cue(path, id, Cue { start: *at, end: at + PIECE_S as f64, text: t.clone() });
            }
            Heard { kept: kept.map(|(_, path, at)| (path, at)), text, took, error: None }
        }
        Err(e) => Heard { kept: None, text: None, took: Duration::ZERO, error: Some(e) },
    })
}

/// What the worker tells the page about a piece.
struct Heard {
    /// The recording it was said in and where (seconds), when it is kept there.
    kept: Option<(PathBuf, f64)>,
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
            let (piece_tx, piece_rx) = async_channel::bounded::<(Vec<f32>, Option<u64>)>(1);
            let sink = PieceSink { buf: Vec::with_capacity(RATE * CHANNELS * PIECE_S), start_ns: None, tx: piece_tx };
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
                while let Ok((piece, start_ns)) = piece_rx.recv_blocking() {
                    let Some(heard) = process_piece(&piece, start_ns, recording_now, |p| transcribe(&bin, p, &lang), write_vtt_on) else {
                        continue;
                    };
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
                    if let (Some(t), Some((path, at))) = (&h.text, &h.kept) {
                        tell(path, *at, t);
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
            Some(S),
            || None,
            |_| {
                asked.set(asked.get() + 1);
                Ok((Some("x".into()), Duration::ZERO))
            },
            false,
        );
        assert!(r.is_none() && asked.get() == 0, "never asked");
    }

    /// Music and steady sounds never go to the model; what the model makes up out of noise is never a caption.
    #[test]
    fn music_and_made_up_words_are_not_captions() {
        // a chord whose loudness swells and fades slowly (no gaps between syllables)
        let chord: Vec<f32> = (0..RATE * PIECE_S)
            .flat_map(|i| {
                let t = i as f32 / RATE as f32;
                let env = 0.6 + 0.4 * (t * 0.7 * std::f32::consts::TAU).sin();
                let v = ((t * 262.0 * std::f32::consts::TAU).sin()
                    + (t * 330.0 * std::f32::consts::TAU).sin()
                    + (t * 392.0 * std::f32::consts::TAU).sin())
                    * 0.1
                    * env;
                [v, v]
            })
            .collect();
        assert!(!is_speech_like(&chord), "music");
        assert!(is_speech_like(&syllables()));
        for t in ["Obrigado.", "O, o, o, o.", "Thank you.", "Thanks for watching!"] {
            assert!(text_of(&json!({"texto": t}).to_string()).is_none(), "{t}");
        }
        assert_eq!(text_of(&json!({"texto": "Obrigado a todos que vieram hoje"}).to_string()).as_deref(), Some("Obrigado a todos que vieram hoje"));
    }

    /// Steady noise (a fan, white or pink) is never speech; syllables over it, 10 dB above, are; a swelling chord under
    /// syllables at -12 dB does not hide them.
    #[test]
    fn speech_over_noise_or_music_is_speech() {
        let mut seed = 7u64;
        let mut noise = || {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            (seed >> 11) as f32 / (1u64 << 53) as f32 * 2.0 - 1.0
        };
        let rms = |v: &[f32]| (v.iter().map(|x| x * x).sum::<f32>() / v.len() as f32).sqrt();
        let speech = syllables();
        let white: Vec<f32> = (0..speech.len()).map(|_| noise()).collect();
        let scale = |v: &[f32], to: f32| -> Vec<f32> {
            let k = to / rms(v);
            v.iter().map(|x| x * k).collect()
        };
        let white = scale(&white, rms(&speech) / 10f32.powf(10.0 / 20.0));
        assert!(!is_speech_like(&scale(&white, 0.05)), "noise alone");
        let mix: Vec<f32> = speech.iter().zip(&white).map(|(a, b)| a + b).collect();
        assert!(is_speech_like(&mix), "syllables 10 dB over white noise");
        // louder noise, 6 dB below: the gaps are measured against the piece's own floor, not against its loudness
        let loud = scale(&white, rms(&speech) / 10f32.powf(6.0 / 20.0));
        let mix: Vec<f32> = speech.iter().zip(&loud).map(|(a, b)| a + b).collect();
        assert!(is_speech_like(&mix), "syllables 6 dB over white noise");
        let chord: Vec<f32> = (0..RATE * PIECE_S)
            .flat_map(|i| {
                let t = i as f32 / RATE as f32;
                let env = 0.6 + 0.4 * (t * 0.7 * std::f32::consts::TAU).sin();
                let v = ((t * 262.0 * std::f32::consts::TAU).sin() + (t * 392.0 * std::f32::consts::TAU).sin()) * env;
                [v, v]
            })
            .collect();
        let chord = scale(&chord, rms(&speech) / 10f32.powf(12.0 / 20.0));
        assert!(!is_speech_like(&scale(&chord, 0.1)), "the music alone");
        let mix: Vec<f32> = speech.iter().zip(&chord).map(|(a, b)| a + b).collect();
        assert!(is_speech_like(&mix), "syllables over music at -12 dB");
    }

    /// Real recorded speech (raw float stereo 48 kHz in KALANGO_CAST_FALA, e.g. the sound theme's spoken channel names)
    /// is taken as speech, alone and over noise 10 dB below it, and the voice model writes it.
    #[test]
    #[ignore = "needs a recording of speech: KALANGO_CAST_FALA (and KALANGO_AGENTE for the model)"]
    fn real_speech_is_taken_and_written() {
        let raw = std::fs::read(std::env::var("KALANGO_CAST_FALA").expect("KALANGO_CAST_FALA")).unwrap();
        let pcm: Vec<f32> = raw.chunks_exact(4).map(|b| f32::from_le_bytes([b[0], b[1], b[2], b[3]])).collect();
        assert!(is_speech_like(&pcm), "real speech is speech");
        let rms = |v: &[f32]| (v.iter().map(|x| x * x).sum::<f32>() / v.len() as f32).sqrt();
        let (mut seed, k) = (11u64, rms(&pcm) / 10f32.powf(10.0 / 20.0) * 3f32.sqrt());
        let noisy: Vec<f32> = pcm
            .iter()
            .map(|x| {
                seed ^= seed << 13;
                seed ^= seed >> 7;
                seed ^= seed << 17;
                x + ((seed >> 11) as f32 / (1u64 << 53) as f32 * 2.0 - 1.0) * k
            })
            .collect();
        assert!(is_speech_like(&noisy), "real speech 10 dB over white noise");
        // pink noise (Paul Kellet's filter) 10 dB below, and a swelling chord 12 dB below
        let (mut b0, mut b1, mut b2) = (0f32, 0f32, 0f32);
        let pink: Vec<f32> = pcm
            .iter()
            .map(|_| {
                seed ^= seed << 13;
                seed ^= seed >> 7;
                seed ^= seed << 17;
                let w = (seed >> 11) as f32 / (1u64 << 53) as f32 * 2.0 - 1.0;
                b0 = 0.99765 * b0 + w * 0.0990460;
                b1 = 0.96300 * b1 + w * 0.2965164;
                b2 = 0.57000 * b2 + w * 1.0526913;
                b0 + b1 + b2 + w * 0.1848
            })
            .collect();
        let k = rms(&pcm) / 10f32.powf(10.0 / 20.0) / rms(&pink);
        let mix: Vec<f32> = pcm.iter().zip(&pink).map(|(a, b)| a + b * k).collect();
        assert!(is_speech_like(&mix), "real speech 10 dB over pink noise");
        let chord: Vec<f32> = (0..pcm.len())
            .map(|i| {
                let t = (i / CHANNELS) as f32 / RATE as f32;
                let env = 0.6 + 0.4 * (t * 0.7 * std::f32::consts::TAU).sin();
                ((t * 262.0 * std::f32::consts::TAU).sin() + (t * 330.0 * std::f32::consts::TAU).sin() + (t * 392.0 * std::f32::consts::TAU).sin())
                    * env
            })
            .collect();
        let k = rms(&pcm) / 10f32.powf(12.0 / 20.0) / rms(&chord);
        let mix: Vec<f32> = pcm.iter().zip(&chord).map(|(a, b)| a + b * k).collect();
        assert!(is_speech_like(&mix), "real speech over music 12 dB below");
        assert!(!is_speech_like(&chord.iter().map(|c| c * k).collect::<Vec<_>>()), "the music alone");
        assert!(!is_speech_like(&pink.iter().map(|c| c * k).collect::<Vec<_>>()), "the noise alone");
        if let Some(bin) = transcriber() {
            let (text, took) = transcribe(&bin, &pcm, "en").unwrap();
            eprintln!("texto: {text:?} em {took:?}");
            assert!(text.is_some(), "the model writes it");
        }
    }

    const S: u64 = 1_000_000_000;

    /// A look at "/v/a.mp4": recording since `since` s (its start or last resume), `media` s in, taken at `at` s.
    fn look(since: f64, media: f64, at: f64) -> Look {
        let ns = |t: f64| (t * S as f64) as u64;
        Look { path: PathBuf::from("/v/a.mp4"), media_s: media, running_since_ns: ns(since), origin_ns: ns(1.0), at_ns: ns(at) }
    }

    /// A piece is kept only when the recording ran without a pause through all of it, whatever came before (no earlier
    /// look needed: the first piece of speech after silence, after a resume or after the app restarted is kept), and its
    /// moment is where its first sample was.
    #[test]
    fn a_piece_is_kept_only_when_the_recording_ran_through_it() {
        // recording since 10 s, 20 s in at the look (30 s)
        let l = look(10.0, 20.0, 30.0);
        assert_eq!(place(&l, Some(20 * S)), Some(10.0), "its moment is its first sample's");
        assert_eq!(place(&l, Some(10 * S + S / 10)), None, "began right at the resume: within the margin, not kept");
        assert_eq!(place(&l, Some(9 * S)), None, "began before the recording ran (a pause ended, or it started, inside)");
        assert_eq!(place(&l, None), None, "when it began is not known");
        assert_eq!(place(&l, Some(31 * S)), None, "after the look");
        // the first piece of speech, with no look before it (silence before, the app just restarted): kept
        let say = |since: f64, media: f64, at: f64, start: f64, text: &str| {
            process_piece(
                &syllables(),
                Some((start * S as f64) as u64),
                || Some(look(since, media, at)),
                |_| Ok((Some(text.into()), Duration::ZERO)),
                false,
            )
            .unwrap()
        };
        assert_eq!(say(10.0, 20.0, 30.0, 26.0, "primeira").kept, Some((PathBuf::from("/v/a.mp4"), 16.0)));
        // said in a pause (27 s to 32 s) and looked at late (the model took long): the resume is after its start
        assert!(say(32.0, 21.0, 35.0, 26.0, "a senha é 1234").kept.is_none(), "not told to the Director nor written");
        // paused at the look: nowhere to keep it
        let h = process_piece(&syllables(), Some(26 * S), || None, |_| Ok((Some("segredo".into()), Duration::ZERO)), true).unwrap();
        assert!(h.kept.is_none());
        assert_eq!(h.text.as_deref(), Some("segredo"), "shown on the page, never kept");
    }

    /// The app restarted while the recording went on: its .vtt goes on (it says which file it belongs to).
    #[test]
    fn the_captions_go_on_after_the_app_restarts() {
        let dir = std::env::temp_dir().join(format!("kalango-cast-vtt-restart-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let rec = dir.join("r.mp4");
        std::fs::write(&rec, b"rec").unwrap();
        let id = identity(&rec, 77);
        write_vtt(&rec, &id, &[Cue { start: 0.0, end: 4.0, text: "primeira".into() }]).unwrap();
        // what the app knew is gone (a new process): the file on disk says it is this recording's
        *CUES.lock().unwrap() = None;
        add_cue(&rec, &id, Cue { start: 4.0, end: 8.0, text: "segunda".into() }).unwrap();
        let text = std::fs::read_to_string(vtt_path(&rec)).unwrap();
        assert!(text.contains("primeira") && text.contains("segunda"), "{text}");
        let (_, cues) = read_vtt(&text).unwrap();
        assert_eq!(cues.iter().map(|c| c.text.as_str()).collect::<Vec<_>>(), ["primeira", "segunda"]);
        assert_eq!((cues[1].start, cues[1].end), (4.0, 8.0));
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// What the engine's status says: a recording, since when it runs, and who it is; paused or not saying since when
    /// it runs, nothing heard can be placed in it.
    #[test]
    fn what_is_said_in_a_pause_is_never_kept() {
        let v = json!({"recording": true, "paused": false, "path": "/v/a.mp4", "duration_s": 12.0, "running_since_ns": 5, "origin_ns": 3});
        assert_eq!(recording_of(&v, 9), Some(Look { path: PathBuf::from("/v/a.mp4"), media_s: 12.0, running_since_ns: 5, origin_ns: 3, at_ns: 9 }));
        let mut paused = v.clone();
        paused["paused"] = json!(true);
        assert_eq!(recording_of(&paused, 9), None);
        let mut unknown = v.clone();
        unknown.as_object_mut().unwrap().remove("running_since_ns");
        assert_eq!(recording_of(&unknown, 9), None, "an engine that does not say since when it runs: fails closed");
        assert_eq!(recording_of(&json!({"recording": false}), 9), None);
    }

    /// The `.vtt` read back to go on with is only a regular file of ours, never through a link, never a pipe (that
    /// would hold the worker), never a huge one.
    #[test]
    fn the_vtt_read_back_is_a_small_regular_file() {
        let dir = std::env::temp_dir().join(format!("kalango-cast-vtt-read-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let outside = dir.join("outside.vtt");
        std::fs::write(&outside, vtt_of(&[Cue { start: 0.0, end: 4.0, text: "de fora".into() }], Some("1-2"))).unwrap();
        let link = dir.join("link.vtt");
        std::os::unix::fs::symlink(&outside, &link).unwrap();
        assert!(read_vtt_file(&outside).is_some());
        assert!(read_vtt_file(&link).is_none(), "a link is not followed");
        let fifo = dir.join("fifo.vtt");
        let c = std::ffi::CString::new(fifo.as_os_str().as_encoded_bytes()).unwrap();
        // SAFETY: a valid NUL-terminated path; mkfifo only creates the node
        assert_eq!(unsafe { libc::mkfifo(c.as_ptr(), 0o600) }, 0);
        let t0 = Instant::now();
        assert!(read_vtt_file(&fifo).is_none(), "a pipe is not read");
        assert!(t0.elapsed() < Duration::from_secs(1), "nor waited for");
        let big = dir.join("big.vtt");
        std::fs::write(&big, vec![b'a'; (MAX_VTT_BYTES + 1) as usize]).unwrap();
        assert!(read_vtt_file(&big).is_none(), "too big to be ours");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn the_captions_go_on_in_the_same_file_and_a_new_recording_starts_its_own() {
        use std::os::unix::fs::PermissionsExt;
        let dir = std::env::temp_dir().join(format!("kalango-cast-vtt-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let rec = dir.join("a.mp4");
        std::fs::write(&rec, b"one").unwrap();
        // recording since it started (origin), each piece placed at its first sample
        let origin = std::cell::Cell::new(S);
        let say = |t: &str, at: f64| {
            let (o, start) = (origin.get(), origin.get() + (at * S as f64) as u64);
            let l = Look { path: rec.clone(), media_s: at + 4.0, running_since_ns: o, origin_ns: o, at_ns: start + 4 * S };
            process_piece(&syllables(), Some(start), || Some(l), |_| Ok((Some(t.to_string()), Duration::ZERO)), true).unwrap()
        };
        std::fs::remove_file(vtt_path(&rec)).ok();
        *CUES.lock().unwrap() = None;
        let h = say("primeira", 4.0);
        assert_eq!(h.kept, Some((rec.clone(), 4.0)), "the first piece is kept (no earlier look needed)");
        // the captions turned off and on again (a new worker): the file goes on
        say("segunda", 8.0);
        let text = std::fs::read_to_string(vtt_path(&rec)).unwrap();
        assert!(text.contains("primeira") && text.contains("segunda"), "{text}");
        assert_eq!(std::fs::metadata(vtt_path(&rec)).unwrap().permissions().mode() & 0o777, 0o600);
        // a new recording at that name, its file with the very inode the old one had (ext4 gives it back): its own
        // captions, and the app restarting meanwhile does not mix them either
        let ino = |p: &Path| std::os::unix::fs::MetadataExt::ino(&std::fs::metadata(p).unwrap());
        let before = ino(&rec);
        std::fs::OpenOptions::new().write(true).truncate(true).open(&rec).unwrap().write_all(b"two").unwrap();
        assert_eq!(ino(&rec), before, "the same inode");
        origin.set(900 * S);
        *CUES.lock().unwrap() = None;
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
        let mut s = PieceSink { buf: Vec::new(), start_ns: None, tx };
        let chunk = vec![0.1f32; 960 * 2];
        // 20 ms buffers, the first captured at 5 s
        let at = |k: u64| (5 * S + k * 20_000_000) as i64;
        for k in 0..199 {
            s.samples(0, &chunk, 960, at(k));
        }
        assert!(rx.try_recv().is_err(), "under 4 s");
        s.samples(0, &chunk, 960, at(199));
        let (piece, start) = rx.try_recv().unwrap();
        assert_eq!(piece.len(), RATE * CHANNELS * PIECE_S);
        assert_eq!(start, Some(5 * S), "the moment of its first sample");
        // a buffer that crosses into the next piece: that one starts where its part of the buffer does
        let long = vec![0.1f32; 1440 * 2];
        for k in 0..133 {
            s.samples(0, &long, 1440, (9 * S + k * 30_000_000) as i64);
        }
        s.samples(0, &long, 1440, (9 * S + 133 * 30_000_000) as i64);
        let (_, start) = rx.try_recv().unwrap();
        assert_eq!(start, Some(9 * S));
        assert_eq!(s.start_ns, Some(9 * S + 4 * S), "the rest of the last buffer begins the next piece");
        // an unknown moment stays unknown (that piece is never placed in a recording)
        let mut u = PieceSink { buf: Vec::new(), start_ns: Some(1), tx: async_channel::bounded(1).0 };
        u.samples(0, &chunk, 960, 0);
        assert_eq!(u.start_ns, None);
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
