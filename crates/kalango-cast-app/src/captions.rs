//! Live captions (design "Legendas ao vivo"): the microphone, 4 seconds at a time, transcribed by the local voice model
//! (LFM3-Audio through `kalango-agente transcrever`, the same as the system's dictation; nothing leaves the computer).
//! The text shows on the page as it comes; while Kalango Cast records, each piece is also a cue of `<file>.vtt` next to
//! the recording, at the recording's media time. The microphone is read only while captions are on; each piece of
//! sound lives in the person's private runtime folder only until it is transcribed. A scene's captions layer burns
//! each line into the video ([`crate::caption_layer`]).
//!
//! The microphone is the default input, or the PipeWire source named by `KALANGO_CAST_CAPTIONS_SOURCE` (a test's
//! virtual source): a source named that is not there is never replaced by the default one.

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

/// The microphone the captions read: the default input, or the PipeWire source `$KALANGO_CAST_CAPTIONS_SOURCE` names.
fn captions_source() -> Option<String> {
    std::env::var("KALANGO_CAST_CAPTIONS_SOURCE").ok().filter(|s| !s.trim().is_empty())
}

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

/// Whether a piece sounds like someone speaking ([`crate::voice`]): only then it goes to the voice model, which would
/// otherwise write words out of silence, a notification, a melody or a drum ("Obrigado.", "Okay, okay.") and spend the
/// GPU for nothing.
pub fn is_speech_like(pcm: &[f32]) -> bool {
    crate::voice::is_speech(pcm)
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
    // the name of a sound instead of words said (the model describing music, a song, applause…)
    const SOUND_NAMES: [&str; 10] = ["música", "musica", "music", "singing", "sighs", "applause", "aplausos", "laughter", "risos", "instrumental"];
    if SOUND_NAMES.contains(&joined.as_str()) {
        return true;
    }
    // more words than anyone says in one piece
    if words.len() > 12 * PIECE_S {
        return true;
    }
    // hesitation sounds only ("So uhm, uh, uh…"), or one short syllable over and over ("Hehehehe")
    const FILLER: [&str; 24] = [
        "uh", "uhm", "um", "umm", "hm", "hmm", "ah", "eh", "ehh", "hã", "ã", "é", "he", "ha", "la", "so", "beep", "bip", "ding", "dong", "plim",
        "tum", "pá", "tic",
    ];
    let fillers = words.iter().filter(|w| FILLER.contains(&w.as_str())).count();
    if !words.is_empty() && fillers * 10 >= words.len() * 6 {
        return true;
    }
    let repeated = |w: &str| {
        let c: Vec<char> = w.chars().collect();
        c.len() >= 6 && (1..=3).any(|n| c.len() % n == 0 && c.chunks(n).all(|k| k == &c[..n]))
    };
    if words.iter().any(|w| repeated(w)) {
        return true;
    }
    // a code made of letters and digits ("RKA4JL"): what a model writes out of a sound, not something said
    if words.iter().any(|w| w.chars().count() >= 5 && w.chars().any(|c| c.is_ascii_digit()) && w.chars().filter(|c| c.is_alphabetic()).count() >= 3) {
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
        // a cue's text never ends it early (no blank lines, no "-->"), and is text, never markup: "&" and "<" (and ">")
        // escaped as WebVTT asks ("P&D" and "<3" would otherwise be broken tags and entities)
        let text = c.text.replace("-->", "→").lines().filter(|l| !l.trim().is_empty()).collect::<Vec<_>>().join("\n");
        let text = text.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;");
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
        // the text as it was said (what was escaped on writing, back)
        let text = lines.collect::<Vec<_>>().join("\n").replace("&lt;", "<").replace("&gt;", ">").replace("&amp;", "&");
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
    // a .vtt already there that Kalango Cast did not write (the person's, or another program's) is never replaced; one of
    // ours (an earlier recording at this name) is, and a link there is replaced itself, never followed
    if std::fs::symlink_metadata(&target).is_ok_and(|m| m.is_file()) && read_vtt_file(&target).and_then(|t| read_vtt(&t)).is_none() {
        return Err(std::io::Error::new(std::io::ErrorKind::AlreadyExists, tr("A .vtt that is not this recording's is already there")));
    }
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
    // one pace for the app: there is one model, whoever asks it
    static PACE: std::sync::Mutex<Pace> = std::sync::Mutex::new(Pace::new());
    transcribe_with(dir, bin, pcm, language, &PACE)
}

/// [`transcribe_in`] with the model's pace in `pace`.
fn transcribe_with(dir: &Path, bin: &Path, pcm: &[f32], language: &str, pace: &std::sync::Mutex<Pace>) -> Result<(Option<String>, Duration), String> {
    use std::os::unix::fs::DirBuilderExt;
    std::fs::DirBuilder::new().recursive(true).mode(0o700).create(dir).map_err(|e| e.to_string())?;
    // one file per piece (a worker that ended late never removes the next one's)
    static PIECE: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let n = PIECE.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let file = dir.join(format!("legenda-{}-{n}.wav", std::process::id()));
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
    let within = pace.lock().unwrap_or_else(std::sync::PoisonError::into_inner).within();
    let out = run_within(
        std::process::Command::new(bin)
            .args(["--json", "transcrever"])
            .arg(&file)
            .env("LANG", locale_for(language))
            .env("LC_ALL", locale_for(language))
            .stdin(std::process::Stdio::null()),
        within,
    );
    match &out {
        Ok((true, _, _)) => pace.lock().unwrap_or_else(std::sync::PoisonError::into_inner).answered(t0.elapsed()),
        // it failed (its server crashed, or could not start): it may be starting again, so the next piece waits as a
        // cold one does (a model cut for running on is still loaded: that stays warm)
        Ok((false, _, _)) => pace.lock().unwrap_or_else(std::sync::PoisonError::into_inner).failed(),
        Err(_) => {}
    }
    let _ = std::fs::remove_file(&file);
    let (ok, stdout, stderr) = out?;
    if !ok {
        return Err(String::from_utf8_lossy(&stderr).lines().last().unwrap_or_default().chars().take(200).collect());
    }
    Ok((text_of(&String::from_utf8_lossy(&stdout)), t0.elapsed()))
}

/// The longest the voice model may take for one piece, however slow it has been: a piece it cannot do in that time is
/// given up (the worker goes on with the next one).
const TRANSCRIBE_WITHIN: Duration = Duration::from_secs(20);
/// The first piece's, while the model may still be loading (up to two minutes, cold).
const COLD_WITHIN: Duration = Duration::from_secs(150);
/// The shortest: a piece and a half. A piece's answer given up by then leaves the worker free before the second piece
/// after it comes (the one right after waits for it): what was said meanwhile is not lost behind an answer that runs on.
const RUNAWAY_WITHIN: Duration = Duration::from_millis(PIECE_S as u64 * 1500);

/// How long the voice model has been taking, and so how long the next piece may take. An answer that runs on (the
/// model repeating one sound until it fills its context, over a minute) is cut at three times the slowest of the last
/// answers, at least [`RUNAWAY_WITHIN`]: on a GPU (answers under 2 s) that is 6 s, and no piece after it is dropped; a
/// slower computer gets the room its answers need.
#[derive(Debug)]
struct Pace {
    /// It answered once: it is loaded.
    warm: bool,
    /// The last answers' times (not the first one's, which may include loading the model).
    recent: std::collections::VecDeque<Duration>,
}

impl Pace {
    const fn new() -> Self {
        Pace { warm: false, recent: std::collections::VecDeque::new() }
    }

    /// How long the next piece may take.
    fn within(&self) -> Duration {
        if !self.warm {
            return COLD_WITHIN;
        }
        let slowest = self.recent.iter().max().copied().unwrap_or_default();
        (slowest * 3).clamp(RUNAWAY_WITHIN, TRANSCRIBE_WITHIN)
    }

    /// The model failed: back to cold (it may be loading again).
    fn failed(&mut self) {
        self.warm = false;
        self.recent.clear();
        EARLY_EVERY.store(0, std::sync::atomic::Ordering::Relaxed);
    }

    /// The model answered a piece in `took`.
    fn answered(&mut self, took: Duration) {
        if self.warm {
            self.recent.push_back(took);
            if self.recent.len() > 8 {
                self.recent.pop_front();
            }
        }
        self.warm = true;
        EARLY_EVERY.store(self.early_every(), std::sync::atomic::Ordering::Relaxed);
    }

    /// How often to look early at this pace: only once the model showed, a few times over, that it keeps up (never on
    /// the cold answer alone), as quick as its slowest recent answer.
    fn early_every(&self) -> usize {
        if !self.warm || self.recent.len() < EARLY_AFTER {
            return 0;
        }
        early_every_for(self.recent.iter().max().copied().unwrap_or_default())
    }
}

/// How often (seconds) the capture takes an early look at what was just said, between two pieces: every second while
/// the model answers within [`EARLY_EACH_SECOND`], every two within [`EARLY_HALF_WAY`], never when it is slower (the
/// pieces, which go to the `.vtt`, always come first). 0: none (the model cold, failing or slow).
static EARLY_EVERY: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
const EARLY_EACH_SECOND: Duration = Duration::from_millis(450);
/// How many warm answers the model gives before the first early look (its pace is known by then).
const EARLY_AFTER: usize = 2;
const EARLY_HALF_WAY: Duration = Duration::from_millis(1000);

/// [`EARLY_EVERY`] for a model whose slowest recent answer took `slowest`.
fn early_every_for(slowest: Duration) -> usize {
    if slowest <= EARLY_EACH_SECOND {
        1
    } else if slowest <= EARLY_HALF_WAY {
        2
    } else {
        0
    }
}

/// How often the capture takes an early look now (seconds; 0: none).
pub fn early_every() -> usize {
    EARLY_EVERY.load(std::sync::atomic::Ordering::Relaxed)
}

/// Runs `cmd` for at most `within` (killed past it), reading at most 64 KiB of each of its outputs as it goes (a model
/// that writes on and on never fills a pipe and holds it). (success, stdout, stderr).
pub(crate) fn run_within(cmd: &mut std::process::Command, within: Duration) -> Result<(bool, Vec<u8>, Vec<u8>), String> {
    run_watched(cmd, within, COLD_WITHIN)
}

/// Whether a program's error output says it is starting something: kalango-agente writes a status line ("· starting
/// the voice model…", in the person's language) only when the model it needs is not running and it starts it.
fn says_starting(err: &[u8]) -> bool {
    const STATUS: &[u8] = "· ".as_bytes();
    err.starts_with(STATUS) || err.windows(STATUS.len() + 1).any(|w| w[0] == b'\n' && &w[1..] == STATUS)
}

/// [`run_within`], given `starting` instead of `within` once the program says it is starting the model ([`says_starting`]):
/// a model that loads is never killed halfway (that left its server running with nobody to stop it, and the next piece
/// started another).
fn run_watched(cmd: &mut std::process::Command, within: Duration, starting: Duration) -> Result<(bool, Vec<u8>, Vec<u8>), String> {
    use std::io::Read as _;
    use std::process::Stdio;
    use std::sync::atomic::{AtomicBool, Ordering};
    // (the input is the caller's to set: none for the voice model, the question for the Director)
    let mut child = cmd.stdout(Stdio::piped()).stderr(Stdio::piped()).spawn().map_err(|e| e.to_string())?;
    let read = |r: Option<Box<dyn std::io::Read + Send>>, status: Option<std::sync::Arc<AtomicBool>>| {
        std::thread::spawn(move || {
            let mut out = Vec::new();
            if let Some(r) = r {
                let mut r = r.take(64 << 10);
                let mut chunk = [0u8; 4096];
                loop {
                    match r.read(&mut chunk) {
                        Ok(0) => break,
                        Ok(n) => {
                            out.extend_from_slice(&chunk[..n]);
                            if let Some(s) = status.as_ref().filter(|_| says_starting(&out)) {
                                s.store(true, Ordering::Release);
                            }
                        }
                        Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
                        Err(_) => break,
                    }
                }
                // the rest is read and dropped, so the program never blocks on a full pipe
                let _ = std::io::copy(&mut r.into_inner(), &mut std::io::sink());
            }
            out
        })
    };
    let loading = std::sync::Arc::new(AtomicBool::new(false));
    let out = read(child.stdout.take().map(|o| Box::new(o) as Box<dyn std::io::Read + Send>), None);
    let err = read(child.stderr.take().map(|o| Box::new(o) as Box<dyn std::io::Read + Send>), Some(loading.clone()));
    let t0 = Instant::now();
    let limit = || if loading.load(Ordering::Acquire) { within.max(starting) } else { within };
    let status = loop {
        match child.try_wait() {
            Ok(Some(s)) => break Some(s),
            Ok(None) if t0.elapsed() < limit() => std::thread::sleep(Duration::from_millis(20)),
            _ => {
                let _ = child.kill();
                let _ = child.wait();
                break None;
            }
        }
    };
    let (out, err) = (out.join().unwrap_or_default(), err.join().unwrap_or_default());
    match status {
        Some(s) => Ok((s.success(), out, err)),
        None => Err(trf("The voice model took longer than {s} s for one piece", &[("s", limit().as_secs().to_string())])),
    }
}

/// The worker's rest: pieces the model wasted one after another (an answer cut for running on, nothing usable, a
/// failure) mean a sound the gate let through that is not speech (a game's engine, a siren): the GPU is not kept busy
/// on it. After two in a row the next piece is skipped, after three the next two, then four (16 s) at most; a caption
/// ends the rest.
#[derive(Debug, Default)]
struct Rest {
    wasted: u32,
    skip: u32,
}

impl Rest {
    /// Whether pieces are being skipped now (an early look is not taken then either).
    fn resting(&self) -> bool {
        self.skip > 0
    }

    /// Whether this piece is skipped.
    fn skips(&mut self) -> bool {
        let skip = self.skip > 0;
        self.skip = self.skip.saturating_sub(1);
        skip
    }

    /// What the model made of a piece.
    fn heard(&mut self, h: &Heard) {
        if h.text.is_some() {
            *self = Rest::default();
            return;
        }
        self.wasted += 1;
        if self.wasted >= 2 {
            self.skip = (1u32 << (self.wasted - 2).min(2)).min(4);
        }
    }
}

/// What the capture hands the caption worker, with when its first sample was captured (CLOCK_MONOTONIC ns).
#[derive(Debug)]
pub enum Window {
    /// A piece of [`PIECE_S`] seconds: its caption goes to the `.vtt`, the history, the Director and on screen.
    Piece(Vec<f32>, Option<u64>),
    /// An early look at the last [`PIECE_S`] seconds, taken between two pieces ([`early_every`]): its text only puts
    /// what was just said on screen and in the video sooner (never written down: the piece that holds it is).
    Early(Vec<f32>),
}

/// How many windows may wait for the worker: a piece always finds room behind an early look (an early look is only
/// taken when none waits).
pub const WINDOWS_WAITING: usize = 2;

/// Collects the microphone into pieces of [`PIECE_S`] seconds, and between two pieces takes early looks at the last
/// [`PIECE_S`] seconds (on the capture thread: buffers reused, a full piece or a look is handed over; if the worker is
/// still busy with two windows the piece is dropped rather than piling up, and a look is taken only when none waits).
pub struct PieceSink {
    pub buf: Vec<f32>,
    /// When the first sample of the piece being filled was captured (CLOCK_MONOTONIC ns; None: not known).
    pub start_ns: Option<u64>,
    pub tx: async_channel::Sender<Window>,
    /// The windows the worker is done with, filled again (a piece is 1,5 MB: never allocated anew in steady state).
    pub back: std::sync::mpsc::Receiver<Vec<f32>>,
    /// The piece before (an early look ends with its last part) and when it began.
    pub prev: Vec<f32>,
    pub prev_start_ns: Option<u64>,
    /// The seconds of this piece an early look was taken at so far.
    pub looked: usize,
    /// How often to look early ([`early_every`]'s, as quick as the model is; a test's own).
    pub every: &'static std::sync::atomic::AtomicUsize,
}

impl PieceSink {
    pub fn new(tx: async_channel::Sender<Window>, back: std::sync::mpsc::Receiver<Vec<f32>>) -> PieceSink {
        let want = RATE * CHANNELS * PIECE_S;
        PieceSink {
            buf: Vec::with_capacity(want),
            start_ns: None,
            tx,
            back,
            prev: Vec::with_capacity(want),
            prev_start_ns: None,
            looked: 0,
            every: &EARLY_EVERY,
        }
    }

    /// An early look at the last [`PIECE_S`] seconds, `n` samples into this piece: the end of the piece before and the
    /// start of this one, in a buffer the worker gave back (none back yet: no look, nothing allocated).
    fn look(&mut self, n: usize) {
        let want = RATE * CHANNELS * PIECE_S;
        let Ok(mut w) = self.back.try_recv() else { return };
        w.clear();
        let from_prev = self.prev.len().saturating_sub(want - n.min(want));
        w.extend_from_slice(&self.prev[from_prev..]);
        w.extend_from_slice(&self.buf[..n]);
        let _ = self.tx.try_send(Window::Early(w));
    }
}

impl cast_capture::audio::AudioSink for PieceSink {
    fn samples(&mut self, _index: usize, pcm: &[f32], _frames: usize, first_ns: i64) {
        let want = RATE * CHANNELS * PIECE_S;
        let second = RATE * CHANNELS;
        let known = u64::try_from(first_ns).ok().filter(|n| *n > 0);
        if self.buf.is_empty() {
            self.start_ns = known;
        }
        let take = (want - self.buf.len()).min(pcm.len());
        self.buf.extend_from_slice(&pcm[..take]);
        if self.buf.len() >= want {
            // the piece is kept as the one before (the next looks end with it), then handed over
            self.prev.clear();
            self.prev.extend_from_slice(&self.buf);
            self.prev_start_ns = self.start_ns;
            self.looked = 0;
            let full = std::mem::take(&mut self.buf);
            self.buf = match self.tx.try_send(Window::Piece(full, self.start_ns)) {
                // the next piece goes into one the worker gave back (a new one only while none came back yet)
                Ok(()) => self.back.try_recv().unwrap_or_else(|_| Vec::with_capacity(want)),
                // the worker is still busy: this piece is dropped and its buffer filled again
                Err(e) => match e.into_inner() {
                    Window::Piece(b, _) | Window::Early(b) => b,
                },
            };
            self.buf.clear();
            self.buf.extend_from_slice(&pcm[take..]);
            // what is left starts the next piece, that much later than this buffer's first sample
            self.start_ns = known.filter(|_| !self.buf.is_empty()).map(|n| n + (take / CHANNELS) as u64 * 1_000_000_000 / RATE as u64);
            return;
        }
        // an early look at each mark of this piece (every second or every two, as quick as the model is), when nothing
        // waits for the worker
        let every = self.every.load(std::sync::atomic::Ordering::Relaxed);
        if every > 0 {
            let seconds = self.buf.len() / second;
            let mark = seconds - seconds % every;
            if mark > self.looked && self.tx.is_empty() {
                self.looked = mark;
                self.look(mark * second);
            }
        }
    }
}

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

/// How far behind the speech the text shown comes at most, seconds, when the model takes `took`: the time between two
/// looks at what was said (an early look's, or a piece's) and the model's.
pub fn caption_delay_s(took: Duration) -> f64 {
    let step = match early_every() {
        0 => PIECE_S,
        n => n,
    };
    step as f64 + took.as_secs_f64()
}

/// "Atraso da legenda": how far behind the speech the text comes.
pub fn delay_text(took: Duration) -> String {
    trf("Caption delay {s} s", &[("s", format!("{:.1}", caption_delay_s(took)).replace('.', ","))])
}

/// The last time the model took (for the editor's word on the captions layer; None: none yet).
static LAST_TOOK_MS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(u64::MAX);

/// What the editor says of the captions in the video: about how far behind the speech they come now.
pub fn delay_now() -> Option<f64> {
    let ms = LAST_TOOK_MS.load(std::sync::atomic::Ordering::Relaxed);
    (ms != u64::MAX).then(|| caption_delay_s(Duration::from_millis(ms)))
}

/// Why captions cannot start, for the page.
pub fn unavailable() -> &'static str {
    tr("The local voice model (kalango-agente) is not installed here: captions need it.")
}

/// Who hears a caption: its recording (identity and file), its moment in it and its text.
type Listener = Box<dyn Fn(&str, &Path, f64, &str)>;

thread_local! {
    /// Who wants each caption said during a recording (the Director): its moment in the recording and its text.
    static LISTENERS: std::cell::RefCell<Vec<Listener>> = const { std::cell::RefCell::new(Vec::new()) };
    /// Whether the captions are on (the microphone is being read).
    static ON: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// Each caption said during a recording goes to `f` too (on the GTK thread), with the recording it is in.
pub fn on_line(f: impl Fn(&str, &Path, f64, &str) + 'static) {
    LISTENERS.with(|l| l.borrow_mut().push(Box::new(f)));
}

pub(crate) fn tell(id: &str, recording: &Path, at_s: f64, text: &str) {
    LISTENERS.with(|l| {
        for f in l.borrow().iter() {
            f(id, recording, at_s, text);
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
            let mut unsaved = None;
            if let (Some(t), Some((id, path, at)), true) = (&text, &kept, write_vtt_on) {
                // the person is told when the captions are not being kept (another program's .vtt there, a folder that
                // cannot be written): never a recording that ends without the captions they counted on
                if let Err(e) = add_cue(path, id, Cue { start: *at, end: at + PIECE_S as f64, text: t.clone() }) {
                    unsaved = Some(trf(
                        "The captions are not being saved in {file}: {why}",
                        &[("file", vtt_path(path).display().to_string()), ("why", e.to_string())],
                    ));
                }
            }
            Heard { early: false, kept, text, took, error: None, unsaved }
        }
        Err(e) => Heard { early: false, kept: None, text: None, took: Duration::ZERO, error: Some(e), unsaved: None },
    })
}

/// What the worker tells the page about a piece.
struct Heard {
    /// An early look's ([`Window::Early`]): its text only goes on screen (and into the video), never written down.
    early: bool,
    /// The recording it was said in (its identity and file) and where (seconds), when it is kept there.
    kept: Option<(String, PathBuf, f64)>,
    text: Option<String>,
    took: Duration,
    error: Option<String>,
    /// Why its caption could not be written to the recording's `.vtt`.
    unsaved: Option<String>,
}

/// The page (design "Legendas ao vivo"): on, it listens (the microphone only while on), shows and writes.
pub fn page() -> gtk::Box {
    use gtk::glib;
    use gtk::prelude::*;
    use std::cell::{Cell, RefCell};
    use std::rc::Rc;

    use crate::ui::widgets::{hbox, icon, label, line_height, spacer, vbox};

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
    // the header as drawn: the delay chip, "Ligadas" and the switch
    let delay_chip = hbox(8);
    delay_chip.add_css_class("cap-delay-chip");
    delay_chip.set_valign(gtk::Align::Center);
    delay_chip.append(&icon("clock", 14, &["muted-fg"]));
    delay_chip.append(&label(tr("Caption delay"), &["t12", "text2"]));
    let delay = label("—", &["t12", "semibold", "accent-fg"]);
    delay_chip.append(&delay);
    head.append(&delay_chip);
    let on_l = label(tr("Captions are off"), &["t12", "medium", "text2"]);
    on_l.set_margin_start(11);
    head.append(&on_l);
    let on = gtk::Switch::builder()
        .valign(gtk::Align::Center)
        .css_classes(["toggle30"])
        .tooltip_text(tr("Captions on: the microphone is read while this is on"))
        .build();
    on.connect_active_notify({
        let on_l = on_l.clone();
        move |sw| on_l.set_label(if sw.is_active() { tr("Captions are on") } else { tr("Captions are off") })
    });
    head.append(&on);
    root.append(&head);
    let line = hbox(0);
    line.add_css_class("hline");
    root.append(&line);

    // the design's three parts: the picture with the styles under it (836), the delay and the tracks (424), and the
    // settings at the right (420, the whole height)
    let main = hbox(0);
    main.set_vexpand(true);
    let body = hbox(16);
    body.add_css_class("perf-body");
    body.set_hexpand(true);
    let left = vbox(0);
    left.set_hexpand(true);
    let preview = vbox(0);
    preview.add_css_class("plan-canvas");
    preview.set_size_request(-1, 470);
    let caption = label(tr("…the captions appear here, over the picture."), &["t13", "plan-caption"]);
    caption.set_wrap(true);
    caption.set_max_width_chars(60);
    caption.set_justify(gtk::Justification::Center);
    caption.set_valign(gtk::Align::End);
    caption.set_halign(gtk::Align::Center);
    caption.set_vexpand(true);
    caption.set_margin_bottom(24);
    preview.append(&caption);
    // 470 px as drawn: the caption's own growing stays inside it
    preview.set_vexpand(false);
    left.append(&preview);
    let style_caps = crate::planned::caps(tr("On-screen style"));
    style_caps.set_margin_top(16);
    left.append(&style_caps);
    // the four styles of the design; the page draws the dark band, the others are not in the engine yet
    let styles = hbox(12);
    styles.set_margin_top(8);
    for (i, name) in [tr("Dark band"), tr("Outline"), tr("Word by word"), tr("At the top")].into_iter().enumerate() {
        let card = vbox(10);
        card.add_css_class("cap-style");
        card.set_size_request(200, 110);
        let sample = vbox(0);
        sample.add_css_class("cap-sample");
        sample.set_size_request(180, 60);
        let words = hbox(4);
        words.set_halign(gtk::Align::Center);
        words.set_valign(if i == 3 { gtk::Align::Start } else { gtk::Align::End });
        words.set_margin_top(6);
        words.set_margin_bottom(8);
        words.set_vexpand(true);
        match i {
            2 => {
                for (k, w) in ["e o", "borrow", "checker"].into_iter().enumerate() {
                    words.append(&label(w, &["t10", "semibold", if k == 1 { "cap-word-on" } else { "cap-word" }]));
                }
            }
            _ => words.append(&label("e o borrow checker…", &["t10", "semibold", if i == 1 { "cap-outline" } else { "cap-band" }])),
        }
        sample.append(&words);
        sample.set_vexpand(false);
        card.set_vexpand(false);
        card.append(&sample);
        let n = label(name, &["t12", "medium"]);
        line_height(&n, 15);
        card.append(&n);
        if i == 0 {
            card.add_css_class("on");
        } else {
            card.set_opacity(0.55);
            card.set_tooltip_text(Some(tr("Only the dark band is in the engine yet.")));
        }
        styles.append(&card);
    }
    styles.set_vexpand(false);
    left.append(&styles);
    body.append(&left);

    // the delay (the voice model's time per piece, on the design's scale) and the tracks
    let middle = vbox(16);
    middle.set_size_request(424, -1);
    middle.set_hexpand(false);
    let dp = vbox(0);
    dp.add_css_class("perf-panel");
    dp.set_size_request(-1, 190);
    let dt = label(tr("Caption delay"), &["t13", "semibold"]);
    line_height(&dt, 16);
    dp.append(&dt);
    let delay_big = label("—", &["t28", "semibold", "teal-fg"]);
    line_height(&delay_big, 34);
    delay_big.set_margin_top(6);
    dp.append(&delay_big);
    let scale = gtk::Overlay::new();
    scale.set_margin_top(8);
    let zones = hbox(0);
    zones.set_homogeneous(true);
    zones.set_margin_top(6);
    zones.set_margin_bottom(6);
    for z in ["cap-z-ok", "cap-z-ok", "cap-z-good", "cap-z-good", "cap-z-slow"] {
        let b = hbox(0);
        b.add_css_class(z);
        b.set_size_request(-1, 8);
        zones.append(&b);
    }
    scale.set_child(Some(&zones));
    let marker = hbox(0);
    marker.add_css_class("cap-marker");
    marker.set_size_request(2, 20);
    marker.set_halign(gtk::Align::Start);
    marker.set_visible(false);
    scale.add_overlay(&marker);
    dp.append(&scale);
    let ticks = gtk::Box::new(gtk::Orientation::Horizontal, 0);
    ticks.set_homogeneous(true);
    ticks.set_margin_top(2);
    // the marks at 0, 40 % and 80 % of the bar, each from its left edge (as drawn)
    for t in ["0", "", "500 ms", "", "1 s"] {
        let l = label(t, &["t10", "dim"]);
        l.set_xalign(0.0);
        ticks.append(&l);
    }
    dp.append(&ticks);
    let dnote = crate::planned::wrap(
        tr("Speech to text, by the local voice model. Each caption also waits for its piece of speech (4 s)."),
        &["t11", "muted"],
    );
    dnote.set_margin_top(12);
    dp.append(&dnote);
    middle.append(&dp);
    let tp = vbox(0);
    tp.add_css_class("perf-panel");
    tp.set_size_request(-1, 264);
    let tt = label(tr("Tracks"), &["t13", "semibold"]);
    line_height(&tt, 16);
    tp.append(&tt);
    let track_head = hbox(8);
    track_head.set_margin_top(12);
    let track_name = label("", &["t12", "medium"]);
    line_height(&track_name, 15);
    track_name.set_hexpand(true);
    track_head.append(&track_name);
    track_head.append(&label(tr("On screen"), &["t11", "medium", "perf-verdict", "ample"]));
    tp.append(&track_head);
    let track_last = label("—", &["t11", "muted"]);
    track_last.set_ellipsize(gtk::pango::EllipsizeMode::End);
    track_last.set_max_width_chars(1);
    track_last.set_hexpand(true);
    tp.append(&track_last);
    let tnote = crate::planned::wrap(tr("Translations are not in the engine yet."), &["t11", "dim"]);
    tnote.set_margin_top(24);
    tp.append(&tnote);
    middle.append(&tp);
    body.append(&middle);
    main.append(&body);

    let right = vbox(0);
    right.add_css_class("dir-side");
    right.set_size_request(420, -1);
    right.set_hexpand(false);
    let side_title = |text: &str, top: i32| {
        let l = label(text, &["t14", "semibold"]);
        line_height(&l, 17);
        l.set_margin_top(top);
        l
    };
    right.append(&side_title(tr("Languages"), 0));
    let seg = hbox(2);
    seg.add_css_class("approve-seg");
    seg.add_css_class("seg30");
    seg.set_halign(gtk::Align::Start);
    seg.set_margin_top(7);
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
    let speech_name = |code: &str| {
        let n = match code {
            "en" => "English",
            "es" => "Español",
            _ => "Português",
        };
        trf("{language} (speech)", &[("language", n.to_string())])
    };
    track_name.set_label(&speech_name("pt"));
    for b in &lang_btns {
        let (language, all, track_name) = (language.clone(), lang_btns.clone(), track_name.clone());
        b.connect_clicked(move |me| {
            *language.borrow_mut() = me.widget_name().to_string();
            track_name.set_label(&speech_name(me.widget_name().as_str()));
            for x in &all {
                x.remove_css_class("on");
            }
            me.add_css_class("on");
        });
    }
    right.append(&seg);
    let not_yet = tr("Not in the engine yet.");
    let tr_l = label(tr("Translate also into"), &["t11", "muted"]);
    line_height(&tr_l, 13);
    tr_l.set_margin_top(12);
    right.append(&tr_l);
    let tr_chips = hbox(6);
    tr_chips.set_margin_top(5);
    for t in ["English", "Español", "Français", "+"] {
        tr_chips.append(&label(t, &["first-chip", "after-chip", "t11"]));
    }
    tr_chips.set_opacity(0.55);
    tr_chips.set_tooltip_text(Some(not_yet));
    right.append(&tr_chips);
    right.append(&side_title(tr("Output"), 20));
    // a choice as drawn: the box, its text and the line under it, 46 px apart
    let first_output = Cell::new(true);
    let output = |text: &str, sub: &str, live: bool, active: bool| {
        let c = gtk::CheckButton::builder().active(active).sensitive(live).css_classes(["route-box"]).build();
        c.set_valign(gtk::Align::Start);
        c.set_margin_top(2);
        let r = hbox(10);
        r.set_margin_top(if first_output.replace(false) { 9 } else { 15 });
        r.append(&c);
        let col = vbox(3);
        let t = label(text, &["t12", "medium"]);
        line_height(&t, 15);
        col.append(&t);
        let st = label(sub, &["t11", "muted"]);
        line_height(&st, 13);
        col.append(&st);
        r.append(&col);
        if !live {
            r.set_opacity(0.6);
            r.set_tooltip_text(Some(tr("Not in the engine yet.")));
        }
        right.append(&r);
        c
    };
    // burning in is a scene's layer: the scene editor adds it where the captions go, in each format
    let burn = output(tr("Burn into the video"), tr("A Live captions layer in the scene editor"), false, false);
    if let Some(row) = burn.parent() {
        row.set_tooltip_text(Some(tr("Add the Live captions layer in the scene editor: each line is burned into the video where it is placed")));
    }
    output(tr("Separate track on the live"), tr("CEA-608/708 · the audience turns it on and off"), false, false);
    let vtt_check = output(tr(".vtt file with the recording"), tr("Next to the recording · goes to the editor with it"), true, true);
    // size and place of the captions burned into the video (not in the engine yet)
    right.append(&side_title(tr("Size and position"), 20));
    for (k, t) in [tr("Size"), tr("Margin")].into_iter().enumerate() {
        let r = hbox(0);
        r.set_margin_top(if k == 0 { 11 } else { 3 });
        let l = label(t, &["t11", "muted"]);
        l.set_size_request(74, -1);
        r.append(&l);
        let sc = gtk::Scale::with_range(gtk::Orientation::Horizontal, 0.0, 1.0, 0.01);
        sc.set_hexpand(true);
        sc.set_sensitive(false);
        sc.set_draw_value(false);
        r.append(&sc);
        r.set_opacity(0.55);
        r.set_tooltip_text(Some(not_yet));
        right.append(&r);
    }
    right.append(&side_title(tr("Live transcription"), 24));
    let history = vbox(8);
    history.add_css_class("cap-history");
    let scroll = gtk::ScrolledWindow::builder().hscrollbar_policy(gtk::PolicyType::Never).child(&history).css_classes(["cap-history-box"]).build();
    scroll.set_size_request(-1, 170);
    scroll.set_margin_top(7);
    right.append(&scroll);
    let note = label(if transcriber().is_some() { tr("Off: the microphone is not read.") } else { unavailable() }, &["t11", "dim"]);
    note.set_wrap(true);
    note.set_max_width_chars(1);
    note.set_hexpand(true);
    note.set_margin_top(8);
    right.append(&note);
    main.append(&right);
    root.append(&main);
    crate::ui::widgets::reflow(&main, 1300, vec![(right.clone().upcast(), 420)]);
    crate::ui::widgets::reflow(&body, 1000, vec![(middle.clone().upcast(), 424)]);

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
            crate::caption_layer::set_on(sw.is_active());
            if !sw.is_active() {
                note.set_label(tr("Off: the microphone is not read."));
                return;
            }
            let Some(bin) = transcriber() else {
                note.set_label(unavailable());
                sw.set_active(false);
                return;
            };
            let (piece_tx, piece_rx) = async_channel::bounded::<Window>(WINDOWS_WAITING);
            // the windows come back to the capture to be filled again (a few circulate)
            let (back_tx, back) = std::sync::mpsc::sync_channel::<Vec<f32>>(WINDOWS_WAITING + 2);
            let sink = PieceSink::new(piece_tx, back);
            match cast_capture::audio::AudioCapture::start(vec![cast_capture::audio::AudioTarget::Mic { source: captions_source() }], Box::new(sink))
            {
                Ok(c) => *capture.borrow_mut() = Some(c),
                Err(e) => {
                    note.set_label(&trf("The microphone could not be read: {why}", &[("why", cast_core::text::escape_unsafe(&e.0))]));
                    sw.set_active(false);
                    return;
                }
            }
            note.set_label(tr("Listening: each 4 s of speech becomes a caption (on screen and in the video sooner, as the model keeps up)."));
            let (heard_tx, heard_rx) = async_channel::unbounded::<Heard>();
            let (lang, write_vtt_on) = (language.borrow().clone(), vtt_check.is_active());
            std::thread::spawn(move || {
                let mut rest = Rest::default();
                while let Ok(mut window) = piece_rx.recv_blocking() {
                    // an early look with something behind it (a piece, or a newer look) gives way: a piece never waits
                    // for a look, and the newest look wins
                    while matches!(window, Window::Early(_)) {
                        let Ok(next) = piece_rx.try_recv() else { break };
                        if let Window::Early(stale) = std::mem::replace(&mut window, next) {
                            let _ = back_tx.try_send(stale);
                        }
                    }
                    let (piece, start_ns) = match window {
                        Window::Piece(p, s) => (p, s),
                        // an early look: what was just said goes on screen sooner (never while resting, nor when the
                        // model is not quick any more)
                        Window::Early(look) => {
                            if !rest.resting() && early_every() > 0 && is_speech_like(&look) {
                                if let Ok((Some(text), took)) = transcribe(&bin, &look, &lang) {
                                    let h = Heard { early: true, kept: None, text: Some(text), took, error: None, unsaved: None };
                                    if heard_tx.send_blocking(h).is_err() {
                                        return;
                                    }
                                }
                            }
                            let _ = back_tx.try_send(look);
                            continue;
                        }
                    };
                    if rest.skips() {
                        let _ = back_tx.try_send(piece);
                        continue;
                    }
                    let heard = process_piece(&piece, start_ns, recording_now, |p| transcribe(&bin, p, &lang), write_vtt_on);
                    let _ = back_tx.try_send(piece);
                    let Some(heard) = heard else { continue };
                    rest.heard(&heard);
                    if heard_tx.send_blocking(heard).is_err() {
                        return;
                    }
                }
            });
            let (gen_now, generation) = (generation.get(), generation.clone());
            let (caption, delay, note, history) = (caption.clone(), delay.clone(), note.clone(), history.clone());
            let (delay_big, marker, scale, track_last) = (delay_big.clone(), marker.clone(), scale.clone(), track_last.clone());
            glib::spawn_future_local(async move {
                while let Ok(h) = heard_rx.recv().await {
                    if generation.get() != gen_now {
                        return;
                    }
                    if let Some(e) = h.error {
                        note.set_label(&trf("The voice model did not answer: {why}", &[("why", cast_core::text::escape_unsafe(&e))]));
                        continue;
                    }
                    match &h.unsaved {
                        Some(why) => note.set_label(&cast_core::text::escape_unsafe(why)),
                        None => note.set_label(tr(
                            "Listening: each 4 s of speech becomes a caption (on screen and in the video sooner, as the model keeps up).",
                        )),
                    }
                    // the voice model's time, as the design shows it (0 … 1,25 s; the marker on its place)
                    let ms = h.took.as_millis();
                    LAST_TOOK_MS.store(ms as u64, std::sync::atomic::Ordering::Relaxed);
                    delay.set_label(&format!("{ms} ms"));
                    delay_big.set_label(&format!("{ms} ms"));
                    delay_big.set_tooltip_text(Some(&delay_text(h.took)));
                    let frac = (h.took.as_secs_f64() / 1.25).clamp(0.0, 1.0);
                    marker.set_margin_start(((f64::from(scale.width()) - 2.0) * frac).round() as i32);
                    marker.set_visible(true);
                    // an early look only puts what was just said on screen and in the video sooner
                    if h.early {
                        if let Some(t) = &h.text {
                            crate::caption_layer::heard(t);
                            caption.set_label(t);
                        }
                        continue;
                    }
                    if let (Some(t), Some((id, path, at))) = (&h.text, &h.kept) {
                        tell(id, path, *at, t);
                    }
                    if let Some(t) = h.text {
                        // burned into the video where a scene has a captions layer
                        crate::caption_layer::heard(&t);
                        caption.set_label(&t);
                        track_last.set_label(&t);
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

    /// Something like speech ([`crate::voice::tests::voice`]): 4 s of syllables, each a consonant and a vowel whose
    /// pitch moves as intonation does, with a voice's harmonics.
    fn syllables() -> Vec<f32> {
        crate::voice::tests::voice(0.0, 16, 0.3)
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
        // a chord whose loudness swells and fades slowly (its pitch held on its notes)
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

    /// Music whose loudness goes up and down as fast as syllables (a tremolo, two notes beating) is not speech: its pitch
    /// sits on its notes. Speech with a dropout (a moment of silence) is still speech.
    #[test]
    fn a_tremolo_or_a_beat_is_not_speech() {
        let tau = std::f32::consts::TAU;
        let chord = |am: f32| -> Vec<f32> {
            (0..RATE * PIECE_S)
                .flat_map(|i| {
                    let t = i as f32 / RATE as f32;
                    let env = (0.5 + 0.5 * (t * am * tau).sin()).powi(2);
                    let v = ((t * 262.0 * tau).sin() + (t * 330.0 * tau).sin() + (t * 392.0 * tau).sin()) * 0.1 * env;
                    [v, v]
                })
                .collect()
        };
        for hz in [4.0, 6.0, 8.0] {
            assert!(!is_speech_like(&chord(hz)), "a tremolo at {hz} Hz");
        }
        let beat: Vec<f32> = (0..RATE * PIECE_S)
            .flat_map(|i| {
                let t = i as f32 / RATE as f32;
                let v = ((t * 440.0 * tau).sin() + (t * 445.0 * tau).sin()) * 0.2;
                [v, v]
            })
            .collect();
        assert!(!is_speech_like(&beat), "two notes beating at 5 Hz");
        // syllables 6 dB over noise, with 100 ms of dropout in the middle
        let mut speech = syllables();
        let rms = |v: &[f32]| (v.iter().map(|x| x * x).sum::<f32>() / v.len() as f32).sqrt();
        let mut seed = 5u64;
        let k = rms(&speech) / 10f32.powf(6.0 / 20.0) * 3f32.sqrt();
        for x in speech.iter_mut() {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            *x += ((seed >> 11) as f32 / (1u64 << 53) as f32 * 2.0 - 1.0) * k;
        }
        let mid = speech.len() / 2;
        speech[mid..mid + RATE / 10 * CHANNELS].iter_mut().for_each(|x| *x = 0.0);
        assert!(is_speech_like(&speech), "speech 6 dB over noise with a dropout");
    }

    /// One short sentence and then silence, or a narration with pauses, is speech (the measures are taken over the
    /// frames that sound); a few long sounds with a pause between them are not; a tone and a hiss in turn, to a
    /// voice's rhythm, are not either.
    #[test]
    fn a_short_sentence_or_a_narration_with_pauses_is_speech() {
        let full = syllables();
        let quarter = RATE / 4 * CHANNELS;
        // three syllables, then silence
        let mut short = vec![0.0f32; full.len()];
        short[..3 * quarter].copy_from_slice(&full[..3 * quarter]);
        assert!(is_speech_like(&short), "one short sentence");
        // two sentences of a second with 1.5 s between
        let mut narration = vec![0.0f32; full.len()];
        narration[..4 * quarter].copy_from_slice(&full[..4 * quarter]);
        narration[10 * quarter..14 * quarter].copy_from_slice(&full[..4 * quarter]);
        assert!(is_speech_like(&narration), "a narration with pauses");
        // three long sounds (a tone, a hiss, a tone) with pauses: one pure, steady pitch
        let tau = std::f32::consts::TAU;
        let mut seed = 21u64;
        let long: Vec<f32> = (0..RATE * PIECE_S)
            .flat_map(|i| {
                let t = i as f32 / RATE as f32;
                seed ^= seed << 13;
                seed ^= seed >> 7;
                seed ^= seed << 17;
                let hiss = (seed >> 11) as f32 / (1u64 << 53) as f32 * 2.0 - 1.0;
                let at = t % 1.3;
                let v = if at > 1.1 {
                    0.0
                } else if (t / 1.3) as u32 % 2 == 1 {
                    hiss * 0.2
                } else {
                    (t * 300.0 * tau).sin() * 0.2
                };
                [v, v]
            })
            .collect();
        assert!(!is_speech_like(&long), "a few long sounds");
        // a tone and a hiss in turn, a quarter of a second each, with short dips between them
        let dips: Vec<f32> = (0..RATE * PIECE_S)
            .flat_map(|i| {
                let t = i as f32 / RATE as f32;
                seed ^= seed << 13;
                seed ^= seed >> 7;
                seed ^= seed << 17;
                let hiss = (seed >> 11) as f32 / (1u64 << 53) as f32 * 2.0 - 1.0;
                let at = t % 0.5;
                let v = if at > 0.44 {
                    0.0
                } else if (t / 0.25) as u32 % 2 == 1 {
                    hiss * 0.2
                } else {
                    (t * 300.0 * tau).sin() * 0.2
                };
                [v, v]
            })
            .collect();
        assert!(!is_speech_like(&dips), "almost no gaps");
    }

    /// The .vtt of a recording never replaces one Kalango Cast did not write (the person's, another program's).
    #[test]
    fn a_vtt_that_is_not_ours_is_never_replaced() {
        let dir = std::env::temp_dir().join(format!("kalango-cast-vtt-theirs-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let rec = dir.join("aula.mp4");
        std::fs::write(&rec, b"rec").unwrap();
        std::fs::write(vtt_path(&rec), b"WEBVTT\n\n1\n00:00:00.000 --> 00:00:02.000\nminha legenda\n").unwrap();
        assert!(write_vtt(&rec, "1-2", &[Cue { start: 0.0, end: 4.0, text: "nova".into() }]).is_err());
        assert!(std::fs::read_to_string(vtt_path(&rec)).unwrap().contains("minha legenda"), "the person's .vtt stays");
        // ours (same recording) is written over, as the captions go on
        std::fs::remove_file(vtt_path(&rec)).unwrap();
        write_vtt(&rec, "1-2", &[Cue { start: 0.0, end: 4.0, text: "primeira".into() }]).unwrap();
        write_vtt(&rec, "1-2", &[Cue { start: 0.0, end: 4.0, text: "segunda".into() }]).unwrap();
        assert!(std::fs::read_to_string(vtt_path(&rec)).unwrap().contains("segunda"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Each piece goes to the model in a file of its own, removed after it.
    #[test]
    fn each_piece_has_a_file_of_its_own() {
        use std::os::unix::fs::PermissionsExt;
        let dir = std::env::temp_dir().join(format!("kalango-cast-pieces-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let log = dir.join("log");
        let bin = dir.join("fake-model");
        std::fs::write(&bin, format!("#!/bin/sh\necho \"$3\" >> {}\n", log.display())).unwrap();
        std::fs::set_permissions(&bin, std::fs::Permissions::from_mode(0o700)).unwrap();
        let pieces = dir.join("pieces");
        transcribe_in(&pieces, &bin, &syllables(), "pt").unwrap();
        transcribe_in(&pieces, &bin, &syllables(), "pt").unwrap();
        let names: Vec<String> = std::fs::read_to_string(&log).unwrap().lines().map(str::to_string).collect();
        assert_eq!(names.len(), 2);
        assert_ne!(names[0], names[1], "a file of its own each");
        assert_eq!(std::fs::read_dir(&pieces).unwrap().count(), 0, "removed after the model");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// What the model makes up out of music: hesitation sounds only, a syllable over and over, or more words than fit
    /// in one piece. Real short answers stay.
    #[test]
    fn hesitations_and_repeats_are_made_up() {
        for t in ["Música", "[Música]", "(music)", "Singing", "Aplausos."] {
            assert!(looks_made_up(t), "the name of a sound, not words said: {t}");
        }
        assert!(!looks_made_up("A música de hoje é minha"));
        for t in ["So uhm, uh, uh…", "Hehehehehehe", "hahaha hahaha", "la la la la"] {
            assert!(looks_made_up(t), "{t}");
        }
        let many = ["um", "dois", "três", "quatro", "cinco", "seis", "sete", "oito", "nove", "dez"].repeat(6).join(" ");
        assert!(looks_made_up(&many), "too many words for 4 s (different ones)");
        for t in ["RKA4JL –", "Beep beep.", "Ding dong."] {
            assert!(looks_made_up(t), "{t}");
        }
        assert!(!looks_made_up("Às 10h eu gravo o episódio 3"), "numbers people say");
        for t in ["E aí, tudo bem?", "Hoje eu vou mostrar a horta", "Uh, acho que sim", "Olá"] {
            assert!(!looks_made_up(t), "{t}");
        }
    }

    /// A model that takes too long for one piece is given up on (killed), and one that writes on and on never holds it.
    #[test]
    fn a_slow_or_chatty_model_is_given_up_on() {
        let t0 = Instant::now();
        let r = run_within(std::process::Command::new("sleep").arg("5"), Duration::from_millis(300));
        assert!(r.is_err() && t0.elapsed() < Duration::from_secs(2), "{:?}", t0.elapsed());
        let r = run_within(std::process::Command::new("sh").args(["-c", "yes hehe | head -c 3000000; echo"]), Duration::from_secs(10)).unwrap();
        assert!(r.0 && r.1.len() == 64 << 10, "at most 64 KiB kept, and it ended: {}", r.1.len());
    }

    /// The first piece may wait for the model to load; after it, a piece may take three times the slowest recent
    /// answer (the first, loading, not counted), never less than a piece and a half nor more than 20 s.
    #[test]
    fn the_deadline_follows_the_models_pace() {
        let s = Duration::from_secs;
        let mut pace = Pace::new();
        assert_eq!(pace.within(), COLD_WITHIN, "loading: never cut short");
        pace.answered(s(70));
        assert_eq!(pace.within(), RUNAWAY_WITHIN, "the first answer (it loaded meanwhile) says nothing of its pace");
        assert_eq!(RUNAWAY_WITHIN, Duration::from_secs(6));
        pace.answered(Duration::from_millis(800));
        assert_eq!(pace.within(), s(6), "a GPU: a piece and a half");
        pace.answered(s(3));
        assert_eq!(pace.within(), s(9), "a slow computer: three times its slowest");
        pace.answered(s(10));
        assert_eq!(pace.within(), TRANSCRIBE_WITHIN, "never over 20 s");
        for _ in 0..8 {
            pace.answered(s(1));
        }
        assert_eq!(pace.within(), s(6), "only the last 8 answers count");
    }

    /// Pieces come every 4 s and the worker holds one more while it is busy (the rest are dropped). An answer that
    /// runs on is cut at the pace's deadline: no piece after it is dropped (at 20 s, three were: 16 s of speech lost
    /// with its own). `answers`: each piece's answer time, None for one that runs on.
    fn dropped_behind(answers: &[Option<f64>]) -> usize {
        // early looks: never cold nor on one warm answer; then as quick as the slowest recent one
        let mut quick = Pace::new();
        assert_eq!(quick.early_every(), 0);
        quick.answered(Duration::from_secs(20));
        assert_eq!(quick.early_every(), 0, "the cold answer says nothing of the pace");
        quick.answered(Duration::from_millis(300));
        assert_eq!(quick.early_every(), 0, "one warm answer is not enough");
        quick.answered(Duration::from_millis(400));
        assert_eq!(quick.early_every(), 1, "quick: a look every second");
        quick.answered(Duration::from_millis(800));
        assert_eq!(quick.early_every(), 2, "slower: every two");
        quick.answered(Duration::from_millis(1500));
        assert_eq!(quick.early_every(), 0, "slow: pieces only");
        quick.failed();
        assert_eq!(quick.early_every(), 0);
        let mut pace = Pace::new();
        pace.answered(Duration::from_secs(30));
        let (mut free_at, mut held, mut dropped) = (0.0f64, None::<usize>, 0);
        let answer = |k: usize, pace: &mut Pace| match answers[k] {
            Some(a) => {
                pace.answered(Duration::from_secs_f64(a));
                a
            }
            None => pace.within().as_secs_f64(),
        };
        for k in 0..answers.len() {
            let at = (k * PIECE_S) as f64;
            // the worker, free before this piece came, took the one it held
            if let Some(h) = held.filter(|_| free_at <= at) {
                free_at += answer(h, &mut pace);
                held = None;
            }
            if free_at <= at && held.is_none() {
                free_at = at + answer(k, &mut pace);
            } else if held.is_none() {
                held = Some(k);
            } else {
                dropped += 1;
            }
        }
        dropped
    }

    #[test]
    fn an_answer_that_runs_on_loses_no_piece_after_it() {
        let speech = Some(1.0);
        assert_eq!(dropped_behind(&[speech, None, speech, speech, speech, speech, speech, speech]), 0);
        assert_eq!(dropped_behind(&[speech, None, None, speech, speech, speech, speech]), 0, "two in a row");
        assert_eq!(dropped_behind(&[speech; 8]), 0);
    }

    /// A model that says it is starting (a status line on its error output, as kalango-agente's "· starting the voice
    /// model…") is given the time a cold one gets, never killed halfway; one that says nothing is cut at the deadline.
    #[test]
    fn a_model_that_is_starting_is_never_cut_halfway() {
        let t0 = Instant::now();
        let r = run_watched(
            std::process::Command::new("sh").args(["-c", "echo '· iniciando o modelo de voz…' >&2; sleep 1; echo pronto"]),
            Duration::from_millis(300),
            Duration::from_secs(10),
        );
        assert!(r.as_ref().is_ok_and(|(ok, out, _)| *ok && out == b"pronto\n"), "{r:?}");
        assert!(t0.elapsed() >= Duration::from_secs(1));
        let r = run_watched(
            std::process::Command::new("sh").args(["-c", "echo outra coisa >&2; sleep 1"]),
            Duration::from_millis(300),
            Duration::from_secs(10),
        );
        assert!(r.is_err(), "no status line: cut at the deadline");
        assert!(says_starting("· a\n".as_bytes()) && says_starting("x\n· a".as_bytes()));
        assert!(!says_starting(b"error: x") && !says_starting("a · b".as_bytes()));
    }

    /// Pieces the model wastes one after another make the worker rest (1, 2, then 4 pieces skipped at most); a caption
    /// ends the rest.
    #[test]
    fn wasted_pieces_make_the_worker_rest() {
        let heard =
            |text: Option<&str>| Heard { early: false, kept: None, text: text.map(str::to_string), took: Duration::ZERO, error: None, unsaved: None };
        let run = |answers: &[Option<&str>]| -> String {
            let mut rest = Rest::default();
            let mut seen = String::new();
            for a in answers {
                if rest.skips() {
                    seen.push('-');
                    continue;
                }
                rest.heard(&heard(*a));
                seen.push(if a.is_some() { 'C' } else { 'x' });
            }
            seen
        };
        let junk: Vec<Option<&str>> = vec![None; 16];
        assert_eq!(run(&junk), "xx-x--x----x----", "a game's engine: the model sees 1 piece in 5 at most");
        assert_eq!(run(&[None, None, Some("olá"), Some("tudo bem"), None, None, None]), "xx-Cxx-", "a caption ends the rest");
        assert_eq!(run(&[None, Some("olá"), None, Some("sim")]), "xCxC", "speech with a pause: never skipped");
    }

    /// The pace learns from the model's answers, and only from them: a failure says nothing of it.
    #[test]
    fn the_pace_learns_from_answers_only() {
        let dir = std::env::temp_dir().join(format!("kalango-cast-pace-{}", std::process::id()));
        let pace = std::sync::Mutex::new(Pace::new());
        assert!(transcribe_with(&dir, Path::new("/bin/false"), &syllables(), "pt", &pace).is_err());
        assert_eq!(pace.lock().unwrap().within(), COLD_WITHIN, "failed: it may still be loading");
        transcribe_with(&dir, Path::new("/bin/true"), &syllables(), "pt", &pace).unwrap();
        assert_eq!(pace.lock().unwrap().within(), RUNAWAY_WITHIN, "answered: loaded");
        // its server crashed: the next piece may wait for it to start again
        assert!(transcribe_with(&dir, Path::new("/bin/false"), &syllables(), "pt", &pace).is_err());
        assert_eq!(pace.lock().unwrap().within(), COLD_WITHIN, "a failure: cold again");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The model's servers on this runtime folder's audio socket (pids), read from /proc.
    fn audio_servers() -> Vec<u32> {
        let sock = PathBuf::from(std::env::var_os("XDG_RUNTIME_DIR").unwrap()).join("kalango").join("modelo-audio.sock");
        let sock = sock.display().to_string();
        let mut found: Vec<u32> = std::fs::read_dir("/proc")
            .unwrap()
            .flatten()
            .filter_map(|e| e.file_name().to_str()?.parse::<u32>().ok())
            .filter(|pid| {
                let cmd = std::fs::read(format!("/proc/{pid}/cmdline")).unwrap_or_default();
                let cmd = String::from_utf8_lossy(&cmd).replace('\0', " ");
                cmd.contains("llama-server") && cmd.contains(&format!("--host {sock} "))
            })
            .collect();
        found.sort();
        found
    }

    /// The real model's server crashes (killed) between pieces: the next pieces wait for it to start again, once (one
    /// server, never one per piece), and are written; none is cut for taking long. With KALANGO_LLAMA_SERVER pointing
    /// at a server that starts slowly (a slower computer), the start takes longer than a warm piece's deadline. Only on
    /// a test runtime folder (XDG_RUNTIME_DIR not the person's own): it kills the server there.
    #[test]
    #[ignore = "needs kalango-agente, the LFM3-Audio model, KALANGO_CAST_FALA and a test XDG_RUNTIME_DIR"]
    fn the_real_model_crashing_is_waited_for_once() {
        let _alone = model_alone();
        let run = PathBuf::from(std::env::var_os("XDG_RUNTIME_DIR").unwrap());
        // SAFETY: getuid has no preconditions and cannot fail.
        let own = PathBuf::from(format!("/run/user/{}", unsafe { libc::getuid() }));
        if run == own {
            eprintln!("skipped: XDG_RUNTIME_DIR is the person's own (the test kills the model's server there)");
            return;
        }
        let bin = transcriber().expect("kalango-agente");
        let raw = std::fs::read(std::env::var("KALANGO_CAST_FALA").expect("KALANGO_CAST_FALA")).unwrap();
        let speech: Vec<f32> = raw.chunks_exact(4).map(|b| f32::from_le_bytes([b[0], b[1], b[2], b[3]])).collect();
        let dir = std::env::temp_dir().join(format!("kalango-cast-crash-{}", std::process::id()));
        let pace = std::sync::Mutex::new(Pace::new());
        for _ in 0..3 {
            assert!(transcribe_with(&dir, &bin, &speech, "en", &pace).unwrap().0.is_some());
        }
        assert_eq!(pace.lock().unwrap().within(), RUNAWAY_WITHIN, "warm");
        let before = audio_servers();
        assert_eq!(before.len(), 1, "one server: {before:?}");
        // SAFETY: kill with a pid read from /proc a moment ago, the test runtime folder's own model server.
        assert_eq!(unsafe { libc::kill(before[0] as i32, libc::SIGKILL) }, 0);
        let gone = Instant::now() + Duration::from_secs(5);
        while audio_servers().contains(&before[0]) && Instant::now() < gone {
            std::thread::sleep(Duration::from_millis(50));
        }
        let (mut written, mut failed, mut most) = (0, 0, 0);
        for k in 0..6 {
            let t0 = Instant::now();
            let r = transcribe_with(&dir, &bin, &speech, "en", &pace);
            most = most.max(audio_servers().len());
            eprintln!("piece {k}: {:?} in {:?}, servers {:?}", r.as_ref().map(|(t, _)| t.is_some()), t0.elapsed(), audio_servers());
            match r {
                Ok((Some(_), _)) => written += 1,
                Ok((None, _)) => {}
                Err(e) => {
                    assert!(!e.contains(&within_text()), "cut for taking long: {e}");
                    failed += 1;
                }
            }
        }
        assert!(failed <= 1, "at most the piece that met the crash fails: {failed}");
        assert!(written >= 5, "the others are written: {written}");
        assert_eq!(most, 1, "one server started again, never one per piece");
        assert_eq!(audio_servers().len(), 1);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The start of the "took longer than" message, in the language the tests run in.
    fn within_text() -> String {
        trf("The voice model took longer than {s} s for one piece", &[("s", String::new())]).split(' ').take(3).collect::<Vec<_>>().join(" ")
    }

    /// The real model running on (KALANGO_CAST_RUNAWAY: a piece that makes it repeat one sound, e.g. a cello melody,
    /// in KALANGO_CAST_LANG, pt when unset) is cut at the pace's deadline, and it writes the next piece (KALANGO_CAST_FALA,
    /// speech in English) at once: it was not left working on the cut one. Both raw float stereo 48 kHz, 4 s.
    #[test]
    #[ignore = "needs kalango-agente, the LFM3-Audio model, KALANGO_CAST_RUNAWAY and KALANGO_CAST_FALA"]
    fn the_real_model_running_on_is_cut_and_the_next_piece_is_written() {
        let _alone = model_alone();
        let bin = transcriber().expect("kalango-agente");
        let read = |var: &str| -> Vec<f32> {
            let raw = std::fs::read(std::env::var(var).expect(var)).unwrap();
            raw.chunks_exact(4).map(|b| f32::from_le_bytes([b[0], b[1], b[2], b[3]])).collect()
        };
        let (runaway, speech) = (read("KALANGO_CAST_RUNAWAY"), read("KALANGO_CAST_FALA"));
        let lang = std::env::var("KALANGO_CAST_LANG").unwrap_or_else(|_| "pt".into());
        let dir = std::env::temp_dir().join(format!("kalango-cast-runaway-{}", std::process::id()));
        let pace = std::sync::Mutex::new(Pace::new());
        // the model loaded and its pace known
        for _ in 0..2 {
            assert!(transcribe_with(&dir, &bin, &speech, "en", &pace).unwrap().0.is_some(), "the speech is written");
        }
        let within = pace.lock().unwrap().within();
        let t0 = Instant::now();
        let r = transcribe_with(&dir, &bin, &runaway, &lang, &pace);
        let cut = t0.elapsed();
        eprintln!("running on: {r:?} after {cut:?} (deadline {within:?})");
        assert!(r.is_err(), "it ran on and was cut: {r:?}");
        assert!(cut < within + Duration::from_secs(1), "at the deadline: {cut:?}");
        let t1 = Instant::now();
        let (text, took) = transcribe_with(&dir, &bin, &speech, "en", &pace).unwrap();
        eprintln!("next: {text:?} in {took:?}");
        assert!(text.is_some() && t1.elapsed() < Duration::from_secs(PIECE_S as u64), "the next piece at once: {:?}", t1.elapsed());
        assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 0, "no piece of sound left behind");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Steady noise (a fan, white or pink) is never speech; syllables over it, 10 or 6 dB above, are; a swelling chord
    /// under syllables at -12 dB does not hide them.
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
        // louder noise, 6 dB below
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
        let _alone = model_alone();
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
            // a folder of its own (another test asking the model at the same time never sees this piece)
            let dir = std::env::temp_dir().join(format!("kalango-cast-real-speech-{}", std::process::id()));
            let (text, took) = transcribe_in(&dir, &bin, &pcm, "en").unwrap();
            eprintln!("texto: {text:?} em {took:?}");
            assert!(text.is_some(), "the model writes it");
            assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 0, "the piece of sound is deleted");
            let _ = std::fs::remove_dir_all(&dir);
        }
    }

    const S: u64 = 1_000_000_000;

    /// The tests that ask the real model take it one at a time: it answers one request at a time, so one test's piece
    /// would wait behind another's (and the times a test checks would be the other's).
    fn model_alone() -> std::sync::MutexGuard<'static, ()> {
        static MODEL: std::sync::Mutex<()> = std::sync::Mutex::new(());
        MODEL.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
    }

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
        assert_eq!(say(10.0, 20.0, 30.0, 26.0, "primeira").kept.map(|(_, p, at)| (p, at)), Some((PathBuf::from("/v/a.mp4"), 16.0)));
        // said in a pause (27 s to 32 s) and looked at late (the model took long): the resume is after its start
        assert!(say(32.0, 21.0, 35.0, 26.0, "a senha é 1234").kept.is_none(), "not told to the Director nor written");
        // paused at the look: nowhere to keep it
        let h = process_piece(&syllables(), Some(26 * S), || None, |_| Ok((Some("segredo".into()), Duration::ZERO)), true).unwrap();
        assert!(h.kept.is_none());
        assert_eq!(h.text.as_deref(), Some("segredo"), "shown on the page, never kept");
    }

    /// When the captions cannot be kept next to the recording (another program's .vtt is there, or the folder cannot
    /// be written), the page is told why; the caption still shows.
    #[test]
    fn captions_that_cannot_be_saved_are_told() {
        use std::os::unix::fs::PermissionsExt;
        let dir = std::env::temp_dir().join(format!("kalango-cast-vtt-unsaved-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let say = |rec: &Path| {
            let l = Look { path: rec.to_path_buf(), media_s: 8.0, running_since_ns: S, origin_ns: S, at_ns: 9 * S };
            *CUES.lock().unwrap() = None;
            process_piece(&syllables(), Some(4 * S), || Some(l), |_| Ok((Some("olá".into()), Duration::ZERO)), true).unwrap()
        };
        let theirs = dir.join("deles.mp4");
        std::fs::write(&theirs, b"rec").unwrap();
        std::fs::write(vtt_path(&theirs), b"WEBVTT\n\n1\n00:00:00.000 --> 00:00:02.000\nde outro programa\n").unwrap();
        let h = say(&theirs);
        assert_eq!(h.text.as_deref(), Some("olá"), "shown all the same");
        let why = h.unsaved.expect("told");
        assert!(
            why.contains(&vtt_path(&theirs).display().to_string()) && why.contains(tr("A .vtt that is not this recording's is already there")),
            "{why}"
        );
        let locked = dir.join("travada");
        std::fs::create_dir_all(&locked).unwrap();
        let rec = locked.join("aula.mp4");
        std::fs::write(&rec, b"rec").unwrap();
        std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o500)).unwrap();
        let h = say(&rec);
        std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o700)).unwrap();
        assert!(h.unsaved.is_some(), "a folder that cannot be written");
        let ours = dir.join("nossa.mp4");
        std::fs::write(&ours, b"rec").unwrap();
        assert_eq!(say(&ours).unsaved, None, "saved: nothing to tell");
        let _ = std::fs::remove_dir_all(&dir);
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
        assert_eq!(h.kept.map(|(_, p, at)| (p, at)), Some((rec.clone(), 4.0)), "the first piece is kept (no earlier look needed)");
        let (_, cues) = read_vtt(&std::fs::read_to_string(vtt_path(&rec)).unwrap()).unwrap();
        assert_eq!((cues[0].start, cues[0].end), (4.0, 4.0 + PIECE_S as f64), "the cue lasts the piece: from its start, 4 s");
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
        // a long answer is cut at 400 characters (a caption, not a page)
        let long: String = (0..40u8).map(|i| format!("palavra{}{}extensa ", (b'a' + i / 26) as char, (b'a' + i % 26) as char)).collect();
        assert!(long.chars().count() > 600 && !looks_made_up(&long));
        let t = text_of(&json!({"texto": long}).to_string()).unwrap();
        assert_eq!(t.chars().count(), 400, "{t}");
        assert!(long.starts_with(&t));
    }

    /// A caption is text, never markup: "&", "<" and ">" are escaped in the .vtt as WebVTT asks, and read back as said.
    #[test]
    fn a_caption_with_ampersands_and_angle_brackets_is_valid_webvtt() {
        let said = "P&D <3 e a>b";
        let v = vtt_of(&[Cue { start: 0.0, end: 4.0, text: said.into() }], Some("1-2"));
        assert!(v.contains("\nP&amp;D &lt;3 e a&gt;b\n"), "{v}");
        let body = v.split("\n\n").filter(|b| b.contains(" --> ")).collect::<String>();
        assert!(!body.contains('<') && !body.replace("&amp;", "").replace("&lt;", "").replace("&gt;", "").contains('&'), "{body}");
        let (_, cues) = read_vtt(&v).unwrap();
        assert_eq!(cues[0].text, said, "read back as said (going on after a restart never escapes twice)");
        assert_eq!(read_vtt(&vtt_of(&cues, Some("1-2"))).unwrap().1, cues);
    }

    /// Once two pieces went round, the capture thread allocates nothing per piece: the worker gives each piece back
    /// to be filled again (a piece is 1,5 MB).
    #[test]
    fn a_piece_is_filled_again_never_allocated() {
        use cast_capture::audio::AudioSink;
        static NEVER: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
        let (tx, rx) = async_channel::bounded(WINDOWS_WAITING);
        let (back_tx, back) = std::sync::mpsc::sync_channel(WINDOWS_WAITING + 2);
        let mut s = PieceSink::new(tx, back);
        s.every = &NEVER;
        let chunk = vec![0.1f32; 960 * 2];
        let mut pieces = 0;
        let mut at = 0i64;
        // 4 s of 20 ms buffers; the worker takes each piece and gives it back
        let mut four_seconds = |s: &mut PieceSink| {
            for _ in 0..200 {
                at += 20_000_000;
                s.samples(0, &chunk, 960, at);
                match rx.try_recv() {
                    Ok(Window::Piece(p, _)) => {
                        pieces += 1;
                        back_tx.try_send(p).unwrap();
                    }
                    Ok(Window::Early(p)) => back_tx.try_send(p).unwrap(),
                    Err(_) => {}
                }
            }
        };
        four_seconds(&mut s);
        four_seconds(&mut s);
        let before = crate::counting::allocations();
        for _ in 0..10 {
            four_seconds(&mut s);
        }
        assert_eq!(crate::counting::allocations() - before, 0, "allocations in 40 s of microphone");
        assert_eq!(pieces, 12, "every piece handed over");
    }

    /// Between two pieces the capture takes early looks at the last 4 s (every second while the model is quick): each
    /// ends where the microphone is, so what was just said goes on screen ~1 s later instead of up to 4 s; a piece is
    /// never held back for a look (a look is taken only when nothing waits), and none of it allocates once windows went
    /// round. The critic measured the burned caption 4,2–5,1 s behind the speech (one piece behind).
    #[test]
    fn early_looks_end_where_the_microphone_is_and_never_hold_a_piece() {
        use cast_capture::audio::AudioSink;
        static EVERY_SECOND: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(1);
        let (tx, rx) = async_channel::bounded(WINDOWS_WAITING);
        let (back_tx, back) = std::sync::mpsc::sync_channel(WINDOWS_WAITING + 2);
        for _ in 0..WINDOWS_WAITING + 2 {
            back_tx.try_send(Vec::with_capacity(RATE * CHANNELS * PIECE_S)).unwrap();
        }
        let mut s = PieceSink::new(tx, back);
        s.every = &EVERY_SECOND;
        // the sample at time t (s) carries t, so a window says what it holds
        let mut k = 0u64;
        let mut chunk = vec![0f32; 960 * 2];
        let mut feed = |s: &mut PieceSink, seconds: u64, out: &mut Vec<(bool, usize, f32, f32)>| {
            for _ in 0..seconds * 50 {
                for (i, pair) in chunk.chunks_mut(2).enumerate() {
                    pair.fill((k * 960 + i as u64) as f32 / RATE as f32);
                }
                s.samples(0, &chunk, 960, (10 * S + k * 20_000_000) as i64);
                k += 1;
                while let Ok(w) = rx.try_recv() {
                    let (early, b) = match w {
                        Window::Piece(b, _) => (false, b),
                        Window::Early(b) => (true, b),
                    };
                    out.push((early, b.len(), b[0], b[b.len() - 1]));
                    back_tx.try_send(b).unwrap();
                }
            }
        };
        let mut got = Vec::new();
        feed(&mut s, 8, &mut got);
        let sec = RATE * CHANNELS;
        let ends: Vec<(bool, usize, f32)> = got.iter().map(|(e, n, _, last)| (*e, *n / sec, (last * 10.0).round() / 10.0)).collect();
        // the first piece: looks at 1, 2 and 3 s (what there is so far), the piece at 4 s; the second: looks at the last
        // 4 s at 5, 6 and 7 s, the piece at 8 s
        assert_eq!(
            ends,
            vec![(true, 1, 1.0), (true, 2, 2.0), (true, 3, 3.0), (false, 4, 4.0), (true, 4, 5.0), (true, 4, 6.0), (true, 4, 7.0), (false, 4, 8.0)]
        );
        // a look of the second piece holds the last 4 s: from 1 s (in the piece before) to 5 s
        let (_, _, first, _) = got[4];
        assert!((first - 1.0).abs() < 1e-3, "{first}");
        // a piece waiting: no look is taken, and the piece is not held for one
        let mut waiting = Vec::new();
        let (tx2, rx2) = async_channel::bounded(WINDOWS_WAITING);
        let mut busy = PieceSink::new(tx2, std::sync::mpsc::sync_channel(1).1);
        busy.every = &EVERY_SECOND;
        let chunk = vec![0.1f32; 960 * 2];
        for k in 0..(8 * 50) {
            busy.samples(0, &chunk, 960, (S + k * 20_000_000) as i64);
        }
        while let Ok(w) = rx2.try_recv() {
            waiting.push(matches!(w, Window::Piece(..)));
        }
        assert_eq!(waiting, vec![true, true], "two pieces, nobody took them: no look in between, none dropped");
        // and none of it allocates, once windows went round
        let mut more = Vec::with_capacity(64);
        feed(&mut s, 8, &mut more);
        more.clear();
        let before = crate::counting::allocations();
        feed(&mut s, 12, &mut more);
        assert_eq!(crate::counting::allocations() - before, 0, "allocations in 12 s with a look every second");
        assert_eq!(more.iter().filter(|w| !w.0).count(), 3);
    }

    #[test]
    fn the_sink_hands_over_whole_pieces() {
        use cast_capture::audio::AudioSink;
        static NEVER: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
        let (tx, rx) = async_channel::bounded(2);
        let mut s = PieceSink::new(tx, std::sync::mpsc::sync_channel(1).1);
        s.every = &NEVER;
        let chunk = vec![0.1f32; 960 * 2];
        // 20 ms buffers, the first captured at 5 s
        let at = |k: u64| (5 * S + k * 20_000_000) as i64;
        for k in 0..199 {
            s.samples(0, &chunk, 960, at(k));
        }
        assert!(rx.try_recv().is_err(), "under 4 s");
        s.samples(0, &chunk, 960, at(199));
        let Ok(Window::Piece(piece, start)) = rx.try_recv() else { panic!("a piece") };
        assert_eq!(piece.len(), RATE * CHANNELS * PIECE_S);
        assert_eq!(start, Some(5 * S), "the moment of its first sample");
        // a buffer that crosses into the next piece: that one starts where its part of the buffer does
        let long = vec![0.1f32; 1440 * 2];
        for k in 0..133 {
            s.samples(0, &long, 1440, (9 * S + k * 30_000_000) as i64);
        }
        s.samples(0, &long, 1440, (9 * S + 133 * 30_000_000) as i64);
        let Ok(Window::Piece(_, start)) = rx.try_recv() else { panic!("a piece") };
        assert_eq!(start, Some(9 * S));
        assert_eq!(s.start_ns, Some(9 * S + 4 * S), "the rest of the last buffer begins the next piece");
        // an unknown moment stays unknown (that piece is never placed in a recording)
        let mut u = PieceSink::new(async_channel::bounded(1).0, std::sync::mpsc::sync_channel(1).1);
        u.start_ns = Some(1);
        u.samples(0, &chunk, 960, 0);
        assert_eq!(u.start_ns, None);
    }

    /// The real local voice model (LFM3-Audio through kalango-agente), when it is installed: a piece is transcribed and
    /// its file does not stay behind. All the tests with the real model: `KALANGO_AGENTE=… KALANGO_CAST_FALA=…
    /// KALANGO_CAST_RUNAWAY=… KALANGO_CAST_CORPUS=… cargo test -p kalango-cast-app captions -- --ignored`.
    #[test]
    #[ignore = "needs kalango-agente and the LFM3-Audio model"]
    fn the_local_model_transcribes_a_piece() {
        let _alone = model_alone();
        let bin = transcriber().expect("kalango-agente");
        let pcm: Vec<f32> = (0..RATE * PIECE_S)
            .flat_map(|i| {
                let v = (i as f32 * 220.0 * std::f32::consts::TAU / RATE as f32).sin() * 0.1;
                [v, v]
            })
            .collect();
        // a folder of its own: the other tests that ask the model (at the same time, in this process) never count here
        let dir = std::env::temp_dir().join(format!("kalango-cast-local-model-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let (text, took) = transcribe_in(&dir, &bin, &pcm, "pt").unwrap();
        println!("texto: {text:?} em {took:?}");
        assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 0, "the piece of sound is deleted");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Each piece (raw float stereo 48 kHz, `*.f32`) in the folders of KALANGO_CAST_CORPUS (separated by `:`) through
    /// what makes a caption: the gate ([`is_speech_like`]) and, when it passes, the real voice model in each language
    /// of KALANGO_CAST_LANGS (`pt,en,es`; pt when unset). One line per piece and language: the caption, or none.
    /// `KALANGO_CAST_CORPUS=… KALANGO_AGENTE=… cargo test -p kalango-cast-app corpus -- --ignored --nocapture`.
    #[test]
    #[ignore = "needs a corpus (KALANGO_CAST_CORPUS), kalango-agente and the LFM3-Audio model"]
    fn a_corpus_through_the_gate_and_the_model() {
        let _alone = model_alone();
        let bin = transcriber().expect("kalango-agente");
        let dirs = std::env::var("KALANGO_CAST_CORPUS").expect("KALANGO_CAST_CORPUS");
        let langs = std::env::var("KALANGO_CAST_LANGS").unwrap_or_else(|_| "pt".into());
        let mut files: Vec<PathBuf> = dirs
            .split(':')
            .flat_map(|d| std::fs::read_dir(d).unwrap().flatten().map(|e| e.path()))
            .filter(|p| p.extension().is_some_and(|e| e == "f32"))
            .collect();
        files.sort();
        let dir = std::env::temp_dir().join(format!("kalango-cast-corpus-{}", std::process::id()));
        let (mut passed, mut captions) = (0, 0);
        for p in &files {
            let name = p.file_stem().unwrap().to_string_lossy().to_string();
            let raw = std::fs::read(p).unwrap();
            let pcm: Vec<f32> = raw.chunks_exact(4).map(|b| f32::from_le_bytes([b[0], b[1], b[2], b[3]])).collect();
            if !is_speech_like(&pcm) {
                println!("{name}\tgate=false");
                continue;
            }
            passed += 1;
            for lang in langs.split(',') {
                let (text, took) = transcribe_in(&dir, &bin, &pcm, lang).unwrap_or_else(|e| (Some(format!("ERRO {e}")), Duration::ZERO));
                captions += usize::from(text.is_some());
                println!("{name}\tgate=true\t{lang}\t{:.1}s\t{text:?}", took.as_secs_f64());
            }
        }
        println!("pieces: {}, through the gate: {passed}, captions: {captions}", files.len());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
