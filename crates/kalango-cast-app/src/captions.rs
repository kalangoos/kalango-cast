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

use cast_core::clock::Spoken;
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
    transcriber_named(std::env::var_os("KALANGO_AGENTE"))
}

/// [`transcriber`] with `named` for `$KALANGO_AGENTE`.
fn transcriber_named(named: Option<std::ffi::OsString>) -> Option<PathBuf> {
    // (named, it is that one or none: a name with no program there is "not installed", never a program that fails)
    if let Some(p) = named.filter(|p| !p.is_empty()) {
        let p = PathBuf::from(p);
        return p.is_file().then_some(p);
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

/// Speech, as the detector's own defaults find it (the silero-vad package's `get_speech_timestamps`): a stretch of at
/// least 250 ms that starts at probability 0.5 (and ends under 0.35). A piece with less goes nowhere.
const SPEECH_THRESHOLD: f32 = 0.5;
const SPEECH_MIN_MS: u32 = 250;
/// Speech the detector is sure of: a stretch of 250 ms at probability 0.95 or more. The answers the voice model makes
/// up out of a sound are short ("Obrigado.", "Thank you.", "Hmm."): a short answer is kept only when the detector was
/// sure.
const SURE_THRESHOLD: f32 = 0.95;
const SURE_MIN_MS: u32 = 250;
/// A voice the detector hears at all: probability 0.3 or more (speech in a big room, or far, stays around 0.3 to 0.5;
/// a beep rarely gets there). An answer has at most 1 word plus [`WORDS_PER_S`] a second of it: the model writes a
/// whole sentence out of a notification ("So, what do you think?" out of half a second of a game's jingle).
const VOICE_THRESHOLD: f32 = 0.3;
/// A piece brought up by more than this before the detector counts as quiet ("boosted"): a few dB is a normal
/// microphone a little low, not speech from far away (measured: round 16; with 0, a -21 dBFS story was "boosted").
/// Speech at -18 dBFS is brought up by 7 to 10 dB and needs two answers; with the language pinned (round 17) Spanish
/// there loses nothing, and 6, 9 or 12 dB here add invented captions (r12: 4 → 6).
const BOOSTED_DB: f32 = 3.0;
/// Speech through a wall or a door ([`Hearing::muffled`]): its consonants' band (1.5 to 4 kHz) clearly does not rise
/// above the piece's floor — less than this ([`band_rises`]; through a wall it rose 0.7 dB at most, a thin door 3.5)…
const MUFFLED_RISE_DB: f32 = 2.0;
/// …and the speech's consonants are clearly this much or more below its low band (100 Hz to 1 kHz). Between real speech
/// and this nothing is muffled: the rule is the base's, a made-up phrase through a wall lost rather than a real caption
/// (round 23). Measured (round 23: the far-microphone/wall harness of round 22, r22/, and the 22nd critic's corpus made
/// again, r23/crit/ — eight far rooms, far, dark and quiet speech, seven walls —, 2 418 pieces of real speech and 947
/// through a wall, each at its level and under high shelves at 2 kHz of +-1.5 and +-3 dB and tilts of +-3 dB): real
/// speech whose consonants did not rise was at most 21.9 dB below at its level and 24.1 dB under any of those
/// equalisers (a far room of -10 dB facing away, at -42 dBFS); of the pieces through a wall, 596 of 947 are muffled
/// by both (the rest: a thin door, walls letting more through, or -36 to -40 dBFS where the room's noise fills the band).
const MUFFLED_TILT_DB: f32 = -28.0;
/// The voice a phrase takes, measured over every speed from 0.6x to 1.6x (Kokoro, pt/en/es, every stock phrase alone and
/// said two or three times, the builder's voices and the 18th critic's: 1 331 said clearly, round 19), with margins. At
/// least [`VOICE_MIN_MS`] and this much a syllable: the line under every phrase measured is 208 + 80 a syllable (the
/// fastest: a one-syllable word in 0.29 s, "Obrigado." alone in 0.58 s, "Obrigado, obrigado, obrigado." at 1.6x, 12
/// syllables, in 1.25 s), less a fifth. (A power plug's sound the model heard as "Obrigado." took 0.48 s: as fast as
/// speech, it is a caption; a documented limit. A chime's 0.4 s is not.)…
const SYLLABLE_MIN_MS: u32 = 65;
const VOICE_MIN_MS: u32 = 165;
/// …and at most [`PHRASE_PAUSE_MS`] (the pauses around it and its last word drawn out), this much a syllable and
/// [`WORD_GAP_MS`] between two words: the line over every phrase measured at 0.6x is 1 100 + 290 a syllable + 350 between
/// words ("Thanks, thanks." in 2.02 s, "Gracias, gracias, gracias." in 3.04 s, "Muchísimas gracias." in 2.5 s), plus
/// about 15%. Both lines, drawn from the builder's recordings alone, hold the critic's too.
const SYLLABLE_MAX_MS: u32 = 330;
const WORD_GAP_MS: u32 = 400;
const PHRASE_PAUSE_MS: u32 = 1250;
/// Of a phrase said clearly the detector is sure of all of its voice but this much (its ramp at the start and the end:
/// most of a one-syllable word)…
const SURE_RAMP_MS: u32 = 250;
/// …and this much more for each pause between the repetitions of a phrase said over and over (the detector dips there:
/// "Thank you, thank you." said clearly, 1.22 s with 288 ms unsure; "Bye bye." at 1.5x, 320 of 672; the most a pause
/// took, measured over every speed, was 70 ms past the ramp)…
const PAUSE_RAMP_MS: u32 = 100;
/// …or, for a stock phrase with one more word ([`stock_with_a_word`]: "Ah, thank you.", "Gracias a todos.", "Thank you,
/// sir."), this share of the speech the detector found: that word is often a sound said softly, or a name, the detector
/// is less sure of. Measured (round 21) over the speech of the 596 such answers said in every corpus, the most unsure
/// one the detector was sure of at all was 31% ("São obrigadas."); the muffled "Thank you, sir." it made up was 37.5%.
const WITH_A_WORD_UNSURE_SHARE: u32 = 35;
/// …or this share of it, in percent, when that is more (the pauses between the repetitions of a long phrase: "Thanks, thanks, thanks." slowly, 15% unsure).
const UNSURE_SHARE: u32 = 18;
/// An answer of this many words or fewer that cannot fill the speech heard ([`Hearing::outlasts`]) is not what was said
/// ("Okay." out of 3.3 s of muffled speech in another language).
const FEW_WORDS: usize = 1;

/// Speech the detector is sure of for this long (and not brought up by the gain) is clearly speech: three quarters of
/// the piece (with 1 s, a TV through a wall, loud, passed on one answer).
const SAFE_SURE_MS: u32 = 3000;
/// The second answer, for a piece that is not clearly speech, is on the piece from this much later.
const SECOND_CUT_MS: u64 = 250;
/// The two answers agree when [`agreement`] is this or more.
const AGREE: f32 = 0.75;

/// How much two answers of the same sound say the same, 0 to 1: the shorter one's letters and digits (lower case,
/// nothing else) found inside the longer one's, 1 minus the edit distance over the shorter's length (the longer's start
/// and end are free: the later cut loses the first words, or the model leaves a start out of one answer). 0 when the
/// shorter is under half the longer. (The words' F1 was weaker: two inventions share "the", "is", "de", "que".)
fn agreement(a: &str, b: &str) -> f32 {
    let (a, b) = (letters(a), letters(b));
    let (long, short) = if a.len() >= b.len() { (a, b) } else { (b, a) };
    if short.is_empty() || short.len() * 2 < long.len() {
        return 0.0;
    }
    found_in(&short, &long)
}

/// A first answer is part of a fuller second one: the model left out a start the later cut still has ("You can build
/// complex multi-step" / "Zoom and human in the loop interrupts. You can build complex multi-stack"). The first, of
/// [`PART_MIN_LETTERS`] or more, found inside the longer second at [`PART_OF`] or more.
fn part_of(first: &str, later: &str) -> bool {
    let (first, later) = (letters(first), letters(later));
    first.len() >= PART_MIN_LETTERS && first.len() < later.len() && found_in(&first, &later) >= PART_OF
}

/// A first answer found inside a longer second at this or more is part of it ([`part_of`]).
const PART_OF: f32 = 0.9;
/// …when it has at least this many letters ("Thank you." is not found to be part of anything).
const PART_MIN_LETTERS: usize = 12;

/// The letters and digits of `t`, lower case.
fn letters(t: &str) -> Vec<char> {
    t.chars().filter(|c| c.is_alphanumeric()).flat_map(char::to_lowercase).collect()
}

/// How well `short` is found inside `long`, 0 to 1: 1 minus the edit distance over `short`'s length, `long`'s start and
/// end free.
fn found_in(short: &[char], long: &[char]) -> f32 {
    if short.is_empty() {
        return 0.0;
    }
    let mut row: Vec<usize> = (0..=short.len()).collect();
    let mut best = short.len();
    for x in long {
        let mut diag = row[0];
        row[0] = 0;
        for (j, y) in short.iter().enumerate() {
            let here = (row[j + 1] + 1).min(row[j] + 1).min(diag + usize::from(x != y));
            diag = row[j + 1];
            row[j + 1] = here;
        }
        best = best.min(row[short.len()]);
    }
    1.0 - best as f32 / short.len() as f32
}

/// One answer of the voice model: its text (None: no speech), the time it took, and how sure it was of it when it says
/// ([`confidence_of`]).
type Answer = (Option<String>, Duration, Option<Sure>);

/// How sure the model was of an answer (the kalango-agente's `--json transcrever`, protocol 2).
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Sure {
    /// The mean probability of its tokens, 0 to 1 (`confianca`; or e to `logprob_medio`).
    pub mean: f32,
    /// The least probable token's probability (`prob_minima`), when said.
    pub least: Option<f32>,
    /// It hit its cap of tokens for the sound's length (`cortada`): it ran on, never a caption.
    pub cut: bool,
}

/// Below this mean, an answer is no caption (nor a second answer that agrees). Measured with the kalango-agente that says
/// it, on all the critics' corpora (docs/MODELO-VAD.md, round 15): real speech in its own language 1745 -> 1740 captions
/// (the five lost mostly wrong: "A coisa não change as vezes"), invented 41 -> 27; 0.93, its own suggestion, kept only
/// 95 of 208 real unclear pieces in r14.
const MIN_CONFIDENCE: f32 = 0.60;

/// How sure the model was of its answer, when its `--json` answer says it: `confianca` (0 to 1) or `logprob_medio`
/// (0 or less: e to it), with `prob_minima` and `cortada`. None when it does not say (an older kalango-agente, or no
/// token written): the answer is judged as before.
pub fn confidence_of(answer: &str) -> Option<Sure> {
    let v: Value = serde_json::from_str(answer.lines().last()?).ok()?;
    let p = |x: f64| (x.is_finite() && (0.0..=1.0).contains(&x)).then_some(x as f32);
    let mean = match (v.get("confianca").and_then(Value::as_f64), v.get("logprob_medio").and_then(Value::as_f64)) {
        (Some(c), _) => p(c)?,
        (None, Some(lp)) if lp <= 0.0 => p(lp.exp())?,
        _ => return None,
    };
    let least = v.get("prob_minima").and_then(Value::as_f64).and_then(p);
    Some(Sure { mean, least, cut: v.get("cortada").and_then(Value::as_bool).unwrap_or(false) })
}

/// The mark a kalango-agente that says how sure it was carries in its file.
const CONFIDENCE_MARK: &[u8] = b"kalango-agente:transcrever:confianca";
/// The mark of one that answers `capacidades` (its protocols, without doing anything).
const CAPABILITIES_MARK: &[u8] = b"kalango-agente:comando:capacidades";
/// The mark of one that translates captions (`traduzir`, with the local text model).
const TRANSLATE_MARK: &[u8] = b"kalango-agente:comando:traduzir";

/// What a kalango-agente says about its transcription: whether it says how sure it was (its `confianca`,
/// `prob_minima`, `cortada` mean what [`confidence_of`] reads), and the languages it asks the voice model for.
#[derive(Clone, Debug, PartialEq)]
struct AgentCaptions {
    says_how_sure: bool,
    languages: Vec<String>,
    /// The languages its `traduzir` writes (none: it does not translate).
    translates: Vec<String>,
}

/// While Spanish is off on the page, it looks again this often (s; 1 in the tests, which wait for it).
#[cfg(not(test))]
const SPANISH_LOOK_EVERY_S: u32 = 20;
#[cfg(test)]
const SPANISH_LOOK_EVERY_S: u32 = 1;

/// The languages every kalango-agente transcribes in, asked by the locale: Portuguese (its catalog) and English (the
/// rest). Another one (Spanish) only when its `capacidades` lists it in `transcrever_idiomas` (before, an "es_ES"
/// locale asked the model for English).
const ALWAYS_TRANSCRIBED: [&str; 2] = ["pt", "en"];

/// How long `capacidades` may take before it counts as not answering.
const CAPABILITIES_WITHIN: Duration = Duration::from_secs(10);
/// After `capacidades` failed, it is asked again this much later, then twice as long each time…
const CAPABILITIES_RETRY_FIRST: Duration = Duration::from_secs(15);
/// …up to this.
const CAPABILITIES_RETRY_MOST: Duration = Duration::from_secs(600);

/// What is known of one kalango-agente file: what it says, and — when `capacidades` failed — when to ask again and
/// how long the wait after that one is.
#[derive(Clone)]
struct Known {
    file: FileKey,
    captions: AgentCaptions,
    retry: Option<(Instant, Duration)>,
    /// What `capacidades` last answered at this path, this file or one before it: kept while a changed file's has not
    /// answered yet (a timeout is not "no Spanish").
    answered: Option<AgentCaptions>,
}

/// What the kalango-agente at `bin` says ([`AgentCaptions`]): its file's marks, and `capacidades` when it has that
/// command's mark (never asked of one without it: an unknown word would go to the general agent). Kept per file and
/// change when it answered; when it failed (an error, [`CAPABILITIES_WITHIN`] without an answer, an answer that is not
/// JSON: a machine busy at start) what the marks say is used and it is asked again after [`CAPABILITIES_RETRY_FIRST`],
/// twice as long each time up to [`CAPABILITIES_RETRY_MOST`] — never "no Spanish and no confidence" for the whole
/// session because of one slow start.
fn agent_captions(bin: &Path) -> AgentCaptions {
    agent_captions_at(bin, Instant::now())
}

/// What is known of each kalango-agente file (one entry per path: a test's kalango-agente never pushes out another's).
static KNOWN: std::sync::Mutex<Vec<Known>> = std::sync::Mutex::new(Vec::new());
/// The files whose `capacidades` is being asked on a thread of its own ([`agent_captions_now`]).
static ASKING: std::sync::Mutex<Vec<PathBuf>> = std::sync::Mutex::new(Vec::new());

/// What every kalango-agente transcribes in, and no confidence: what is assumed of one nothing is known of.
fn basic_captions() -> AgentCaptions {
    AgentCaptions { says_how_sure: false, languages: ALWAYS_TRANSCRIBED.iter().map(|l| l.to_string()).collect(), translates: Vec::new() }
}

/// A file as the cache knows it: its path, when it changed, its length and its inode (another file renamed over it, even
/// with the same time and length, is another one).
type FileKey = (PathBuf, std::time::SystemTime, u64, u64);
fn file_key(bin: &Path) -> Option<FileKey> {
    use std::os::unix::fs::MetadataExt as _;
    let meta = std::fs::metadata(bin).ok()?;
    Some((bin.to_path_buf(), meta.modified().unwrap_or(std::time::UNIX_EPOCH), meta.len(), meta.ino()))
}

/// Which of `want` the file at `bin` holds (read in pieces of 1 MiB; nothing when it is not a plain file).
fn file_marks(bin: &Path, want: &[&[u8]]) -> Vec<bool> {
    use std::io::Read as _;
    let mut found = vec![false; want.len()];
    if !std::fs::metadata(bin).is_ok_and(|m| m.is_file()) {
        return found;
    }
    let longest = want.iter().map(|m| m.len()).max().unwrap_or(0);
    let Ok(mut f) = std::fs::File::open(bin) else { return found };
    let (mut chunk, mut carry) = (vec![0u8; 1 << 20], Vec::new());
    while let Ok(n) = f.read(&mut chunk) {
        if n == 0 {
            break;
        }
        carry.extend_from_slice(&chunk[..n]);
        for (i, m) in want.iter().enumerate() {
            found[i] = found[i] || carry.windows(m.len()).any(|w| w == *m);
        }
        let keep = carry.len().saturating_sub(longest);
        carry.drain(..keep);
    }
    found
}

/// [`agent_captions`] without ever waiting for `capacidades`: what is known of the file, or what its marks say, while
/// `capacidades` — never asked yet, or due again after a failure — is asked on a thread of its own (once at a time per
/// file). The caption worker reads this: a kalango-agente that hangs on `capacidades` ([`CAPABILITIES_WITHIN`]) never
/// delays a caption.
fn agent_captions_now(bin: &Path) -> AgentCaptions {
    let Some(key) = file_key(bin) else { return basic_captions() };
    let (known, last) = {
        let all = KNOWN.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        let at_path = all.iter().find(|k| k.file.0 == key.0);
        (at_path.filter(|k| k.file == key).cloned(), at_path.and_then(|k| k.answered.clone()))
    };
    if let Some(k) = &known {
        if k.retry.is_none_or(|(at, _)| Instant::now() < at) {
            return k.captions.clone();
        }
    }
    let mut asking = ASKING.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    if !asking.contains(&key.0) {
        asking.push(key.0.clone());
        let bin = bin.to_path_buf();
        std::thread::spawn(move || {
            agent_captions_at(&bin, Instant::now());
            ASKING.lock().unwrap_or_else(std::sync::PoisonError::into_inner).retain(|p| *p != bin);
        });
    }
    drop(asking);
    known.map(|k| k.captions).or(last).unwrap_or_else(|| {
        let marks = file_marks(bin, &[CONFIDENCE_MARK, TRANSLATE_MARK]);
        AgentCaptions { says_how_sure: marks[0], translates: translated_by_mark(marks[1]), ..basic_captions() }
    })
}

/// [`agent_captions`] at the moment `now`.
fn agent_captions_at(bin: &Path, now: Instant) -> AgentCaptions {
    let basic = basic_captions;
    let Some(key) = file_key(bin) else { return basic() };
    let (before, last) = {
        let all = KNOWN.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        let at_path = all.iter().find(|k| k.file.0 == key.0);
        (at_path.filter(|k| k.file == key).cloned(), at_path.and_then(|k| k.answered.clone()))
    };
    if let Some(k) = &before {
        if k.retry.is_none_or(|(at, _)| now < at) {
            return k.captions.clone();
        }
    }
    let found = file_marks(bin, &[CONFIDENCE_MARK, CAPABILITIES_MARK, TRANSLATE_MARK]);
    let capabilities = found[1]
        .then(|| {
            // (never more: a model starting meanwhile — "· " on its error output — is no reason to wait 150 s for a list)
            run_watched(
                crate::model_servers::for_agent(closing_inherited(
                    std::process::Command::new(bin).args(["--json", "capacidades"]).stdin(std::process::Stdio::null()),
                )),
                CAPABILITIES_WITHIN,
                CAPABILITIES_WITHIN,
            )
            .ok()
            .filter(|(ok, _, _)| *ok)
            .and_then(|(_, out, _)| serde_json::from_slice::<Value>(&out).ok())
        })
        .flatten();
    // asked and not answered: ask again later, twice as long after each failure
    let retry = (found[1] && capabilities.is_none()).then(|| {
        let wait = before.as_ref().and_then(|k| k.retry).map_or(CAPABILITIES_RETRY_FIRST, |(_, w)| (w * 2).min(CAPABILITIES_RETRY_MOST));
        (now + wait, wait)
    });
    let mut known = basic();
    known.says_how_sure = found[0] || capabilities.as_ref().and_then(|v| v["protocolos"]["transcrever"].as_u64()).is_some_and(|n| n >= 2);
    for l in capabilities.as_ref().and_then(|v| v["transcrever_idiomas"].as_array()).into_iter().flatten().filter_map(Value::as_str) {
        if !known.languages.iter().any(|k| k == l) {
            known.languages.push(l.to_string());
        }
    }
    // the languages it translates into: what `capacidades` lists, or (not answered) every one its mark promises
    known.translates = match capabilities.as_ref().filter(|v| v["protocolos"]["traduzir"].as_u64().is_some_and(|n| n >= 1)) {
        Some(v) => v["traduzir_idiomas"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
            .filter(|l| TRANSLATION_LANGUAGES.iter().any(|(c, _)| c == l))
            .map(str::to_string)
            .collect(),
        None if capabilities.is_none() => translated_by_mark(found[2]),
        None => Vec::new(),
    };
    // not answered (yet): what this path last answered, when it did, until this file answers
    let answered = if capabilities.is_some() { Some(known.clone()) } else { last };
    if retry.is_some() {
        if let Some(a) = &answered {
            known = a.clone();
        }
    }
    let mut all = KNOWN.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    all.retain(|k| k.file.0 != key.0);
    all.push(Known { file: key, captions: known.clone(), retry, answered });
    known
}

/// Whether the kalango-agente at `bin` says how sure it was ([`agent_captions`]; the worker reads
/// [`agent_captions_now`], which never waits).
#[cfg(test)]
fn says_how_sure(bin: &Path) -> bool {
    agent_captions(bin).says_how_sure
}

/// Whether the kalango-agente at `bin` asks the voice model for `language` (pt, en; es only when it says so).
pub fn transcribes_in(bin: &Path, language: &str) -> bool {
    agent_captions(bin).languages.iter().any(|l| l == language)
}

/// The languages captions may be translated into (`kalango-agente traduzir`, the local text model), with the names the
/// page shows: the ones measured (docs/MODELO-VAD.md, "Tradução").
pub const TRANSLATION_LANGUAGES: [(&str, &str); 6] =
    [("pt", "Português"), ("en", "English"), ("es", "Español"), ("fr", "Français"), ("de", "Deutsch"), ("it", "Italiano")];

/// What a kalango-agente that carries the `traduzir` mark translates into before its `capacidades` answers: all of
/// [`TRANSLATION_LANGUAGES`] (the first build with it has every one).
fn translated_by_mark(mark: bool) -> Vec<String> {
    if mark {
        TRANSLATION_LANGUAGES.iter().map(|(c, _)| c.to_string()).collect()
    } else {
        Vec::new()
    }
}

/// The languages the kalango-agente at `bin` translates captions into (none: it does not translate).
pub fn translates_into(bin: &Path) -> Vec<String> {
    agent_captions(bin).translates
}

/// A piece's caption (None: none), the time the model took, and its second answer when one was asked for.
type Captioned = (Option<String>, Duration, Option<Option<String>>);

/// The caption of a piece in which the gate `heard` speech, in `language` (the one asked for): the model's answer
/// (`transcribe`), unless it looks made up; and, when the piece is not clearly speech ([`Hearing::is_clearly_speech`]),
/// only if a second answer, on the piece from [`SECOND_CUT_MS`] later (a quarter of a shorter piece), agrees with it
/// ([`AGREE`]): what the model makes up out of sound nobody can make out (a TV through a wall, a door) changes from one
/// try to the next; what was said does not. A first answer that is part of a fuller second one also stands
/// ([`part_of`]). An answer in another language than `language`, when another one is in it, is a translation, not a
/// hearing: it counts as none, and earns one more try on a later cut. An answer of [`RESCUE_WORDS`] or more the model
/// was [`RESCUE_CONFIDENCE`] sure of stands when every other one says next to nothing (nothing, a tag, one or two words
/// that are no stock phrase, a translation, a made-up form; a stock phrase in any form says something). Returns the
/// caption, the time taken and the second answer when one was asked for.
fn caption_of(
    piece: &[f32],
    heard: Hearing,
    language: &str,
    mut transcribe: impl FnMut(&[f32]) -> Result<Answer, String>,
) -> Result<Captioned, String> {
    let (text, mut took, sure) = transcribe(piece)?;
    // a model that says how sure it was: an answer that ran on (its cap of tokens), or one it was not sure of, is never
    // a caption
    let unsure = |c: Option<Sure>| c.is_some_and(|c| c.cut || c.mean < MIN_CONFIDENCE);
    let usable = |t: Option<String>, c: Option<Sure>| t.filter(|t| !looks_made_up(t, heard) && !unsure(c));
    // what each answer said (for the rescue: judged on its words, whatever the model's confidence)
    let mut said = vec![text.clone()];
    let text = usable(text, sure);
    let skip = (SECOND_CUT_MS as usize * RATE / 1000).min(piece.len() / CHANNELS / 4) * CHANNELS;
    if text.is_none() || heard.is_clearly_speech() || skip == 0 {
        return Ok((text, took, None));
    }
    let mut answers = vec![(text, sure)];
    let (again, more, sure_again) = transcribe(&piece[skip..])?;
    took += more;
    let second = again.clone();
    said.push(again.clone());
    answers.push((usable(again, sure_again), sure_again));
    // a translation: an answer leaning to another language when another one leans to the language asked for (the
    // model heard that language and wrote it in another), told by the answers' scores ([`leaning`]) — never given up on
    // because one of them is not clear by itself; answers all in another language are what was spoken (the person speaks
    // another language than the one picked: the page says so) and are compared as they are
    let heard_in = |answers: &[(Option<String>, Option<Sure>)]| answers.iter().any(|(t, _)| t.as_deref().is_some_and(|t| leaning(t, language) > 0.0));
    // (one or two words say next to nothing of their language: "a vos." is no translation of "Ya voy.")
    let in_another = |t: &str| words_of(t).len() >= 3 && leaning(t, language) < 0.0;
    let mixed = |answers: &[(Option<String>, Option<Sure>)]| heard_in(answers) && answers.iter().any(|(t, _)| t.as_deref().is_some_and(in_another));
    // a translation among the two: one more try, on a later cut
    if mixed(&answers) && piece.len() > 2 * skip {
        let (third, more, sure_third) = transcribe(&piece[2 * skip..])?;
        took += more;
        said.push(third.clone());
        answers.push((usable(third, sure_third), sure_third));
    }
    let translating = heard_in(&answers);
    let translated = |t: &str| translating && in_another(t);
    // the answers in the language asked for, in order
    let ours: Vec<(usize, &str, Option<Sure>)> =
        answers.iter().enumerate().filter_map(|(i, (t, c))| t.as_deref().filter(|t| !translated(t)).map(|t| (i, t, *c))).collect();
    let agreed = ours
        .iter()
        .enumerate()
        .find_map(|(k, (_, a, _))| ours[k + 1..].iter().any(|(_, b, _)| agreement(a, b) >= AGREE || part_of(a, b)).then_some(a.to_string()));
    // one that says next to nothing does not overrule one of several words the model was sure of ("Era uma vez num
    // tempo em que as máquinas…" / nothing; "El partido se suspendió…" / "The match was suspended…"). Next to
    // nothing is judged on the words the model gave, whatever its confidence: none, a translation, or one or two other
    // words or a form nobody says ([`looks_made_up`]: hesitations, a word over and over). A stock phrase in any form —
    // alone, over and over or with one more word ("Obrigado.", "Obrigado, mãe.", "Oh, thanks.", "Bye, bye.") — says
    // something: what was said, often (round 24: a "Thank you." beside a made-up first answer through a door, where
    // "Thank you." was said), as do several other words: no caption stands. A tag is no phrase anybody says
    // ([`NOT_SAID`]: "[Música]", a subtitles credit): it says nothing
    let says_little = |t: &Option<String>| {
        t.as_deref().is_none_or(|t| {
            // a tag or a credit says nothing, however surely it was heard (round 24: heard surely, a credit of five
            // words fell into "several words")
            if NOT_SAID.contains(&stock_form(t).as_str()) {
                return true;
            }
            // a stock phrase in any language says something, before it could be taken for a translation ("Thank you
            // so much." beside a Portuguese first answer, round 24)
            let stock = stock_phrase(t) || stock_with_a_word(t);
            !stock && (translated(t) || words_of(t).len() <= 2 || looks_made_up(t, heard))
        })
    };
    let rescued = || {
        ours.iter()
            .find(|(i, t, c)| {
                words_of(t).len() >= RESCUE_WORDS
                    && c.is_some_and(|c| c.mean >= RESCUE_CONFIDENCE)
                    && said.iter().enumerate().all(|(j, o)| j == *i || says_little(o))
            })
            .map(|(_, t, _)| t.to_string())
    };
    Ok((agreed.or_else(rescued), took, Some(second)))
}

/// A first answer of this many words or more…
const RESCUE_WORDS: usize = 4;
/// …that the model was this sure of stands when the second answer says next to nothing (measured: docs/MODELO-VAD.md,
/// round 16).
const RESCUE_CONFIDENCE: f32 = 0.85;

/// The words of `t`, lower case: letters and digits, and an apostrophe inside a word ("I'm", "don't" are one word).
fn words_of(t: &str) -> Vec<String> {
    t.split(|c: char| !c.is_alphanumeric() && c != '\'' && c != '’')
        .map(|w| w.trim_matches(|c| c == '\'' || c == '’'))
        .filter(|w| !w.is_empty())
        .map(str::to_lowercase)
        .collect()
}

/// The syllables of `t`: in each word, each run of vowels (a "y" after the first letter is one), at least one a word
/// ("Obrigado" 4, "gracias" 2, "thank you" 2, "bye" 1, "muito" 2).
pub(crate) fn syllables(t: &str) -> u32 {
    words_of(t)
        .iter()
        .map(|w| {
            let vowel = |(i, c): (usize, char)| "aeiouáéíóúâêôãõàü".contains(c) || (c == 'y' && i > 0);
            let flags: Vec<bool> = w.chars().enumerate().map(vowel).collect();
            let runs = flags.iter().enumerate().filter(|(i, v)| **v && (*i == 0 || !flags[i - 1])).count() as u32;
            runs.max(1)
        })
        .sum()
}

/// Whether `t` is, alone, one of the answers the model writes out of sounds ([`OUT_OF_SOUNDS`]), in any of its forms
/// ([`stock_form`]): "Obrigados.", "Muito obrigada!", "THANK YOU", "Thank you very much.", "Tchau, tchau.".
fn stock_phrase(t: &str) -> bool {
    OUT_OF_SOUNDS.contains(&stock_form(t).as_str())
}

/// One form for the ways a stock phrase is written: its words in lower case, the plural and the feminine folded
/// ([`FOLDED`]), the words that only make it stronger left out ([`STRONGER`]: all of them when that is all there is),
/// and a phrase said over and over once ("Thank you, thank you.", "Gracias, gracias, gracias.", "Muito obrigado, muito
/// obrigado.").
fn stock_form(t: &str) -> String {
    stock_parts(t).0
}

/// [`stock_form`], and how many times the phrase is said ("Muito obrigado, muito obrigado." 2, "Bye, bye, bye." 3).
fn stock_parts(t: &str) -> (String, u32) {
    let words: Vec<String> = words_of(t).into_iter().map(|w| FOLDED.iter().find(|(f, _)| *f == w).map_or(w, |(_, to)| (*to).to_string())).collect();
    let plain: Vec<&String> = words.iter().filter(|w| !STRONGER.contains(&w.as_str())).collect();
    let plain = if plain.is_empty() { words.iter().collect() } else { plain };
    // the shortest run of words the whole is that run over and over
    let unit = (1..=plain.len()).find(|n| plain.len() % n == 0 && plain.chunks(*n).all(|c| c == &plain[..*n])).unwrap_or(plain.len());
    (plain[..unit].iter().map(|w| w.as_str()).collect::<Vec<_>>().join(" "), (plain.len() / unit.max(1)) as u32)
}

/// A stock phrase, said any number of times, with one more word anywhere in it — a sound or a real word: "Ah,
/// obrigado.", "Ah, obrigado, obrigado.", "Gracias a todos.", "Thanks, thanks, thanks, sir.": what is left without that
/// word is a stock phrase ([`looks_made_up`] judges it as the phrase only when it was heard through a wall).
fn stock_with_a_word(t: &str) -> bool {
    let words = words_of(t);
    words.len() >= 2
        && (0..words.len()).any(|i| {
            let rest: Vec<&str> = words.iter().enumerate().filter(|(k, _)| *k != i).map(|(_, w)| w.as_str()).collect();
            stock_phrase(&rest.join(" "))
        })
}

/// The forms of a word folded into one ([`stock_form`]).
const FOLDED: &[(&str, &str)] = &[
    ("obrigada", "obrigado"),
    ("obrigados", "obrigado"),
    ("obrigadas", "obrigado"),
    ("obrigadão", "obrigado"),
    ("obrigadíssimo", "obrigado"),
    ("obrigadíssima", "obrigado"),
    ("valeus", "valeu"),
];
/// Words that only make a stock phrase stronger ("Muito obrigado.", "Thank you so much.", "Thanks a lot.", "Muchas
/// gracias.").
const STRONGER: [&str; 9] = ["muito", "muitíssimo", "very", "much", "so", "a", "lot", "muchas", "muchísimas"];

/// Fast speech (4 to 6 words a second).
const WORDS_PER_S: u32 = 6;
/// The stock forms ([`OUT_OF_SOUNDS`]) nobody says: tags and credits the model writes over sound ("[Música]",
/// "Legendas pela comunidade Amara.org").
const NOT_SAID: [&str; 4] = ["música", "music", "legendas pela comunidade amara org", "subtitles by the amara org community"];

/// What the voice model writes out of a sound it took for speech (a charger's chime: "Obrigado."; music: "Thank you.",
/// "Legendas pela comunidade Amara.org"; muffled, scrambled or vocoded speech, speech through a wall: "Obrigado." two
/// and three times, 0.83 to 0.97 sure), in its one form ([`stock_form`]): such an answer alone is a caption only when
/// said clearly ([`Hearing::says_clearly`]); said in a sentence it is a caption as any other.
const OUT_OF_SOUNDS: [&str; 16] = [
    "obrigado",
    "thank you",
    "thanks",
    "thanks for watching",
    "thank you for watching",
    "tchau",
    "bye",
    "gracias",
    "adiós",
    "adios",
    "valeu",
    "you",
    "música",
    "music",
    "legendas pela comunidade amara org",
    "subtitles by the amara org community",
];
/// Hesitation sounds, and the small words said with them ("So uhm, uh,": what the model writes for speech in another
/// language than the one chosen): an answer of these alone is not a caption.
const HESITATIONS: [&str; 24] = [
    "uh", "uhh", "uhm", "um", "umm", "hm", "hmm", "hmmm", "mm", "mmm", "mhm", "ah", "ahh", "eh", "ehh", "er", "erm", "hã", "ã", "ahn", "hum", "éh",
    "uhn", "ehm",
];
const WITH_HESITATIONS: [&str; 10] = ["so", "well", "and", "oh", "e", "então", "é", "tipo", "ok", "okay"];
/// Below this (the loudest 32 ms of the piece), nothing is heard and the detector is not even run (a muted
/// microphone, silence): quiet speech is far louder (-55 dBFS is kept).
const SILENCE_DBFS: f32 = -70.0;

/// What the speech detector ([`cast_vad`], a trained model: Silero VAD) heard in a piece.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Hearing {
    /// Milliseconds of speech ([`SPEECH_THRESHOLD`]).
    pub speech_ms: u32,
    /// Milliseconds of speech the detector is sure of ([`SURE_THRESHOLD`]).
    pub sure_ms: u32,
    /// Milliseconds of a voice at all: from the first 32 ms step at [`VOICE_THRESHOLD`] or over to the last (in a big
    /// room, or quiet, the steps in between dip under it while the person goes on speaking).
    pub voice_ms: u32,
    /// The piece was quiet and brought up for the detector ([`level_gain_db`]): what it heard may be speech nobody can
    /// make out (a TV in another room, someone behind a door), and the voice model writes text nobody said out of it.
    pub boosted: bool,
    /// What was heard is speech through a wall or a door: the consonants' band gone ([`MUFFLED_RISE_DB`],
    /// [`MUFFLED_TILT_DB`]). A far microphone keeps it under the room's echo, however quiet.
    pub muffled: bool,
}

impl Hearing {
    /// Someone spoke (a stretch of [`SPEECH_MIN_MS`] or more: shorter ones are not counted): the piece goes to the
    /// voice model.
    pub fn is_speech(&self) -> bool {
        self.speech_ms > 0
    }

    /// The detector is sure someone spoke (a stretch of [`SURE_MIN_MS`] or more): the piece is never skipped.
    pub fn is_sure(&self) -> bool {
        self.sure_ms > 0
    }

    /// Clearly speech: loud enough not to need the gain, and [`SAFE_SURE_MS`] or more of speech the detector is sure
    /// of. Its caption is taken from one answer; any other piece's needs a second one that agrees ([`caption_of`]).
    pub fn is_clearly_speech(&self) -> bool {
        !self.boosted && self.sure_ms >= SAFE_SURE_MS
    }

    /// The voice heard fits the words of `text`: no shorter than they take said fast ([`VOICE_MIN_MS`] and
    /// [`SYLLABLE_MIN_MS`] a syllable), and not longer than they take said slowly ([`Hearing::outlasts`]).
    pub fn fits(&self, text: &str) -> bool {
        self.voice_ms >= VOICE_MIN_MS + SYLLABLE_MIN_MS * syllables(text) && !self.outlasts(text)
    }

    /// The voice heard is longer than the words of `text` take, slowly said: [`PHRASE_PAUSE_MS`], its syllables at
    /// [`SYLLABLE_MAX_MS`] and [`WORD_GAP_MS`] between two words.
    pub fn outlasts(&self, text: &str) -> bool {
        let gaps = (words_of(text).len() as u32).saturating_sub(1);
        self.voice_ms > PHRASE_PAUSE_MS + SYLLABLE_MAX_MS * syllables(text) + WORD_GAP_MS * gaps
    }

    /// The words of `text` said clearly ("Obrigado.", "Thank you, thank you.", "Gracias, gracias, gracias." alone): a
    /// voice that fits them ([`Hearing::fits`]), and the detector sure of all of it but its ramp ([`SURE_RAMP_MS`], and
    /// [`PAUSE_RAMP_MS`] for each pause between repetitions) or [`UNSURE_SHARE`] of it. What the model makes a stock phrase out of is a voice the detector is not sure of
    /// (through a wall, muffled, vocoded), one too long for it (a crowd, music, a sentence it did not make out), or one
    /// too short (a chime).
    pub fn says_clearly(&self, text: &str) -> bool {
        let pauses = stock_parts(text).1.saturating_sub(1);
        let share = if stock_phrase(text) { UNSURE_SHARE } else { WITH_A_WORD_UNSURE_SHARE };
        let unsure = (SURE_RAMP_MS + PAUSE_RAMP_MS * pauses).max(self.voice_ms * share / 100);
        self.voice_ms <= self.sure_ms + unsure && self.fits(text)
    }
}

/// The gate before the voice model: the speech detector and its buffers (one per worker; the model loads in tens of
/// milliseconds). Only speech goes to the voice model, which would otherwise write words out of silence, a
/// notification, a melody or a drum ("Obrigado.", "Okay, okay.") and spend the GPU for nothing.
pub struct Gate {
    vad: cast_vad::Vad,
    /// The piece at 16 kHz mono, and the detector's probabilities (reused from piece to piece).
    mono: Vec<f32>,
    probabilities: Vec<f32>,
    /// The pieces the detector ran on (a silent one is not).
    runs: u64,
    /// The gain the last piece was brought up by before the detector, in dB (for measuring: the corpus test prints it).
    #[cfg(test)]
    last_gain_db: f32,
    /// How far the last piece's two bands rose above its floor ([`band_rises`]; for measuring).
    #[cfg(test)]
    last_bands: (f32, f32, f32),
}

impl Gate {
    pub fn new() -> Result<Gate, String> {
        let frames = PIECE_S * cast_vad::RATE;
        Ok(Gate {
            vad: cast_vad::Vad::new()?,
            mono: Vec::with_capacity(frames),
            probabilities: Vec::with_capacity(frames / cast_vad::FRAME),
            runs: 0,
            #[cfg(test)]
            last_gain_db: 0.0,
            #[cfg(test)]
            last_bands: (0.0, 0.0, 0.0),
        })
    }

    /// The last piece the detector heard speech in, as it heard it (16 kHz mono, brought up when it was quiet), and its
    /// probabilities (one per 32 ms): what the speaker turns are told from. Only after a [`Gate::hear`] that heard speech
    /// (a silent piece leaves the probabilities of the one before).
    pub fn heard_now(&self) -> (&[f32], &[f32]) {
        (&self.mono, &self.probabilities)
    }

    /// What the detector hears in a piece (48 kHz stereo, as captured), averaged down to 16 kHz mono as the voice
    /// model gets it ([`wav_16k_mono`]). A detector that fails (it should not: it ran once when loaded) hears nothing.
    pub fn hear(&mut self, piece: &[f32]) -> Hearing {
        self.mono.clear();
        let down = piece
            .as_chunks::<{ 3 * CHANNELS }>()
            .0
            .iter()
            .map(|f| f.as_chunks::<CHANNELS>().0.iter().map(|c| (c[0] + c[1]) * 0.5).sum::<f32>() / 3.0);
        self.mono.extend(down);
        let power = |f: &[f32]| f.iter().map(|x| x * x).sum::<f32>() / f.len() as f32;
        let loudest = self.mono.as_chunks::<{ cast_vad::FRAME }>().0.iter().map(|f| power(f)).fold(0.0f32, f32::max);
        if 10.0 * loudest.max(1e-20).log10() < SILENCE_DBFS {
            return Hearing::default();
        }
        self.runs += 1;
        // quiet speech (far from the microphone, a low gain) is brought up for the detector, which hears levels: the
        // loudest 32 ms to -20 dBFS, at most +30 dB, and never so much that the quietest tenth (the room's noise)
        // passes -50 dBFS
        let gain_db = level_gain_db(&self.mono);
        #[cfg(test)]
        {
            self.last_gain_db = gain_db;
        }
        if gain_db > 0.0 {
            let k = 10f32.powf(gain_db / 20.0);
            self.mono.iter_mut().for_each(|x| *x = (*x * k).clamp(-1.0, 1.0));
        }
        if self.vad.probabilities(&self.mono, &mut self.probabilities).is_err() {
            return Hearing::default();
        }
        #[cfg(test)]
        {
            self.last_bands = band_rises(&self.mono, &self.probabilities);
        }
        let (_, high, tilt) = band_rises(&self.mono, &self.probabilities);
        Hearing { boosted: gain_db > BOOSTED_DB, muffled: muffled(high, tilt), ..Hearing::of(&self.probabilities) }
    }
}

/// How far a piece's voice rises above the piece's own floor (dB), in its low band (100 Hz to 1 kHz: the vowels) and in
/// its consonants' band (1.5 to 4 kHz): the medians over the 32 ms steps the detector heard speech in
/// ([`SPEECH_THRESHOLD`]) against those of the steps it heard none in (under 0.2; when there are fewer than three, the
/// quietest tenth). Speech through a wall or a door loses the consonants' band — it barely rises — while a far
/// microphone keeps it under the room's echo. And the speech's tilt: the consonants' band's power against the low
/// band's, summed over every step, each weighed by how sure the detector was that it is speech (none under 0.35, fully
/// from 0.65; an equaliser moves it by at most its own gain, and its way).
fn band_rises(mono: &[f32], probabilities: &[f32]) -> (f32, f32, f32) {
    const N: usize = cast_vad::FRAME;
    let hz = cast_vad::RATE as f32 / N as f32;
    let bins = |lo: f32, hi: f32| (lo / hz).ceil() as usize..=(hi / hz).floor() as usize;
    let (low, high) = (bins(100.0, 1000.0), bins(1500.0, 4000.0));
    let window: Vec<f32> = (0..N).map(|i| 0.5 - 0.5 * (std::f32::consts::TAU * i as f32 / N as f32).cos()).collect();
    let mut steps: Vec<(f32, f32, f32)> = Vec::new();
    for (frame, p) in mono.as_chunks::<N>().0.iter().zip(probabilities) {
        let mut re: Vec<f32> = frame.iter().zip(&window).map(|(x, w)| x * w).collect();
        let mut im = vec![0.0f32; N];
        fft(&mut re, &mut im);
        let power = |r: &std::ops::RangeInclusive<usize>| r.clone().map(|k| re[k] * re[k] + im[k] * im[k]).sum::<f32>();
        let db = |e: f32| 10.0 * e.max(1e-20).log10();
        steps.push((*p, db(power(&low)), db(power(&high))));
    }
    let speech: Vec<&(f32, f32, f32)> = steps.iter().filter(|s| s.0 >= SPEECH_THRESHOLD).collect();
    let mut floor: Vec<&(f32, f32, f32)> = steps.iter().filter(|s| s.0 < 0.2).collect();
    if floor.len() < 3 {
        let mut by_level: Vec<&(f32, f32, f32)> = steps.iter().collect();
        by_level.sort_by(|a, b| a.1.max(a.2).total_cmp(&b.1.max(b.2)));
        floor = by_level.into_iter().take((steps.len() / 10).max(1)).collect();
    }
    if speech.is_empty() || floor.is_empty() {
        return (0.0, 0.0, 0.0);
    }
    // the rise from medians: a few loud steps do not lift it, and an equaliser moves a band's speech and floor alike
    let median = |mut v: Vec<f32>| -> f32 {
        v.sort_by(f32::total_cmp);
        v[v.len() / 2]
    };
    let rise = |band: fn(&(f32, f32, f32)) -> f32| median(speech.iter().map(|s| band(s)).collect()) - median(floor.iter().map(|s| band(s)).collect());
    // the tilt from the bands' powers summed over the steps, each weighed by how sure the detector was that it is
    // speech (not at all under 0.35, fully from 0.65): a step it is unsure of counts a little and never jumps in or
    // out, so an equaliser moves the tilt its way and by no more than its gain (round 23; the median of each speech
    // step's own tilt went 2 dB down for a 1.5 dB high shelf up, round 22, and the plain mean over the speech steps up
    // to 2.6 dB the wrong way)
    let sure = |p: f32| ((p - 0.35) / 0.3).clamp(0.0, 1.0);
    let power = |band: fn(&(f32, f32, f32)) -> f32| steps.iter().map(|s| sure(s.0) * 10f32.powf(band(s) / 10.0)).sum::<f32>();
    let tilt = 10.0 * (power(|s| s.2).max(1e-20) / power(|s| s.1).max(1e-20)).log10();
    (rise(|s| s.1), rise(|s| s.2), tilt)
}

/// Whether a piece whose consonants' band rose `high` dB above its floor, and was `tilt` dB against the low band in its
/// speech, is speech through a wall ([`MUFFLED_RISE_DB`], [`MUFFLED_TILT_DB`]).
fn muffled(high: f32, tilt: f32) -> bool {
    high < MUFFLED_RISE_DB && tilt <= MUFFLED_TILT_DB
}

/// An in-place radix-2 FFT (the length a power of two).
fn fft(re: &mut [f32], im: &mut [f32]) {
    let n = re.len();
    let mut j = 0;
    for i in 1..n {
        let mut bit = n >> 1;
        while j & bit != 0 {
            j ^= bit;
            bit >>= 1;
        }
        j |= bit;
        if i < j {
            re.swap(i, j);
            im.swap(i, j);
        }
    }
    let mut len = 2;
    let mut twiddles: Vec<(f32, f32)> = Vec::with_capacity(n / 2);
    while len <= n {
        let angle = -std::f64::consts::TAU / len as f64;
        twiddles.clear();
        twiddles.extend((0..len / 2).map(|k| ((angle * k as f64).cos() as f32, (angle * k as f64).sin() as f32)));
        for start in (0..n).step_by(len) {
            for (k, &(wr, wi)) in twiddles.iter().enumerate() {
                let (a, b) = (start + k, start + k + len / 2);
                let (xr, xi) = (re[b] * wr - im[b] * wi, re[b] * wi + im[b] * wr);
                re[b] = re[a] - xr;
                im[b] = im[a] - xi;
                re[a] += xr;
                im[a] += xi;
            }
        }
        len <<= 1;
    }
}

/// The gain (dB) that brings a quiet piece (16 kHz mono) up for the detector: its loudest 32 ms to -20 dBFS, at most
/// +30 dB, and never past -50 dBFS for its quietest tenth (the room's noise is not made loud). 0 for loud pieces.
fn level_gain_db(mono: &[f32]) -> f32 {
    let mut db: Vec<f32> = mono
        .as_chunks::<{ cast_vad::FRAME }>()
        .0
        .iter()
        .map(|f| 10.0 * (f.iter().map(|x| x * x).sum::<f32>() / f.len() as f32).max(1e-20).log10())
        .collect();
    if db.is_empty() {
        return 0.0;
    }
    db.sort_by(f32::total_cmp);
    let (floor, loudest) = (db[db.len() / 10], db[db.len() - 1]);
    (-20.0 - loudest).clamp(0.0, 30.0).min((-50.0 - floor).max(0.0))
}

/// Steps from the first at [`VOICE_THRESHOLD`] or over to the last (0: none).
fn voice_span(probabilities: &[f32]) -> u32 {
    let first = probabilities.iter().position(|p| *p >= VOICE_THRESHOLD);
    let last = probabilities.iter().rposition(|p| *p >= VOICE_THRESHOLD);
    first.zip(last).map_or(0, |(a, b)| (b - a + 1) as u32)
}

impl Hearing {
    /// What the detector's probabilities (one per 32 ms) say.
    fn of(probabilities: &[f32]) -> Hearing {
        Hearing {
            speech_ms: cast_vad::speech_ms(probabilities, SPEECH_THRESHOLD, SPEECH_MIN_MS),
            sure_ms: cast_vad::speech_ms(probabilities, SURE_THRESHOLD, SURE_MIN_MS),
            voice_ms: voice_span(probabilities) * cast_vad::FRAME_MS,
            boosted: false,
            muffled: false,
        }
    }
}

/// A code the model writes out of a sound ("RKA4JL"): 4 or more letters and digits, the letters capitals.
fn code_like(w: &str) -> bool {
    w.chars().count() >= 4
        && w.chars().any(|c| c.is_ascii_digit())
        && w.chars().filter(|c| c.is_uppercase()).count() >= 2
        && !w.chars().any(char::is_lowercase)
}

/// Whether `words` say a phrase over and over ("It is the truth. It is the truth. It is the truth."): two or more words
/// that come three times, or the same phrase of three or more words twice and making most of the answer.
fn repeats_a_phrase(words: &[String]) -> bool {
    let times = |n: usize, at: usize| (0..=words.len() - n).filter(|&i| words[i..i + n] == words[at..at + n]).count();
    for n in 2..=words.len() / 2 {
        for at in 0..=words.len() - n {
            let k = times(n, at);
            if k >= 3 || (n >= 3 && k >= 2 && n * k * 10 >= words.len() * 6) {
                return true;
            }
        }
    }
    false
}

/// Whether the voice model's text cannot be what was said in a piece the detector `heard`: judged on its form and on
/// how sure the detector was. Made up: nothing but codes and symbols ("RKA4JL –"); a short answer (one or two words)
/// where the detector was not sure anyone spoke; one word over and over ("O, o, o, o.", "Uh, uh, uh, uh, ah"); a
/// description in brackets ("[Música]"); hesitations alone ("So uhm, uh,"); what the model writes out of sounds
/// ([`OUT_OF_SOUNDS`], in any form) unless said clearly ([`Hearing::says_clearly`]); more words than the
/// voice it heard could hold ([`WORDS_PER_S`]). "Obrigado.", "Thank you." or "python3" said clearly are captions.
pub fn looks_made_up(text: &str, heard: Hearing) -> bool {
    let words: Vec<String> = text.split(|c: char| !c.is_alphanumeric()).filter(|w| !w.is_empty() && !code_like(w)).map(str::to_lowercase).collect();
    if words.is_empty() || (words.len() <= 2 && !heard.is_sure()) {
        return true;
    }
    // a description in brackets ("[Música]", "(aplausos)"), never words said
    let t = text.trim().trim_end_matches(|c: char| c.is_ascii_punctuation() && c != ']' && c != ')');
    if (t.starts_with('[') && t.ends_with(']')) || (t.starts_with('(') && t.ends_with(')')) {
        return true;
    }
    // a stock phrase (said once or over and over) is judged by how clearly it was said, never by its repetitions
    if stock_phrase(text) {
        return !heard.says_clearly(text);
    }
    // one with one more word, a sound or a real word ("Ah, obrigado, obrigado.", "Gracias a todos.", "Thank you,
    // sir."), said any number of times: through a wall (the consonants gone) it is judged as the phrase is, over the
    // speech the detector found (music around it stretches the voice's span, never the speech); anywhere else — a room,
    // a far microphone, music, noise, quiet — it is a sentence, never dropped for its repetitions: their echo and pauses
    // make the detector unsure of real speech ("Bye, Mom." in a room was 37.5% unsure, as the muffled "Thank you, sir."
    // the model made up; "Obrigado a todos." from a far microphone, 62%)
    let with_a_word = stock_with_a_word(text);
    if with_a_word && heard.muffled {
        return !Hearing { voice_ms: heard.speech_ms, ..heard }.says_clearly(text);
    }
    // a word that cannot fill the speech heard ("Okay." out of 3 s of a muffled sentence in another language): the
    // speech the detector heard, not the voice's span (a word said between other sounds is still that word)
    let speech = Hearing { voice_ms: heard.speech_ms, ..heard };
    if words.len() <= FEW_WORDS && speech.outlasts(text) {
        return true;
    }
    // a phrase over and over, one word, or one word making up most of four or more
    let most = |w: &String| words.iter().filter(|o| *o == w).count();
    if !with_a_word && repeats_a_phrase(&words)
        || (words.len() >= 3 && most(&words[0]) == words.len())
        || (!with_a_word && words.len() >= 4 && words.iter().any(|w| most(w) * 10 >= words.len() * 6))
    {
        return true;
    }
    let is = |list: &[&str], w: &String| list.contains(&w.as_str());
    if words.iter().all(|w| is(&HESITATIONS, w) || is(&WITH_HESITATIONS, w)) && words.iter().any(|w| is(&HESITATIONS, w)) {
        return true;
    }
    words.len() as u64 * 1000 > 1000 + u64::from(heard.voice_ms) * u64::from(WORDS_PER_S)
}

/// The text of the transcriber's `--json` answer, cleaned for showing (None when there is no speech). Whether it is a
/// caption is [`looks_made_up`]'s to say.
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

/// The WebVTT file of the cues (no owner).
#[cfg(test)]
pub fn vtt(cues: &[Cue]) -> String {
    vtt_of(cues, None, &[])
}

/// Where each spoken language starts in a track: the place of its first cue, and the language.
type LanguageStarts = Vec<(usize, String)>;

/// The note that marks where a spoken language starts in a `.vtt` (a WebVTT comment: players show nothing of it, an
/// editor and a person reading the file do): its code first, to read it back.
fn language_note(code: &str) -> String {
    let said = trf("Spoken language from here: {language}", &[("language", language_name(code).to_string())]);
    format!("NOTE kalango-idioma {code} · {}\n\n", said.replace("-->", "→").replace('\n', " "))
}

/// The language starts marked in a `.vtt` of ours ([`language_note`]), each at the cue it comes before.
fn language_starts(text: &str) -> LanguageStarts {
    let mut cues = 0;
    let mut out = Vec::new();
    for block in text.split("\n\n") {
        if let Some(code) = block.trim_start().strip_prefix("NOTE kalango-idioma ").and_then(|r| r.split_whitespace().next()) {
            out.push((cues, code.to_string()));
        } else if block.lines().any(|l| l.contains(" --> ")) {
            cues += 1;
        }
    }
    out
}

/// Who a recording is, for its captions: its file's inode and the engine's start of it (`origin_ns`, one per
/// recording). A new recording at the same name is another one, even when the file system gives its file the inode the
/// old one had (ext4 does); the app restarting is not a new one.
fn identity(recording: &Path, origin_ns: u64) -> String {
    use std::os::unix::fs::MetadataExt;
    format!("{}-{origin_ns}", std::fs::metadata(recording).map(|m| m.ino()).unwrap_or(0))
}

/// The WebVTT file of the cues, with the recording's identity in a NOTE (who it belongs to, after the app restarts), and,
/// once the spoken language changed in it (`starts`: more than one), a NOTE where each one starts (L08: Portuguese and
/// English mixed with no mark).
fn vtt_of(cues: &[Cue], id: Option<&str>, starts: &[(usize, String)]) -> String {
    let mut out = String::from("WEBVTT\n\n");
    if let Some(i) = id {
        out.push_str(&format!("NOTE kalango-id {i}\n\n"));
    }
    let marked = if starts.len() > 1 { starts } else { &[] };
    for (i, c) in cues.iter().enumerate() {
        for (_, code) in marked.iter().filter(|(at, _)| *at == i) {
            out.push_str(&language_note(code));
        }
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

/// What was said in a recording, from the captions kept next to it (a `.vtt` of ours), in order; None when there are none.
pub fn cues_of(recording: &Path) -> Option<Vec<Cue>> {
    let (_, mut cues) = read_vtt(&read_vtt_file(&vtt_path(recording))?)?;
    cues.retain(|c| c.start.is_finite() && c.end.is_finite() && c.start >= 0.0 && c.end > c.start);
    cues.sort_by(|a, b| a.start.total_cmp(&b.start));
    (!cues.is_empty()).then_some(cues)
}

/// `<file>.vtt` next to a recording (`a.mp4` → `a.vtt`).
pub fn vtt_path(recording: &Path) -> PathBuf {
    recording.with_extension("vtt")
}

/// The track of a recording's captions in `language` (None: the language spoken): `a.vtt`, or `a.en.vtt` for a
/// translation into English.
pub fn vtt_path_for(recording: &Path, language: Option<&str>) -> PathBuf {
    match language {
        Some(l) => recording.with_extension(format!("{l}.vtt")),
        None => vtt_path(recording),
    }
}

/// Writes the cues next to the recording: a new private file, then renamed over (never half-written, never by link).
#[cfg(test)]
pub fn write_vtt(recording: &Path, id: &str, cues: &[Cue]) -> std::io::Result<()> {
    write_vtt_at(&vtt_path(recording), id, cues, &[])
}

/// [`write_vtt`] to the track at `target` ([`vtt_path_for`]), with where each spoken language starts in it.
fn write_vtt_at(target: &Path, id: &str, cues: &[Cue], starts: &[(usize, String)]) -> std::io::Result<()> {
    let target = target.to_path_buf();
    // a .vtt already there that Kalango Cast did not write (the person's, or another program's) is never replaced; one of
    // ours (an earlier recording at this name) is, and a link there is replaced itself, never followed
    if std::fs::symlink_metadata(&target).is_ok_and(|m| m.is_file()) && read_vtt_file(&target).and_then(|t| read_vtt(&t)).is_none() {
        return Err(std::io::Error::new(std::io::ErrorKind::AlreadyExists, tr("A .vtt that is not this recording's is already there")));
    }
    let tmp = target.with_extension(format!("vtt.{}.tmp", std::process::id()));
    let _ = std::fs::remove_file(&tmp);
    let mut f = std::fs::OpenOptions::new().write(true).create_new(true).mode(0o600).custom_flags(libc::O_NOFOLLOW).open(&tmp)?;
    f.write_all(vtt_of(cues, Some(id), starts).as_bytes())?;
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
pub fn transcribe(bin: &Path, pcm: &[f32], language: &str) -> Result<Answer, String> {
    let dir =
        crate::client::runtime_dir().ok_or_else(|| tr("The session's runtime folder (XDG_RUNTIME_DIR) is not set").to_string())?.join("kalango-cast");
    transcribe_declared(&dir, bin, pcm, language)
}

/// [`transcribe_in`], with how sure the model was taken only from a kalango-agente that says it has those fields
/// ([`says_how_sure`]).
fn transcribe_declared(dir: &Path, bin: &Path, pcm: &[f32], language: &str) -> Result<Answer, String> {
    let (text, took, sure) = transcribe_in(dir, bin, pcm, language)?;
    // (never waiting for `capacidades`: it is asked on a thread of its own when it must be)
    Ok((text, took, sure.filter(|_| agent_captions_now(bin).says_how_sure)))
}

/// [`transcribe`] with the piece's private file in `dir`.
fn transcribe_in(dir: &Path, bin: &Path, pcm: &[f32], language: &str) -> Result<Answer, String> {
    // one pace for the app: there is one model, whoever asks it
    static PACE: std::sync::Mutex<Pace> = std::sync::Mutex::new(Pace::new());
    transcribe_with(dir, bin, pcm, language, &PACE)
}

/// [`transcribe_in`] with the model's pace in `pace`.
fn transcribe_with(dir: &Path, bin: &Path, pcm: &[f32], language: &str, pace: &std::sync::Mutex<Pace>) -> Result<Answer, String> {
    use std::os::unix::fs::DirBuilderExt;
    if pace.lock().unwrap_or_else(std::sync::PoisonError::into_inner).holding() {
        return Err(tr("The voice model is still starting: the next pieces wait for it").to_string());
    }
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
    // (its own start, not the file's: a model that could not even start is not slow)
    let out = run_within(
        crate::model_servers::for_agent(closing_inherited(&mut std::process::Command::new(bin)))
            .args(["--json", "transcrever"])
            .arg(&file)
            .env("LANGUAGE", locale_for(language))
            .env("LC_ALL", locale_for(language))
            .env("LC_MESSAGES", locale_for(language))
            .env("LANG", locale_for(language))
            .stdin(std::process::Stdio::null()),
        within,
    );
    match &out {
        Ok((true, _, _)) => pace.lock().unwrap_or_else(std::sync::PoisonError::into_inner).answered(t0.elapsed()),
        // it failed (its server crashed, or could not start): it may be starting again, so the next piece waits as a
        // cold one does (a model cut for running on is still loaded: that stays warm)
        Ok((false, _, err)) => {
            let mut pace = pace.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
            pace.failed();
            // it gave up while starting the model: that server may still be loading; starting another now would load a
            // second one (and leave the first behind, unreaped), so the next pieces wait
            if says_starting(err) {
                pace.hold(COLD_HOLD);
            }
        }
        // cut at its deadline: the computer may have got busy (a game started), so the next piece may take longer
        Err(_) if t0.elapsed() >= within => pace.lock().unwrap_or_else(std::sync::PoisonError::into_inner).cut(),
        Err(_) => {}
    }
    let _ = std::fs::remove_file(&file);
    let (ok, stdout, stderr) = out?;
    if !ok {
        return Err(failure_of(&stderr));
    }
    let answer = String::from_utf8_lossy(&stdout);
    Ok((text_of(&answer), t0.elapsed(), confidence_of(&answer)))
}

/// How long the text model may take for one caption's translations, once running (warm, a few hundred milliseconds:
/// docs/MODELO-VAD.md, "Tradução"); starting it may take up to [`COLD_WITHIN`].
const TRANSLATE_WITHIN: Duration = Duration::from_secs(15);

/// The translations of one caption: (language, text) for each language that came back, and the time taken.
pub type Translated = (Vec<(String, String)>, Duration);

/// Translates `text`, spoken in `from`, into `to` with the local text model (`kalango-agente traduzir`; blocking: the
/// translator's thread). What was said goes to it in a private file of the runtime folder, deleted at once; the
/// translations are the model's, never censored.
pub fn translate(bin: &Path, text: &str, from: &str, to: &[String]) -> Result<Translated, String> {
    let dir =
        crate::client::runtime_dir().ok_or_else(|| tr("The session's runtime folder (XDG_RUNTIME_DIR) is not set").to_string())?.join("kalango-cast");
    translate_in(&dir, bin, text, from, to)
}

/// [`translate`] with the input's private file in `dir`.
fn translate_in(dir: &Path, bin: &Path, text: &str, from: &str, to: &[String]) -> Result<Translated, String> {
    use std::os::unix::fs::DirBuilderExt;
    std::fs::DirBuilder::new().recursive(true).mode(0o700).create(dir).map_err(|e| e.to_string())?;
    static ASKED: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let file = dir.join(format!("traduzir-{}-{}.json", std::process::id(), ASKED.fetch_add(1, std::sync::atomic::Ordering::Relaxed)));
    {
        let mut f = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW)
            .open(&file)
            .map_err(|e| e.to_string())?;
        f.write_all(json!({"texto": text, "de": from, "para": to}).to_string().as_bytes()).map_err(|e| e.to_string())?;
    }
    let input = std::fs::File::open(&file).map_err(|e| e.to_string());
    let _ = std::fs::remove_file(&file);
    let t0 = Instant::now();
    let (ok, out, err) = run_watched(
        crate::model_servers::for_agent(closing_inherited(
            std::process::Command::new(bin).args(["--json", "traduzir"]).stdin(std::process::Stdio::from(input?)),
        )),
        TRANSLATE_WITHIN,
        COLD_WITHIN,
    )
    .map_err(|e| if t0.elapsed() >= TRANSLATE_WITHIN { tr("The translation took too long: this caption has none").to_string() } else { e })?;
    if !ok {
        return Err(failure_of(&err));
    }
    let answer = String::from_utf8_lossy(&out);
    Ok((translations_of(&answer, to), t0.elapsed()))
}

/// Captions waiting for the translator, at most: one behind the one being translated (a warm text model takes a few
/// hundred milliseconds a caption, a piece comes every 4 s); a caption that finds them full gets no translation.
const TRANSLATIONS_WAITING: usize = 2;

/// A piece's caption to translate: its text, the language it was said in, the languages, and where it is kept in a
/// recording.
struct TranslateJob {
    text: String,
    from: String,
    to: Vec<String>,
    kept: Option<Kept>,
    /// The language of the recording's main track (`a.vtt`): its translation goes there, not to a track of its own.
    main: Option<String>,
}

/// The caption `h`, said in `from`, to be translated into `to` (None: no caption, or no language): kept where it is. The
/// recording's main track keeps the language it began in, so a caption said in another is translated into it too (F18);
/// the track of the language it was said in has it as said ([`process_piece`]), never a translation of it (L08: the
/// first caption after a change to English went, in Portuguese, to the English track).
fn to_translate(h: &Heard, mut to: Vec<String>, from: &str) -> Option<TranslateJob> {
    if let Some(main) = h.main_language.as_ref().filter(|m| m.as_str() != from && !to.contains(m)) {
        to.insert(0, main.clone());
    }
    to.retain(|l| l != from);
    let text = h.text.clone().filter(|_| !h.early && !to.is_empty())?;
    Some(TranslateJob { text, from: from.to_string(), to, kept: h.kept.clone(), main: h.main_language.clone() })
}

/// What the translator tells the page about a caption.
#[derive(Debug, Default)]
struct TranslationDone {
    texts: Vec<(String, String)>,
    took: Duration,
    error: Option<String>,
    /// Why a translation could not be written to its track.
    unsaved: Option<String>,
}

/// Translates a caption from the language it was said in and, when it is kept in a recording and the tracks are
/// written (`write_vtt_on`), adds each translation to its language's track at the caption's moment ([`vtt_path_for`]).
fn translate_job(bin: &Path, job: TranslateJob, write_vtt_on: bool) -> TranslationDone {
    let from = job.from.clone();
    translate_job_with(job, write_vtt_on, |text, to| translate(bin, text, &from, to))
}

/// [`translate_job`] with the translation in `translate`.
fn translate_job_with(
    job: TranslateJob,
    write_vtt_on: bool,
    translate: impl FnOnce(&str, &[String]) -> Result<Translated, String>,
) -> TranslationDone {
    // the language spoken has its track as said (the caption itself, never a translation of it): only the others go to
    // the model
    let others: Vec<String> = job.to.iter().filter(|l| **l != job.from).cloned().collect();
    let (texts, took) = if others.is_empty() {
        (Vec::new(), Duration::ZERO)
    } else {
        match translate(&job.text, &others) {
            Ok(t) => t,
            Err(e) => return TranslationDone { error: Some(trf("The translation failed: {why}", &[("why", e)])), ..TranslationDone::default() },
        }
    };
    let mut unsaved = None;
    if let (Some(k), true) = (&job.kept, write_vtt_on) {
        for (l, t) in &texts {
            // (the main track's language goes to the main track)
            let track = (job.main.as_deref() != Some(l.as_str())).then_some(l.as_str());
            if let Err(e) = add_cue_to(&k.path, track, &k.id, Cue { start: k.at_s, end: k.at_s + k.len_s, text: t.clone() }) {
                unsaved = Some(trf(
                    "The captions are not being saved in {file}: {why}",
                    &[("file", vtt_path_for(&k.path, track).display().to_string()), ("why", e.to_string())],
                ));
            }
        }
    }
    TranslationDone { texts, took, error: None, unsaved }
}

/// The delay panel's note: the voice model's time and, with translations, the text model's on top of it.
fn delay_note() -> String {
    let st = status();
    match (st.took_ms, st.translate_ms.filter(|_| !st.translations.is_empty())) {
        (Some(a), Some(b)) => trf(
            "Speech to text {a} ms · translation +{b} ms, both on this computer. Each caption also waits for its piece of speech (4 s).",
            &[("a", a.to_string()), ("b", b.to_string())],
        ),
        _ => tr("Speech to text, by the local voice model. Each caption also waits for its piece of speech (4 s).").to_string(),
    }
}

/// Who sends a caption to the live's captions track (the app: `live.caption` with its secret).
type LiveSender = std::rc::Rc<dyn Fn(String, bool, Spoken)>;

thread_local! {
    static LIVE_SENDER: std::cell::RefCell<Option<LiveSender>> = const { std::cell::RefCell::new(None) };
}

/// Each piece's caption goes to `f` too while "Separate track on the live" is on (it sends it to the live, when one is
/// on), with whether it goes at the top and when it was said.
pub fn set_live_sender(f: impl Fn(String, bool, Spoken) + 'static) {
    LIVE_SENDER.with(|s| *s.borrow_mut() = Some(std::rc::Rc::new(f)));
}

fn to_live(text: &str, top: bool, spoken: Spoken) {
    if let Some(f) = LIVE_SENDER.with(|s| s.borrow().clone()) {
        f(text.to_string(), top, spoken);
    }
}

/// The translations in `traduzir`'s answer, for the languages asked for (`to`), as text for showing.
fn translations_of(answer: &str, to: &[String]) -> Vec<(String, String)> {
    let Some(v) = answer.lines().rev().find_map(|l| serde_json::from_str::<Value>(l).ok().filter(|v| v["tipo"] == "traducao")) else {
        return Vec::new();
    };
    to.iter()
        .filter_map(|l| {
            let t = v["traducoes"][l.as_str()].as_str()?.trim();
            (t.chars().filter(|c| c.is_alphanumeric()).count() >= 1)
                .then(|| (l.clone(), cast_core::text::escape_unsafe(&t.chars().take(600).collect::<String>())))
        })
        .collect()
}

/// What a failed kalango-agente said: its last line on the error output that says something (at most 200 characters);
/// when it said nothing (a voice server that was still cold and gave up), that it failed without a word.
fn failure_of(stderr: &[u8]) -> String {
    let err = String::from_utf8_lossy(stderr);
    match err.lines().map(str::trim).rfind(|l| !l.is_empty()) {
        Some(l) => l.chars().take(200).collect(),
        None => tr("The voice model (kalango-agente) failed without saying why: the next pieces try again").to_string(),
    }
}

/// Makes `cmd`'s program start with only its standard input, output and error: every other descriptor this process
/// holds without close-on-exec (the GTK renderer's `/dev/udmabuf`, a `memfd:lp_dma_buf`) is closed at its exec. The
/// kalango-agente starts the model's server, which runs on and would keep them all. Steps added after this one (a
/// script's descriptor kept open) still run after it.
pub(crate) fn closing_inherited(cmd: &mut std::process::Command) -> &mut std::process::Command {
    use std::os::unix::process::CommandExt as _;
    // SAFETY: between fork and exec only close_range, getrlimit and fcntl run (async-signal-safe, no allocation)
    unsafe {
        cmd.pre_exec(|| {
            if libc::syscall(libc::SYS_close_range, 3u32, u32::MAX, libc::CLOSE_RANGE_CLOEXEC) == 0 {
                return Ok(());
            }
            // (a kernel before 5.11): each descriptor up to the limit
            let mut lim = libc::rlimit { rlim_cur: 0, rlim_max: 0 };
            let top = if libc::getrlimit(libc::RLIMIT_NOFILE, &mut lim) == 0 { lim.rlim_cur.min(65_536) as i32 } else { 1024 };
            for fd in 3..top {
                libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC);
            }
            Ok(())
        });
    }
    cmd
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
/// [`PACE_WINDOW`] answers, at least [`RUNAWAY_WITHIN`]: on a GPU (answers under 2 s) that is 6 s, and no piece after it
/// is dropped; a slower computer gets the room its answers need. A computer that gets slower (a game starts, and every
/// answer now takes 7 s) has its answers cut at first: each cut in a row doubles the next deadline, up to
/// [`TRANSCRIBE_WITHIN`], and the first answer that comes sets the pace again (its time counts from then on, until
/// [`PACE_WINDOW`] faster ones follow it).
#[derive(Debug)]
struct Pace {
    /// It answered once: it is loaded.
    warm: bool,
    /// The last answers' times (not the first one's, which may include loading the model).
    recent: std::collections::VecDeque<Duration>,
    /// Answers cut at their deadline since the last answer.
    cuts: u32,
    /// No piece goes to the model before this (a start that failed may still be loading).
    hold_until: Option<Instant>,
}

/// How long after a start of the model that failed no other is tried (kalango-agente gives up on a start after about
/// 2 minutes; a slow disk or GPU can take longer, and its server goes on loading).
const COLD_HOLD: Duration = Duration::from_secs(180);

/// How many of the last answers set the pace.
const PACE_WINDOW: usize = 8;

impl Pace {
    const fn new() -> Self {
        Pace { warm: false, recent: std::collections::VecDeque::new(), cuts: 0, hold_until: None }
    }

    /// How long the next piece may take.
    fn within(&self) -> Duration {
        if !self.warm {
            return COLD_WITHIN;
        }
        let slowest = self.recent.iter().max().copied().unwrap_or_default();
        ((slowest * 3).max(RUNAWAY_WITHIN) * (1u32 << self.cuts.min(3))).min(TRANSCRIBE_WITHIN)
    }

    /// The model failed: back to cold (it may be loading again).
    fn failed(&mut self) {
        self.warm = false;
        self.recent.clear();
        EARLY_EVERY.store(0, std::sync::atomic::Ordering::Relaxed);
        self.cuts = 0;
    }

    /// No piece goes to the model for `d`.
    fn hold(&mut self, d: Duration) {
        self.hold_until = Some(Instant::now() + d);
    }

    /// Whether pieces wait now.
    fn holding(&self) -> bool {
        self.hold_until.is_some_and(|t| Instant::now() < t)
    }

    /// An answer was cut at its deadline.
    fn cut(&mut self) {
        self.cuts = self.cuts.saturating_add(1);
    }

    /// The model answered a piece in `took`.
    fn answered(&mut self, took: Duration) {
        if self.warm {
            self.recent.push_back(took);
            if self.recent.len() > PACE_WINDOW {
                self.recent.pop_front();
            }
        }
        self.warm = true;
        self.cuts = 0;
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
    use std::os::fd::AsRawFd as _;
    use std::process::Stdio;
    // (the input is the caller's to set: none for the voice model, the question for the Director)
    let mut child = cast_core::fork::spawn(cmd.stdout(Stdio::piped()).stderr(Stdio::piped())).map_err(|e| e.to_string())?;
    // the pipes are read without blocking, here: a program that ends leaving a child that holds them open (a model it
    // started, a `sleep` under a shell) never keeps this waiting
    let mut pipes: Vec<Box<dyn std::io::Read>> = Vec::new();
    for fd in [child.stdout.as_ref().map(|o| o.as_raw_fd()), child.stderr.as_ref().map(|e| e.as_raw_fd())].into_iter().flatten() {
        // SAFETY: `fd` is a pipe this process opened for the child and still owns (closed only when the pipe is
        // dropped, below); F_GETFL/F_SETFL only change how reading it waits
        unsafe { libc::fcntl(fd, libc::F_SETFL, libc::fcntl(fd, libc::F_GETFL) | libc::O_NONBLOCK) };
    }
    pipes.extend(child.stdout.take().map(|o| Box::new(o) as Box<dyn std::io::Read>));
    let has_err = child.stderr.is_some();
    pipes.extend(child.stderr.take().map(|e| Box::new(e) as Box<dyn std::io::Read>));
    let mut bufs = vec![Vec::new(); pipes.len()];
    let mut open = vec![true; pipes.len()];
    // what is there to read now, at most 64 KiB of each (the rest is read and dropped: a full pipe never blocks it)
    let pump = |pipes: &mut [Box<dyn std::io::Read>], bufs: &mut [Vec<u8>], open: &mut [bool]| {
        let mut chunk = [0u8; 4096];
        for ((p, buf), open) in pipes.iter_mut().zip(bufs.iter_mut()).zip(open.iter_mut()).filter(|(_, o)| **o) {
            loop {
                match p.read(&mut chunk) {
                    Ok(0) => {
                        *open = false;
                        break;
                    }
                    Ok(n) => buf.extend_from_slice(&chunk[..n.min((64 << 10) - buf.len().min(64 << 10))]),
                    Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => break,
                    Err(_) => {
                        *open = false;
                        break;
                    }
                }
            }
        }
    };
    let t0 = Instant::now();
    let mut loading = false;
    let status = loop {
        pump(&mut pipes, &mut bufs, &mut open);
        loading = loading || (has_err && says_starting(bufs.last().map_or(&[][..], Vec::as_slice)));
        let limit = if loading { within.max(starting) } else { within };
        match child.try_wait() {
            Ok(Some(s)) => break Some(s),
            Ok(None) if t0.elapsed() < limit => std::thread::sleep(Duration::from_millis(20)),
            _ => {
                let _ = child.kill();
                let _ = child.wait();
                break None;
            }
        }
    };
    // ended: what is left in the pipes, until they close or PIPES_GRACE has passed; then they are closed
    let end = Instant::now() + PIPES_GRACE;
    while open.iter().any(|o| *o) && Instant::now() < end {
        pump(&mut pipes, &mut bufs, &mut open);
        std::thread::sleep(Duration::from_millis(5));
    }
    drop(pipes);
    let err = if has_err { bufs.pop().unwrap_or_default() } else { Vec::new() };
    let out = bufs.pop().unwrap_or_default();
    match status {
        Some(s) => Ok((s.success(), out, err)),
        None => {
            let limit = if loading { within.max(starting) } else { within };
            Err(trf("The voice model took longer than {s} s for one piece", &[("s", limit.as_secs().to_string())]))
        }
    }
}

/// After a program ends, how long what is still in its pipes is read: a child it left holding them open is not waited
/// for.
const PIPES_GRACE: Duration = Duration::from_millis(250);

/// The worker's rest: pieces the model wasted one after another (an answer cut for running on, nothing usable, a
/// failure) mean a sound the gate let through that may not be speech (a game's engine, a siren): the GPU is not kept
/// busy on it. After two in a row the next piece the detector is not sure of is skipped, after three the next two,
/// then four (16 s) at most; a caption ends the rest. A piece the detector is sure is speech is never skipped.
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

    /// Whether this piece (in which the gate heard `heard`) is skipped.
    fn skips(&mut self, heard: Hearing) -> bool {
        if heard.is_sure() {
            return false;
        }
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
            // 1, 2, then 4 pieces
            self.skip = 1 << (self.wasted - 2).min(2);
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
    Early(Vec<f32>, Option<u64>),
}

/// Two pieces further apart than this have a hole between them.
const HOLE_NS: u64 = 50_000_000;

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
    /// Whether the microphone is muted ([`set_muted`]; a test's own): what comes meanwhile is silence here, the one place
    /// every caption, `.vtt`, translation and speaker turn comes from.
    pub ear: &'static Ear,
}

/// Why the captions do not hear the microphone.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Mute {
    /// The Studio's switch has it off.
    Studio = 1,
    /// The recording's is muted, or its mute was asked for (the panic key, the Mixer's Mute).
    Recording = 2,
}

/// The captions' ear: closed while anyone has the microphone muted ([`Mute`]), and to what was captured meanwhile and comes
/// after.
pub struct Ear {
    muted: std::sync::atomic::AtomicU8,
    /// When it opened last (CLOCK_MONOTONIC ns).
    open_ns: std::sync::atomic::AtomicU64,
}

impl Ear {
    const fn new() -> Ear {
        Ear { muted: std::sync::atomic::AtomicU8::new(0), open_ns: std::sync::atomic::AtomicU64::new(0) }
    }

    fn closed(&self) -> bool {
        self.muted.load(std::sync::atomic::Ordering::Acquire) != 0
    }

    fn closed_by(&self, why: Mute) -> bool {
        self.muted.load(std::sync::atomic::Ordering::Acquire) & why as u8 != 0
    }

    /// Mutes or unmutes it for `why`, at `now` (on one thread: the GTK one); whether that changed it.
    fn set_at(&self, why: Mute, muted: bool, now: u64) -> bool {
        use std::sync::atomic::Ordering;
        if self.closed_by(why) == muted {
            return false;
        }
        if muted {
            self.muted.fetch_or(why as u8, Ordering::AcqRel);
        } else {
            self.open_ns.store(now, Ordering::Release);
            self.muted.fetch_and(!(why as u8), Ordering::AcqRel);
        }
        true
    }

    /// Whether it hears sound captured at `at` (None: not known).
    fn hears(&self, at: Option<u64>) -> bool {
        !self.closed() && at.is_none_or(|t| t >= self.open_ns.load(std::sync::atomic::Ordering::Acquire))
    }
}

static EAR: Ear = Ear::new();

thread_local! {
    /// Who shows that the ear closed or opened (the page).
    static MUTE_WATCHERS: std::cell::RefCell<Vec<MuteWatcher>> = const { std::cell::RefCell::new(Vec::new()) };
}

type MuteWatcher = std::rc::Rc<dyn Fn()>;

/// Mutes (or unmutes) the microphone for the captions, for `why` (heard again once nobody mutes it): nothing said while
/// muted reaches a caption, the `.vtt`, a translation, the speaker turns or the Director, and what is on screen and in the
/// video goes at once. The one gate of the app's pipeline ([`PieceSink`]): the samples that come while muted are silence
/// to it, from the very next buffer; what was said before stays in its piece. Whoever mutes the recording's microphone
/// calls this too (on the GTK thread); the engine has its own (`cast_engine::speech`), closed by the same `audio.mute`.
pub fn set_muted(why: Mute, muted: bool) {
    if !EAR.set_at(why, muted, cast_core::clock::monotonic_ns()) {
        return;
    }
    if EAR.closed() {
        crate::caption_layer::clear();
    }
    let watchers = MUTE_WATCHERS.with(|w| w.borrow().clone());
    for w in watchers {
        w();
    }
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
            ear: &EAR,
        }
    }

    /// An early look at the last [`PIECE_S`] seconds, `n` samples into this piece: the end of the piece before and the
    /// start of this one, in a buffer the worker gave back (none back yet: no look, nothing allocated).
    fn look(&mut self, n: usize) {
        let want = RATE * CHANNELS * PIECE_S;
        let Ok(mut w) = self.back.try_recv() else { return };
        w.clear();
        // the end of the piece before only when this one goes on from it (a hole in the sound would date it wrong, and
        // what may go out is told by when it was said)
        let follows = matches!((self.prev_start_ns, self.start_ns), (Some(p), Some(s)) if s.abs_diff(p + length_ns(self.prev.len())) < HOLE_NS);
        let from_prev = if follows { self.prev.len().saturating_sub(want - n.min(want)) } else { self.prev.len() };
        w.extend_from_slice(&self.prev[from_prev..]);
        w.extend_from_slice(&self.buf[..n]);
        let start_ns = self.start_ns.map(|s| s.saturating_sub(length_ns(self.prev.len() - from_prev)));
        let _ = self.tx.try_send(Window::Early(w, start_ns));
    }
}

/// The captions going off (the capture ends): the piece being filled is handed over too, so what was said up to then
/// (the end of a recording) is not lost; less than half a second is not worth it.
impl Drop for PieceSink {
    fn drop(&mut self) {
        if self.buf.len() >= RATE * CHANNELS / 2 {
            let _ = self.tx.try_send(Window::Piece(std::mem::take(&mut self.buf), self.start_ns));
        }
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
        // muted: silence, sample for sample (the pieces' times stay right)
        let muted = !self.ear.hears(known);
        let put = |buf: &mut Vec<f32>, part: &[f32]| if muted { buf.resize(buf.len() + part.len(), 0.0) } else { buf.extend_from_slice(part) };
        put(&mut self.buf, &pcm[..take]);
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
                    Window::Piece(b, _) | Window::Early(b, _) => b,
                },
            };
            self.buf.clear();
            put(&mut self.buf, &pcm[take..]);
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

/// The engine's recording now (or the last one, stopped): what it is recording or recorded last, without a pause.
pub fn recording_now() -> Option<Look> {
    let socket = crate::client::default_socket()?;
    let v = crate::client::call(&socket, "record.status", json!({}), Duration::from_secs(2)).ok()?;
    recording_of(&v, cast_core::clock::monotonic_ns())
}

/// A look at the engine's recording, taken at `at_ns` (CLOCK_MONOTONIC): a stretch of it without a pause.
#[derive(Clone, Debug, PartialEq)]
pub struct Look {
    pub path: PathBuf,
    /// The engine's start of this recording (one per recording: who its captions belong to).
    pub origin_ns: u64,
    /// The stretch: since (its start or a resume) …
    pub since_ns: u64,
    /// … until (a pause or the stop; None: it goes on, the look is at `at_ns`) …
    pub until_ns: Option<u64>,
    /// … and its media seconds at `until_ns` (or at `at_ns`).
    pub media_s: f64,
    pub at_ns: u64,
    /// Since when what is said may go out in captions on the picture and on the live (the engine's word: in this
    /// stretch, and since the live began); None: nothing may now.
    pub air_since_ns: Option<u64>,
    /// It is the recording running now (paused or not), not the last one.
    pub running: bool,
}

/// [`recording_now`] from a `record.status` answer: the stretch it records (or, paused, the one before the pause),
/// or the last recording's last stretch after a stop. None when the answer does not say (then nothing heard can be
/// placed in it).
pub fn recording_of(v: &Value, at_ns: u64) -> Option<Look> {
    let num = |v: &Value| v.as_u64().filter(|n| *n > 0);
    let media = |v: &Value| v.as_f64().filter(|d| d.is_finite() && *d >= 0.0);
    let path = |v: &Value| v.as_str().filter(|p| !p.is_empty()).map(PathBuf::from);
    if v["recording"] == json!(true) {
        // a recording that does not capture the microphone has nothing of what is said in it
        if v["captures_mic"] == json!(false) {
            return None;
        }
        let paused = v["paused"] == json!(true);
        let look = Look {
            path: path(&v["path"])?,
            origin_ns: num(&v["origin_ns"])?,
            since_ns: if paused { num(&v["stretch_since_ns"])? } else { num(&v["running_since_ns"])? },
            until_ns: if paused { Some(num(&v["paused_since_ns"])?) } else { None },
            media_s: media(&v["duration_s"])?,
            at_ns,
            air_since_ns: if paused { None } else { num(&v["speech_since_ns"]) },
            running: true,
        };
        return Some(look.unmuted(v));
    }
    let last = &v["last"];
    let until = num(&last["until_ns"])?;
    let look = Look {
        path: path(&last["path"])?,
        origin_ns: num(&last["origin_ns"])?,
        since_ns: num(&last["since_ns"])?,
        until_ns: Some(until),
        media_s: media(&last["media_s"])?,
        at_ns,
        air_since_ns: None,
        running: false,
    };
    Some(look.unmuted(last))
}

impl Look {
    /// Only what its microphone heard of it: since its last mute ended, until the mute it is in (the engine's word, whoever
    /// muted it: the panic key, the Mixer, another program), as a pause cuts it.
    fn unmuted(mut self, v: &Value) -> Look {
        let ns = |key: &str| v[key].as_u64().unwrap_or(0);
        self.since_ns = self.since_ns.max(ns("mic_back_ns"));
        let muted = ns("mic_muted_since_ns");
        if muted > 0 {
            let end = self.until_ns.unwrap_or(self.at_ns);
            let until = muted.min(end);
            self.media_s = (self.media_s - (end - until) as f64 / 1e9).max(0.0);
            self.until_ns = Some(until);
        }
        self
    }
}

/// The part of a piece that goes in a recording: skip this much of it, keep this much, at these media seconds.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Keep {
    pub skip_ns: u64,
    pub keep_ns: u64,
    pub at_s: f64,
}

/// Less of a piece than this inside the recording is not kept.
const MIN_KEEP_NS: u64 = 500_000_000;

/// The part of a piece that began at `start_ns` and lasts `len_ns` inside the stretch `look` is about: what was said
/// before the recording, in a pause or after the stop is never kept, and what was said inside it always is (the piece
/// that straddles the start, a resume, a pause or the stop gives its part).
pub fn place(look: &Look, start_ns: Option<u64>, len_ns: u64) -> Option<Keep> {
    let start = start_ns?;
    let end = look.until_ns.unwrap_or(look.at_ns);
    let (from, to) = (start.max(look.since_ns), start.saturating_add(len_ns).min(end));
    if start > look.at_ns || to < from.saturating_add(MIN_KEEP_NS) {
        return None;
    }
    Some(Keep { skip_ns: from - start, keep_ns: to - from, at_s: (look.media_s - (end - from) as f64 / 1e9).max(0.0) })
}

/// Where a piece (the part of it kept) goes: the recording (who it is and its file), and the media seconds it starts
/// at and lasts.
#[derive(Clone, Debug, PartialEq)]
pub struct Kept {
    pub id: String,
    pub path: PathBuf,
    pub at_s: f64,
    pub len_s: f64,
    /// When it was said.
    pub spoken: Spoken,
}

/// When what `kept` holds was said, if it may go out `now` (the captions on the picture and on the live): still in the
/// stretch being recorded, since the live began — a caption comes seconds after its words, and what was on the air then
/// may be over. The engine asks again, at the moment it goes out (`cast_engine::speech`).
fn airable(now: Option<&Look>, kept: &Kept) -> Option<Spoken> {
    let l = now.filter(|l| l.path == kept.path && identity(&l.path, l.origin_ns) == kept.id)?;
    (l.until_ns.is_none() && l.air_since_ns.is_some_and(|s| kept.spoken.from_ns >= s)).then_some(kept.spoken)
}

/// The samples of `piece` (48 kHz stereo) that `keep` keeps, in whole groups of 3 frames (what goes down to 16 kHz).
fn kept_samples(piece: &[f32], keep: &Keep) -> std::ops::Range<usize> {
    let frames = |ns: u64| (ns as u128 * RATE as u128 / 1_000_000_000) as usize;
    let skip = frames(keep.skip_ns).div_ceil(3) * 3 * CHANNELS;
    let len = frames(keep.keep_ns) / 3 * 3 * CHANNELS;
    skip.min(piece.len())..(skip + len).min(piece.len())
}

/// How long `samples` (48 kHz stereo) last.
fn length_ns(samples: usize) -> u64 {
    (samples / CHANNELS) as u64 * 1_000_000_000 / RATE as u64
}

/// What of a piece (its first sample captured at `start_ns`) goes to the gate and the model, and where it is kept: the
/// part inside the recording `look` shows; none of it (None) when one runs that did not hear it (paused, muted, said
/// before it: nobody's, not even this page's); all of it when none runs (shown on the page, never kept).
fn to_hear(piece: &[f32], start_ns: Option<u64>, look: Option<Look>) -> Option<(&[f32], Option<Kept>)> {
    let Some(look) = look else { return Some((piece, None)) };
    let Some(keep) = place(&look, start_ns, length_ns(piece.len())) else { return (!look.running).then_some((piece, None)) };
    let part = &piece[kept_samples(piece, &keep)];
    let from_ns = start_ns.unwrap_or(0) + keep.skip_ns;
    let kept = Kept {
        id: identity(&look.path, look.origin_ns),
        path: look.path,
        at_s: keep.at_s,
        len_s: length_ns(part.len()) as f64 / 1e9,
        spoken: Spoken { from_ns, to_ns: from_ns + keep.keep_ns },
    };
    Some((part, Some(kept)))
}

/// Whether a piece in which the gate heard `hearing` goes to the model: speech, and not skipped by the rest (silence
/// never counts against the rest).
fn goes_to_model(hearing: Hearing, rest: &mut Rest) -> bool {
    hearing.is_speech() && !rest.skips(hearing)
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

/// How the page reaches the scenes of the profile in use (the app sets it): their captions layers are what is burned
/// into the video.
pub struct SceneEdit {
    /// The collection as it is, and why it cannot change now (a recording running), if so.
    pub read: Box<dyn Fn() -> Option<(crate::scenes::Collection, Option<String>)>>,
    /// Changes it with `f` (true: it changed): saved, and the scene editor, the Studio and a preview follow. Err: why
    /// not now.
    pub edit: Box<EditScenes>,
}

thread_local! {
    static SCENE_EDIT: std::cell::RefCell<Option<std::rc::Rc<SceneEdit>>> = const { std::cell::RefCell::new(None) };
}

/// Makes a change to the scenes (the change's word: whether it changed them), or says why not now.
pub type EditScenes = dyn Fn(&mut dyn FnMut(&mut crate::scenes::Collection) -> bool) -> Result<bool, String>;

/// The app's way to the scenes (see [`SceneEdit`]).
pub fn set_scene_edit(e: SceneEdit) {
    SCENE_EDIT.with(|s| *s.borrow_mut() = Some(std::rc::Rc::new(e)));
}

fn scene_edit() -> Option<std::rc::Rc<SceneEdit>> {
    SCENE_EDIT.with(|s| s.borrow().clone())
}

/// The cues written so far, per track of a recording (the track's file and the recording's identity): turning the
/// captions off and on again (a new language) goes on with the same files, and a new recording at the same name (a new
/// file) starts new ones.
static CUES: std::sync::Mutex<Vec<KeptTrack>> = std::sync::Mutex::new(Vec::new());

/// A track being written: its file, the recording's identity, its cues and where each spoken language starts in it.
type KeptTrack = (PathBuf, String, Vec<Cue>, LanguageStarts);

/// Adds `cue` to the captions of the recording `id` ([`identity`]) and writes its `.vtt` again.
#[cfg(test)]
fn add_cue(recording: &Path, id: &str, cue: Cue) -> std::io::Result<()> {
    add_cue_to(recording, None, id, cue)
}

/// Adds `cue` to the track of the recording `id` in `language` (None: the language spoken; [`vtt_path_for`]) and
/// writes that `.vtt` again.
fn add_cue_to(recording: &Path, language: Option<&str>, id: &str, cue: Cue) -> std::io::Result<()> {
    add_cue_in(recording, language, id, cue, None)
}

/// [`add_cue_to`], the cue said in `spoken` (the spoken track's: a change of the language spoken is marked there).
fn add_cue_in(recording: &Path, language: Option<&str>, id: &str, cue: Cue, spoken: Option<&str>) -> std::io::Result<()> {
    let target = vtt_path_for(recording, language);
    let mut all = CUES.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    // another recording's tracks are done with
    all.retain(|(_, i, _, _)| i == id);
    let k = match all.iter().position(|(p, _, _, _)| *p == target) {
        Some(k) => k,
        None => {
            // the app may have restarted while the recording went on: its .vtt (ours, for this very recording) goes on,
            // with the language changes marked in it
            let text = read_vtt_file(&target);
            let earlier = text.as_deref().and_then(read_vtt).filter(|(i, _)| i == id);
            let starts = earlier.as_ref().map(|_| language_starts(text.as_deref().unwrap_or(""))).unwrap_or_default();
            all.push((target.clone(), id.to_string(), earlier.map(|(_, c)| c).unwrap_or_default(), starts));
            all.len() - 1
        }
    };
    let (_, _, cues, starts) = &mut all[k];
    // in time order: a translation (made on a thread of its own) may come after a caption said later
    let at = cues.partition_point(|c| c.start <= cue.start);
    if at == cues.len() {
        if let Some(l) = spoken.filter(|l| starts.last().is_none_or(|(_, last)| last != l)) {
            starts.push((cues.len(), l.to_string()));
        }
    } else {
        // (the cues after it move one place: so do the language starts at them)
        for (i, _) in starts.iter_mut().filter(|(i, _)| *i > at || (*i == at && at > 0)) {
            *i += 1;
        }
    }
    cues.insert(at, cue);
    write_vtt_at(&target, id, cues, starts)
}

/// The language of the main track (`a.vtt`) of the recording `id` at `recording`: the one its first caption was said in
/// (None while it has none). It stays the main track's for the whole recording (F18: a change of the language spoken
/// turned its Portuguese into English).
fn main_language(recording: &Path, id: &str) -> Option<String> {
    let target = vtt_path(recording);
    {
        let all = CUES.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some((_, _, _, starts)) = all.iter().find(|(p, i, _, _)| *p == target && i == id) {
            if let Some((_, l)) = starts.first() {
                return Some(l.clone());
            }
        }
    }
    // (the app restarted while the recording went on: its track says — marked when the language changed in it, else
    // the language its captions are in, the last ones read)
    let text = read_vtt_file(&target)?;
    let (_, cues) = read_vtt(&text).filter(|(i, _)| i == id)?;
    language_starts(&text).first().map(|(_, l)| l.clone()).or_else(|| {
        let said: Vec<&str> = cues.iter().rev().take(20).map(|c| c.text.as_str()).collect();
        language_of(&said.join(" ")).map(str::to_string)
    })
}

/// Whether a caption says anything (L15: a line of the transcription with only its time).
fn says_something(text: &str) -> bool {
    text.chars().any(char::is_alphanumeric)
}

/// One piece of the microphone (or the part of it inside a recording, [`to_hear`]), in which the gate `heard` what it
/// did: transcribed only when that is speech; its caption (an answer that is not [`looks_made_up`]) goes to the page
/// and, when `kept` says where, to the `.vtt` (when asked) at its moment in the recording. `transcribe` is the model.
fn process_piece(
    piece: &[f32],
    heard: Hearing,
    kept: Option<Kept>,
    language: &str,
    mut transcribe: impl FnMut(&[f32]) -> Result<Answer, String>,
    write_vtt_on: bool,
) -> Option<Heard> {
    if !heard.is_speech() {
        return None;
    }
    let mut first: Option<Option<String>> = None;
    let r = caption_of(piece, heard, language, |p| {
        let r = transcribe(p);
        if first.is_none() {
            first = Some(r.as_ref().ok().and_then(|(t, _, _)| t.clone()));
        }
        r
    });
    Some(match r {
        Ok((text, took, _)) => {
            let text = text.filter(|t| says_something(t));
            // the language its first answer is in (when clear): another than the one picked means the model
            // transcribed what was spoken instead of writing in the language picked
            let answered_in = first.flatten().as_deref().and_then(answer_language);
            let mut unsaved = None;
            // the main track keeps the language it began in (a caption said in another reaches it translated); one said
            // in another goes, as said, to that language's own track (F18)
            let main_language = kept.as_ref().filter(|_| write_vtt_on).map(|k| main_language(&k.path, &k.id).unwrap_or_else(|| language.to_string()));
            if let (Some(t), Some(k), Some(main)) = (&text, &kept, &main_language) {
                // the person is told when the captions are not being kept (another program's .vtt there, a folder that
                // cannot be written): never a recording that ends without the captions they counted on
                let own = (main != language).then_some(language);
                let cue = Cue { start: k.at_s, end: k.at_s + k.len_s, text: t.clone() };
                if let Err(e) = add_cue_in(&k.path, own, &k.id, cue, own.is_none().then_some(language)) {
                    unsaved = Some(trf(
                        "The captions are not being saved in {file}: {why}",
                        &[("file", vtt_path_for(&k.path, own).display().to_string()), ("why", e.to_string())],
                    ));
                }
            }
            Heard {
                early: false,
                kept,
                text,
                took,
                error: None,
                unsaved,
                answered_in,
                switching: false,
                speech_ms: heard.voice_ms,
                language: language.to_string(),
                main_language,
                ..Heard::default()
            }
        }
        Err(e) => Heard { error: Some(e), ..Heard::default() },
    })
}

/// What the worker tells the page about a piece.
#[derive(Default)]
struct Heard {
    /// An early look's ([`Window::Early`]): its text only goes on screen (and into the video), never written down.
    early: bool,
    /// Where in a recording it was said, when it is kept there.
    kept: Option<Kept>,
    text: Option<String>,
    took: Duration,
    error: Option<String>,
    /// Why its caption could not be written to the recording's `.vtt`.
    unsaved: Option<String>,
    /// The language its first answer is in, when clear ([`language_of`]).
    answered_in: Option<&'static str>,
    /// The answers keep coming in another language than the one picked ([`Switching`]): it is likely not the one
    /// spoken.
    switching: bool,
    /// Milliseconds of a voice the detector heard in it ([`Hearing::voice_ms`]): word by word, the words are spread
    /// over it.
    speech_ms: u32,
    /// Its caption was to be translated, but the translator was still busy with the ones before (it gets none).
    translation_skipped: bool,
    /// Who spoke when in it ([`crate::speakers`]), and how much speech each voice of the session has had (ms).
    turns: Vec<SpeakerTurn>,
    voices: [u32; crate::speakers::MAX_SPEAKERS],
    /// When it was said, if it may go out to others ([`airable`]): on the recording's picture, and on the live.
    air: Option<Spoken>,
    /// The language it was transcribed in (the one spoken then).
    language: String,
    /// The language of the main track of the recording it is kept in, when its tracks are written ([`main_language`]).
    main_language: Option<String>,
}

/// Sends a caption where it goes besides the page's own lines (on the GTK thread), each only as far as it may be there (what
/// silences what: `cast_engine::speech`): the captions on the video (and the page's picture of them, which shows it either
/// way), the Director, and the live's captions track when `live` says the person wants it there.
fn publish(h: &Heard, live: bool) {
    let Some(t) = &h.text else { return };
    crate::caption_layer::heard(t, Duration::from_millis(u64::from(h.speech_ms)), h.air);
    if h.early {
        return;
    }
    if let Some(k) = &h.kept {
        tell(&k.id, &k.path, k.at_s, t);
    }
    if let Some(spoken) = to_the_live(h, live) {
        to_live(t, crate::caption_layer::style() == crate::scenes::CaptionStyle::Top, spoken);
    }
}

/// When the caption `h` goes to the live's captions track (`ticked`: the person wants it there), when it was said: only a
/// piece's, kept in the recording running, that may go out.
fn to_the_live(h: &Heard, ticked: bool) -> Option<Spoken> {
    h.air.filter(|_| ticked && !h.early && h.kept.is_some() && h.text.is_some())
}

/// The languages the captions tell apart, in the order of [`language_scores`].
const LANGUAGES: [&str; 3] = ["pt", "en", "es"];

/// The languages the page offers as the one spoken (its three buttons).
pub const SPOKEN_LANGUAGES: [&str; 3] = LANGUAGES;

/// The frequent words of each of [`LANGUAGES`] (articles, prepositions, pronouns, the commonest verbs, adverbs and
/// numbers): a word two or three languages have is in each of their lists and counts for all of them ("a", "no", "me",
/// Spanish and Portuguese "dos", "como", "para", "todos", "da"; English and Portuguese "as"; English and Spanish
/// "son": the Brazilian and American word lists and the common Spanish words held against each list, round 20). A
/// word a language has but seldom says stays out of its list: Spanish "e" (only before "i": "padres e hijos") and
/// "mas" for "but" (written, not said) are Portuguese words here.
const MARKERS: [&[&str]; 3] = [
    &[
        "o",
        "a",
        "os",
        "as",
        "um",
        "uma",
        "uns",
        "umas",
        "de",
        "do",
        "da",
        "dos",
        "das",
        "no",
        "na",
        "nos",
        "nas",
        "em",
        "num",
        "numa",
        "ao",
        "aos",
        "à",
        "às",
        "pelo",
        "pela",
        "pelos",
        "pelas",
        "por",
        "para",
        "pra",
        "com",
        "sem",
        "que",
        "se",
        "não",
        "e",
        "é",
        "são",
        "está",
        "estão",
        "estava",
        "estou",
        "foi",
        "era",
        "eu",
        "você",
        "vocês",
        "ele",
        "ela",
        "eles",
        "elas",
        "nós",
        "me",
        "te",
        "lhe",
        "meu",
        "minha",
        "meus",
        "minhas",
        "teu",
        "tua",
        "seu",
        "sua",
        "dele",
        "dela",
        "isso",
        "isto",
        "esse",
        "essa",
        "este",
        "esta",
        "aquele",
        "aquela",
        "mas",
        "ou",
        "também",
        "muito",
        "muita",
        "muitos",
        "mais",
        "menos",
        "já",
        "ainda",
        "quando",
        "onde",
        "como",
        "porque",
        "então",
        "tem",
        "têm",
        "vai",
        "vou",
        "vamos",
        "agora",
        "aqui",
        "lá",
        "aí",
        "ali",
        "bem",
        "só",
        "até",
        "sobre",
        "depois",
        "antes",
        "nada",
        "tudo",
        "gente",
        "obrigado",
        "obrigada",
        "hoje",
        "amanhã",
        "ontem",
        "dia",
        "dias",
        "ano",
        "anos",
        "acho",
        "sei",
        "ter",
        "fazer",
        "ser",
        "pode",
        "posso",
        "quer",
        "quero",
        "sempre",
        "nunca",
        "comigo",
        "contigo",
        "outra",
        "outro",
        "vez",
        "vezes",
        "dois",
        "duas",
        "três",
        "quanto",
        "qual",
        "quem",
        "tá",
        "né",
        "sim",
        "favor",
        "faz",
        "fica",
        "preciso",
        "novo",
        "nova",
        "fora",
        "perto",
        "dez",
        "sete",
        "nove",
        "oito",
        "demais",
        "água",
        "janela",
        "porta",
        "noite",
        "tempo",
        "coisa",
        "festa",
        "trabalho",
        "dinheiro",
        "chuva",
        "bateria",
        "telefone",
        "filho",
        "filha",
        "irmão",
        "preço",
        "caneta",
        "café",
        "leite",
        "cedo",
        "tarde",
        "fim",
        "nome",
        "hora",
        "rua",
        "cidade",
        "algo",
        "cerca",
        "demasiado",
        "más",
        "solo",
        "todo",
        "todos",
        "tu",
        "time",
        "filme",
    ],
    &[
        "the",
        "a",
        "an",
        "of",
        "to",
        "in",
        "on",
        "at",
        "by",
        "for",
        "with",
        "from",
        "and",
        "or",
        "but",
        "is",
        "are",
        "was",
        "were",
        "be",
        "been",
        "it",
        "its",
        "this",
        "that",
        "these",
        "those",
        "i",
        "you",
        "he",
        "she",
        "we",
        "they",
        "my",
        "your",
        "his",
        "her",
        "our",
        "their",
        "me",
        "him",
        "us",
        "them",
        "not",
        "no",
        "do",
        "does",
        "did",
        "have",
        "has",
        "had",
        "will",
        "would",
        "can",
        "could",
        "should",
        "what",
        "which",
        "who",
        "when",
        "where",
        "how",
        "why",
        "there",
        "here",
        "so",
        "if",
        "then",
        "than",
        "just",
        "very",
        "all",
        "some",
        "any",
        "about",
        "into",
        "out",
        "up",
        "going",
        "get",
        "got",
        "because",
        "thank",
        "thanks",
        "today",
        "tomorrow",
        "yesterday",
        "day",
        "year",
        "think",
        "know",
        "want",
        "after",
        "before",
        "every",
        "until",
        "need",
        "more",
        "time",
        "let",
        "go",
        "see",
        "right",
        "back",
        "again",
        "too",
        "now",
        "home",
        "good",
        "please",
        "yes",
        "one",
        "two",
        "three",
        "ten",
        "seven",
        "nine",
        "eight",
        "twice",
        "new",
        "as",
        "favor",
        "era",
        "café",
        "solo",
        "fin",
        "son",
        "sin",
        "con",
    ],
    &[
        "el",
        "la",
        "los",
        "las",
        "lo",
        "un",
        "una",
        "unos",
        "unas",
        "a",
        "de",
        "del",
        "al",
        "en",
        "por",
        "para",
        "con",
        "sin",
        "que",
        "se",
        "no",
        "y",
        "o",
        "es",
        "son",
        "está",
        "están",
        "estaba",
        "estoy",
        "fue",
        "era",
        "yo",
        "tú",
        "usted",
        "ustedes",
        "él",
        "ella",
        "ellos",
        "ellas",
        "nosotros",
        "me",
        "te",
        "le",
        "les",
        "nos",
        "mi",
        "mis",
        "tu",
        "tus",
        "su",
        "sus",
        "nuestro",
        "nuestra",
        "esto",
        "eso",
        "este",
        "esta",
        "ese",
        "esa",
        "aquel",
        "pero",
        "también",
        "muy",
        "mucho",
        "mucha",
        "muchos",
        "más",
        "menos",
        "ya",
        "todavía",
        "cuando",
        "cuándo",
        "donde",
        "dónde",
        "como",
        "cómo",
        "qué",
        "porque",
        "entonces",
        "tiene",
        "tienen",
        "hay",
        "va",
        "voy",
        "vamos",
        "ahora",
        "aquí",
        "ahí",
        "allí",
        "bien",
        "solo",
        "hasta",
        "sobre",
        "después",
        "antes",
        "nada",
        "todo",
        "todos",
        "gracias",
        "hoy",
        "mañana",
        "ayer",
        "día",
        "días",
        "año",
        "años",
        "creo",
        "sé",
        "tener",
        "hacer",
        "ser",
        "puede",
        "puedo",
        "quiere",
        "quiero",
        "siempre",
        "nunca",
        "conmigo",
        "contigo",
        "otra",
        "otro",
        "vez",
        "veces",
        "dos",
        "tres",
        "cuánto",
        "cuál",
        "quién",
        "sí",
        "favor",
        "hace",
        "necesito",
        "nuevo",
        "nueva",
        "fuera",
        "cerca",
        "diez",
        "siete",
        "nueve",
        "ocho",
        "algo",
        "demasiado",
        "agua",
        "ventana",
        "puerta",
        "noche",
        "tiempo",
        "cosa",
        "fiesta",
        "trabajo",
        "dinero",
        "lluvia",
        "batería",
        "teléfono",
        "hijo",
        "hija",
        "hermano",
        "precio",
        "bolígrafo",
        "café",
        "leche",
        "temprano",
        "tarde",
        "fin",
        "nombre",
        "hora",
        "calle",
        "ciudad",
        "da",
        "os",
        "preciso",
        "película",
    ],
];

/// The spellings and endings only one of [`LANGUAGES`] has, each a word's: (what it is, the language, whether a word
/// has it). Each fires on at most a tiny share of the other languages' common words (tests-data/palavras-comuns-pt-en-es
/// .tsv, a test): "ie" and "ue" were Spanish here once and are not — "cliente", "ambiente", "friend", "true", "blue".
type Spelling = (&'static str, usize, fn(&str) -> bool);
const SPELLINGS: [Spelling; 16] = [
    ("ç ã õ ê ô à", 0, |w| w.contains(['ç', 'ã', 'õ', 'ê', 'ô', 'à'])),
    ("nh", 0, |w| w.contains("nh")),
    ("lh", 0, |w| w.contains("lh")),
    // a gerund: "dormindo", "fazendo" (Spanish "-iendo", "-yendo": "comiendo", "leyendo")
    ("-endo, -indo", 0, |w| (w.ends_with("endo") || w.ends_with("indo")) && !w.ends_with("iendo") && !w.ends_with("yendo")),
    // a past: "ficou", "comeu", "comprei", "pediu", "foram", "esperaram" (Spanish: "-ó", "-aron", "-ieron")
    ("-ou, -eu, -ei, -iu, -aram, -eram, -iram", 0, |w| {
        ["ou", "eu", "ei", "iu", "aram", "eram", "iram"].iter().any(|e| w.ends_with(e)) && !matches!(w, "you" | "thou")
    }),
    ("-dade", 0, |w| w.ends_with("dade")),
    // "também", "ninguém", "alguém", "porém", "parabéns"
    ("-ém, -éns", 0, |w| w.ends_with("ém") || w.ends_with("éns")),
    ("-ável, -ível, -óvel", 0, |w| ["ável", "ível", "óvel", "áveis", "íveis", "óveis"].iter().any(|e| w.ends_with(e))),
    ("an apostrophe", 1, |w| w.contains(['\'', '’'])),
    ("th", 1, |w| w.contains("th")),
    ("w", 1, |w| w.contains('w')),
    // "very", "happy" (not "muy", "hay", "hoy": a vowel before the "y")
    ("a consonant and y at the end", 1, |w| {
        let c: Vec<char> = w.chars().collect();
        c.len() >= 3 && c[c.len() - 1] == 'y' && !"aeiou".contains(c[c.len() - 2])
    }),
    ("ñ", 2, |w| w.contains('ñ')),
    ("-ión", 2, |w| w.ends_with("ión") || w.ends_with("iones")),
    ("ll at the start", 2, |w| w.starts_with("ll")),
    // "-dad"; "-ía" after a consonant: "día", "había", "tenían", "policía" (Portuguese "saía" has a vowel before it)
    ("-dad, -ía after a consonant", 2, |w| {
        let stem = w.trim_end_matches(['s', 'n']);
        let c: Vec<char> = stem.chars().collect();
        w.ends_with("dad") || (c.len() >= 3 && stem.ends_with("ía") && !"aeiouáéíóú".contains(c[c.len() - 3]))
    }),
];

/// How much `text` looks like each of [`LANGUAGES`]: a point for each of its words in that language's [`MARKERS`], one
/// for each word with a spelling or an ending only that language has ([`SPELLINGS`]), and one for Spanish for "¿" or
/// "¡" in the text.
fn language_scores(text: &str) -> [f32; 3] {
    let mut score = [0.0f32; 3];
    for word in words_of(text) {
        for (l, markers) in MARKERS.iter().enumerate() {
            if markers.contains(&word.as_str()) {
                score[l] += 1.0;
            }
        }
        for (_, l, has) in SPELLINGS {
            if has(&word) {
                score[l] += 1.0;
            }
        }
    }
    if text.contains(['¿', '¡']) {
        score[2] += 1.0;
    }
    score
}

/// How far `text` leans to `language` against the likeliest other one ([`language_scores`]): above 0 it is that
/// language, below 0 another, 0 when the words say nothing either way ("Okay.") or as much for both.
fn leaning(text: &str, language: &str) -> f32 {
    let score = language_scores(text);
    let Some(me) = LANGUAGES.iter().position(|l| *l == language) else { return 0.0 };
    let other = (0..LANGUAGES.len()).filter(|i| *i != me).map(|i| score[i]).fold(0.0f32, f32::max);
    score[me] - other
}

/// The language a text is in (pt, en, es; None: not clear): the likeliest by [`language_scores`], when it has two
/// points or more and at least one more than the next one ("Mi hermana estudia medicina en una universidad" is
/// Spanish, "My sister studies medicine at a university" English; "Okay." is not clear, nor a stock phrase alone,
/// "Thank you.", which the model writes out of sounds in any language).
fn language_of(text: &str) -> Option<&'static str> {
    // what the model writes out of sounds, in whatever language, says nothing about the one spoken
    if stock_phrase(text) {
        return None;
    }
    let score = language_scores(text);
    let mut order: Vec<usize> = (0..LANGUAGES.len()).collect();
    order.sort_by(|a, b| score[*b].total_cmp(&score[*a]));
    (score[order[0]] >= 2.0 && score[order[0]] - score[order[1]] >= 1.0).then_some(LANGUAGES[order[0]])
}

/// The language a first answer is in, for the page's warning ([`Switching`]): only an answer of [`WARNING_WORDS`] or more
/// ([`language_of`]) — a shorter one is too often a mishearing of a short phrase ("It's out, show." for "Tchau, tchau.",
/// "Ditch out, show!"), and says too little of its language.
fn answer_language(t: &str) -> Option<&'static str> {
    (words_of(t).len() >= WARNING_WORDS).then(|| language_of(t)).flatten()
}
/// Measured (round 22, every recorded corpus): counting every clear first answer, the warning came on in 4 of 12 090
/// pieces with the language spoken picked (the 21st critic's "It's out, show." / "Ditch out, show!" for "Tchau,
/// tchau." four in a row); counting those of four words or more, in none — and with another language picked it still
/// comes on in 1 198 of 1 937 (1 255 before).
const WARNING_WORDS: usize = 4;

/// Whether the answers keep coming in another language than the one picked: 4 of the last 8 answers whose language
/// is clear. Measured on every recorded corpus (round 20): with the language spoken picked, never (7 127 pieces; 3 of
/// 6 came on twice, where the model wrote English for Spanish asked in Spanish); with another one picked, on in 889 of
/// 1 337 pieces (the model writes what was spoken instead of translating).
#[derive(Default)]
struct Switching {
    recent: std::collections::VecDeque<bool>,
}

impl Switching {
    const WINDOW: usize = 8;
    const ENOUGH: usize = 4;

    /// A piece's [`Heard::answered_in`] with `picked` the language picked; whether the answers keep coming in
    /// another one.
    fn see(&mut self, answered_in: Option<&str>, picked: &str) -> bool {
        if let Some(f) = answered_in.map(|a| a != picked) {
            self.recent.push_back(f);
            if self.recent.len() > Self::WINDOW {
                self.recent.pop_front();
            }
        }
        self.recent.iter().filter(|f| **f).count() >= Self::ENOUGH
    }
}

/// How long a slider rests before its value goes to the scenes (a drag changes them once in a while, not at every step).
const SLIDER_REST: Duration = Duration::from_millis(80);

/// The page's "burned into the video" controls, bound to the captions layers of the scenes in use (through
/// [`SceneEdit`]): the style cards, "Burn into the video", the size and the margin (each a slider and its value), and the line that says what they do or why they
/// cannot now. Shown as the scenes are when the page shows, after each change, and every second while it shows (a
/// recording started or ended, the editor changed them).
fn burned_in(
    page: &gtk::Box,
    cards: &[(crate::scenes::CaptionStyle, gtk::Box, gtk::Button)],
    burn: &gtk::CheckButton,
    size: (&gtk::Scale, &gtk::Label),
    margin: (&gtk::Scale, &gtk::Label),
    note: &gtk::Label,
) {
    use crate::caption_layer::{self as layer, Burn};
    use crate::scenes::CaptionStyle;
    use gtk::glib;
    use gtk::prelude::*;
    use std::cell::{Cell, RefCell};
    use std::rc::Rc;

    struct Parts {
        cards: Vec<(CaptionStyle, gtk::Box, gtk::Button)>,
        burn: gtk::CheckButton,
        size: (gtk::Scale, gtk::Label),
        margin: (gtk::Scale, gtk::Label),
        note: gtk::Label,
        /// What is shown (the scenes' state and why they cannot change), to redraw only what changed.
        shown: RefCell<Option<(Option<Burn>, Option<String>)>>,
        /// Set while the page itself moves its controls (their handlers then change nothing).
        syncing: Cell<bool>,
        /// Scenes left without captions because they were full, at the last "on".
        full: Cell<usize>,
        /// Each slider's value waiting to go to the scenes (size, margin).
        pending: [Cell<bool>; 2],
    }
    let p = Rc::new(Parts {
        cards: cards.to_vec(),
        burn: burn.clone(),
        size: (size.0.clone(), size.1.clone()),
        margin: (margin.0.clone(), margin.1.clone()),
        note: note.clone(),
        shown: RefCell::new(None),
        syncing: Cell::new(false),
        full: Cell::new(0),
        pending: [Cell::new(false), Cell::new(false)],
    });
    let show = |p: &Parts, force: bool| {
        let read = scene_edit().and_then(|e| (e.read)());
        let now = match &read {
            Some((c, why)) => (Some(layer::burn_of(c)), why.clone()),
            None => (None, Some(tr("The scenes are not loaded yet.").to_string())),
        };
        if !force && p.shown.borrow().as_ref() == Some(&now) {
            return;
        }
        let (state, why) = now.clone();
        *p.shown.borrow_mut() = Some(now);
        p.syncing.set(true);
        let can = why.is_none();
        let with = state.is_some_and(|b| b.with > 0);
        for (style, card, b) in &p.cards {
            let on = state.is_some_and(|s| s.with > 0 && s.style == *style);
            if on {
                card.add_css_class("on");
            } else {
                card.remove_css_class("on");
            }
            b.set_sensitive(can);
        }
        p.burn.set_sensitive(can);
        p.burn.set_active(state.is_some_and(|s| s.all()));
        p.burn.set_inconsistent(state.is_some_and(|s| s.with > 0 && !s.all()));
        if let Some(s) = state {
            for (k, ((sc, v), value)) in [(&p.size, s.size), (&p.margin, s.margin)].into_iter().enumerate() {
                // (a value the person just set and not sent yet stays as it is)
                if !p.pending[k].get() && sc.value() != f64::from(value) {
                    sc.set_value(f64::from(value));
                }
                v.set_label(&trf("{n} px", &[("n", value.to_string())]));
            }
        }
        for (sc, v) in [&p.size, &p.margin] {
            sc.set_sensitive(can && with);
            v.set_visible(with);
        }
        let text = match (state, why) {
            (_, Some(why)) => why,
            (Some(s), None) if s.with == 0 => {
                tr("Not burned into the video: turn it on, or pick a style, and every scene gets the captions layer.").to_string()
            }
            (Some(s), None) => {
                let mut t = if s.all() {
                    String::new()
                } else {
                    trf("Burned into {with} of the {n} scenes.", &[("with", s.with.to_string()), ("n", s.scenes.to_string())])
                };
                if p.full.get() > 0 {
                    let full = if p.full.get() == 1 {
                        tr("1 full scene (8 layers) has no room for the captions.").to_string()
                    } else {
                        trf("{n} full scenes (8 layers) have no room for the captions.", &[("n", p.full.get().to_string())])
                    };
                    t = if t.is_empty() { full } else { format!("{t} {full}") };
                }
                t
            }
            (None, None) => String::new(),
        };
        p.note.set_label(&text);
        p.syncing.set(false);
        // the page's picture and the live's captions track (at the top or not) follow the layers' style
        if let Some(s) = state.filter(|s| s.with > 0) {
            layer::show_style(s.style);
        }
    };
    let show = Rc::new(show);
    // a change through the app, then the page as the scenes are
    let change = {
        let (p, show) = (p.clone(), show.clone());
        Rc::new(move |f: &mut dyn FnMut(&mut crate::scenes::Collection) -> bool| {
            if let Some(e) = scene_edit() {
                let r = (e.edit)(f);
                show(&p, true);
                if let Err(why) = r {
                    p.note.set_label(&why);
                }
            }
        })
    };
    let look = |p: &Parts| -> Burn {
        p.shown.borrow().as_ref().and_then(|(s, _)| *s).unwrap_or(Burn {
            scenes: 0,
            with: 0,
            style: CaptionStyle::Band,
            size: crate::scenes::CAPTION_SIZE,
            top: false,
            margin: layer::DEFAULT_MARGIN,
        })
    };
    for (style, _, b) in cards {
        let (style, p, change) = (*style, p.clone(), change.clone());
        b.connect_clicked(move |_| {
            if p.syncing.get() {
                return;
            }
            let now = look(&p);
            if now.with > 0 {
                change(&mut |c| layer::set_style(c, style));
                return;
            }
            // no captions layer yet: the card turns burning in on, with its style
            let full = p.clone();
            change(&mut move |c| {
                let (changed, n) = layer::set_burn(c, true, Burn { style, top: style == CaptionStyle::Top, ..now });
                full.full.set(n);
                changed
            });
        });
    }
    {
        let (p, change) = (p.clone(), change.clone());
        burn.connect_toggled(move |c| {
            if p.syncing.get() {
                return;
            }
            let (on, now, p2) = (c.is_active(), look(&p), p.clone());
            change(&mut move |col| {
                let (changed, full) = layer::set_burn(col, on, now);
                p2.full.set(if on { full } else { 0 });
                changed
            });
        });
    }
    for (k, sc) in [size.0, margin.0].into_iter().enumerate() {
        let (p, change) = (p.clone(), change.clone());
        sc.connect_value_changed(move |sc| {
            if p.syncing.get() || p.pending[k].replace(true) {
                return;
            }
            let (p, change, sc) = (p.clone(), change.clone(), sc.clone());
            glib::timeout_add_local_once(SLIDER_REST, move || {
                p.pending[k].set(false);
                let v = sc.value().round().max(0.0) as u32;
                if k == 0 {
                    change(&mut |c| layer::set_size(c, v));
                } else {
                    change(&mut |c| layer::set_margin(c, v));
                }
            });
        });
    }
    {
        let (p, show) = (p.clone(), show.clone());
        page.connect_map(move |_| show(&p, true));
    }
    show(&p, true);
    let (alive, p) = (page.downgrade(), p.clone());
    glib::timeout_add_seconds_local(1, move || {
        let Some(page) = alive.upgrade() else { return glib::ControlFlow::Break };
        if page.is_mapped() && !p.pending.iter().any(Cell::get) {
            show(&p, false);
        }
        glib::ControlFlow::Continue
    });
}

/// A track's row on the page: its name, what it is (on screen, a track only) and its last line.
fn track_row(name: &str, kind: &str) -> (gtk::Box, gtk::Label, gtk::Label) {
    use crate::ui::widgets::{hbox, label, line_height, vbox};
    use gtk::prelude::*;
    let row = vbox(2);
    let head = hbox(8);
    let n = label(name, &["t12", "medium"]);
    line_height(&n, 15);
    n.set_hexpand(true);
    n.set_xalign(0.0);
    head.append(&n);
    head.append(&label(kind, &["t11", "medium", "perf-verdict", "ample"]));
    row.append(&head);
    let last = label("—", &["t11", "muted"]);
    last.set_ellipsize(gtk::pango::EllipsizeMode::End);
    last.set_max_width_chars(1);
    last.set_hexpand(true);
    last.set_xalign(0.0);
    row.append(&last);
    (row, n, last)
}

/// What the captions are doing now, for the Director's "Captions and translation" (the page keeps it).
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Status {
    /// The captions are on.
    pub on: bool,
    /// The language spoken, and the ones translated into.
    pub language: String,
    pub translations: Vec<String>,
    /// The voice model's last time, and the translation's.
    pub took_ms: Option<u64>,
    pub translate_ms: Option<u64>,
    /// The last translation: its language and text.
    pub last_translation: Option<(String, String)>,
}

thread_local! {
    static STATUS: std::cell::RefCell<Status> = std::cell::RefCell::new(Status { language: String::from("pt"), ..Status::default() });
}

/// What the captions are doing now (on the GTK thread).
pub fn status() -> Status {
    STATUS.with(|s| s.borrow().clone())
}

fn set_status(f: impl FnOnce(&mut Status)) {
    STATUS.with(|s| f(&mut s.borrow_mut()));
}

/// The language's name as the page shows it.
pub fn language_name(code: &str) -> &'static str {
    TRANSLATION_LANGUAGES.iter().find(|(c, _)| *c == code).map_or("Português", |(_, n)| n)
}

/// A turn of one voice: the `speaker`th of the session (as [`crate::speakers`] numbers them), from when to when
/// (CLOCK_MONOTONIC seconds).
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct SpeakerTurn {
    pub speaker: usize,
    pub from_s: f64,
    pub to_s: f64,
}

/// The voices of the captions session on the page: their turns (the last [`TURNS_KEPT_S`]), and the people they are
/// shown as, in the order each became surely a voice ([`crate::speakers::ESTABLISHED_MS`] of speech: shorter ones may be
/// stray segments, never shown).
#[derive(Default)]
struct Voices {
    turns: std::collections::VecDeque<SpeakerTurn>,
    people: Vec<usize>,
}

/// Turns kept for the Director's "Who is speaking" (it shows the last 2 minutes).
const TURNS_KEPT_S: f64 = 180.0;

thread_local! {
    static VOICES: std::cell::RefCell<Voices> = std::cell::RefCell::new(Voices::default());
}

/// Takes a piece's turns and its voices' speech (ms) into the session; the person who spoke most of the piece (1, 2…),
/// when that voice is surely one.
fn heard_voices(turns: &[SpeakerTurn], heard_ms: &[u32]) -> Option<usize> {
    VOICES.with(|v| {
        let mut v = v.borrow_mut();
        for (k, ms) in heard_ms.iter().enumerate() {
            if *ms >= crate::speakers::ESTABLISHED_MS && !v.people.contains(&k) {
                v.people.push(k);
            }
        }
        v.turns.extend(turns.iter().copied());
        let newest = v.turns.back().map_or(0.0, |t| t.to_s);
        while v.turns.front().is_some_and(|t| t.to_s < newest - TURNS_KEPT_S) {
            v.turns.pop_front();
        }
        let mut most: Option<(usize, f64)> = None;
        for t in turns {
            let said: f64 = turns.iter().filter(|o| o.speaker == t.speaker).map(|o| o.to_s - o.from_s).sum();
            if most.is_none_or(|(_, m)| said > m) {
                most = Some((t.speaker, said));
            }
        }
        most.and_then(|(k, _)| v.people.iter().position(|p| *p == k)).map(|n| n + 1)
    })
}

/// "Person 1".
pub fn person(n: usize) -> String {
    trf("Person {n}", &[("n", n.to_string())])
}

/// Who spoke in the last `window_s` seconds (to now, CLOCK_MONOTONIC): each person shown (1, 2…, in the order they
/// became surely a voice) and their turns as seconds before now (from, to).
pub fn speakers_now(window_s: f64) -> Vec<(usize, Vec<(f64, f64)>)> {
    let now = cast_core::clock::monotonic_ns() as f64 / 1e9;
    VOICES.with(|v| {
        let v = v.borrow();
        v.people
            .iter()
            .enumerate()
            .map(|(n, k)| {
                let turns = v.turns.iter().filter(|t| t.speaker == *k && t.to_s > now - window_s).map(|t| (now - t.from_s, now - t.to_s)).collect();
                (n + 1, turns)
            })
            .collect()
    })
}

/// The captions hear the microphone only while the Studio's switch has it on (the Audio page's M is the same switch): now,
/// and from each change of it.
fn follow_mic(mic: &gtk::Switch) {
    set_muted(Mute::Studio, !mic.is_active());
    mic.connect_active_notify(|m| set_muted(Mute::Studio, !m.is_active()));
}

/// What a style's card says of it.
fn style_tip(style: crate::scenes::CaptionStyle) -> &'static str {
    use crate::scenes::CaptionStyle;
    match style {
        CaptionStyle::Band => tr("White on a dark band, at the bottom"),
        CaptionStyle::Outline => tr("White with a dark outline, nothing behind"),
        CaptionStyle::WordByWord => tr(
            "Each word appears as it is said, the newest one marked: the voice model gives no word times, so the words are spread over the speech heard, by syllables",
        ),
        CaptionStyle::Top => tr("On the dark band at the top (the live's captions track at the top too)"),
    }
}

/// The page's picture of the captions in `style`: `line` as the video shows it (word by word: the words said so far,
/// the newest one marked), or the sample while nothing is said; at the bottom or the top, on the band or outlined.
fn show_on_picture(caption: &gtk::Label, style: crate::scenes::CaptionStyle, line: Option<&str>) {
    use crate::scenes::CaptionStyle;
    use gtk::prelude::*;
    let top = style == CaptionStyle::Top;
    caption.set_valign(if top { gtk::Align::Start } else { gtk::Align::End });
    caption.set_margin_top(if top { 24 } else { 0 });
    caption.set_margin_bottom(if top { 0 } else { 24 });
    if style == CaptionStyle::Outline {
        caption.remove_css_class("plan-caption");
        caption.add_css_class("cap-outline");
    } else {
        caption.remove_css_class("cap-outline");
        caption.add_css_class("plan-caption");
    }
    match (style, line) {
        (CaptionStyle::WordByWord, Some(l)) => {
            let (before, last) = l.rsplit_once(' ').map_or(("", l), |(a, b)| (a, b));
            let esc = |t: &str| gtk::glib::markup_escape_text(t).to_string();
            let gap = if before.is_empty() { "" } else { " " };
            caption.set_markup(&format!("{}{gap}<span background=\"#A5A1E2\" foreground=\"#1C1D24\">{}</span>", esc(before), esc(last)));
        }
        (_, Some(l)) => caption.set_text(l),
        (_, None) if EAR.closed_by(Mute::Recording) => {
            caption.set_text(tr("The microphone is muted in the recording: nothing is captioned until it is back."));
        }
        (_, None) => caption.set_text(tr("…the captions appear here, over the picture.")),
    }
}

/// The page (design "Legendas ao vivo"): on, it listens (the microphone only while on, and while `mic`, the Studio's
/// switch, has it on), shows and writes.
/// A style card's width as drawn (four in a row at the design's width).
const STYLE_CARD_W: i32 = 200;
/// The narrowest window with the page's three columns side by side (the picture's keeps two styles a line).
const THREE_COLUMNS: i32 = 1500;
/// The narrowest window with the picture and the delay side by side (the settings under them).
const TWO_COLUMNS: i32 = 1000;

pub fn page(mic: &gtk::Switch) -> gtk::Box {
    use gtk::glib;
    use gtk::prelude::*;
    use std::cell::{Cell, RefCell};
    use std::rc::Rc;

    use crate::scenes::CaptionStyle;
    use crate::ui::widgets::{hbox, icon, label, line_height, spacer, vbox};

    follow_mic(mic);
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
        .name("cap-on")
        .build();
    on.connect_active_notify({
        let on_l = on_l.clone();
        move |sw| on_l.set_label(if sw.is_active() { tr("Captions are on") } else { tr("Captions are off") })
    });
    // set while the page itself moves a control (starting failed, a translation this kalango-agente does not have): the
    // person's choice stays kept as they gave it
    let quiet = Rc::new(Cell::new(false));
    // the person's word, kept as given even when starting then fails ("state-set" comes once per change, as it is made:
    // a change made inside "notify" restarts that signal's handlers, after the page's own flag is down again)
    on.connect_state_set({
        let quiet = quiet.clone();
        move |_, state| {
            if !quiet.get() {
                keep_choice(|c| c.on = state);
            }
            glib::Propagation::Proceed
        }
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
    // the four styles of the design: the one picked goes on every captions layer of the scenes of the profile in use (and
    // turns burning in on when there is none yet), on the page's picture, and, at the top, on the live's captions track
    // as many per line as fit (four as drawn, at the design's width; fewer, on more lines, in a narrower window: the
    // row never holds the window wide)
    let styles = crate::ui::widgets::flow(STYLE_CARD_W, 12);
    styles.set_widget_name("cap-styles");
    styles.set_margin_top(8);
    let mut style_cards: Vec<(CaptionStyle, gtk::Box, gtk::Button)> = Vec::new();
    for st in CaptionStyle::ALL {
        let card = vbox(10);
        card.add_css_class("cap-style");
        card.set_size_request(STYLE_CARD_W, 110);
        let sample = vbox(0);
        sample.add_css_class("cap-sample");
        sample.set_size_request(180, 60);
        let words = hbox(4);
        words.set_halign(gtk::Align::Center);
        words.set_valign(if st == CaptionStyle::Top { gtk::Align::Start } else { gtk::Align::End });
        words.set_margin_top(6);
        words.set_margin_bottom(8);
        words.set_vexpand(true);
        match st {
            CaptionStyle::WordByWord => {
                for (k, w) in ["e o", "borrow", "checker"].into_iter().enumerate() {
                    words.append(&label(w, &["t10", "semibold", if k == 1 { "cap-word-on" } else { "cap-word" }]));
                }
            }
            _ => words
                .append(&label("e o borrow checker…", &["t10", "semibold", if st == CaptionStyle::Outline { "cap-outline" } else { "cap-band" }])),
        }
        sample.append(&words);
        sample.set_vexpand(false);
        card.set_vexpand(false);
        card.append(&sample);
        let n = label(tr(st.title()), &["t12", "medium"]);
        line_height(&n, 15);
        card.append(&n);
        let b = gtk::Button::builder().child(&card).css_classes(["cap-style-btn"]).tooltip_text(style_tip(st)).build();
        b.set_widget_name(match st {
            CaptionStyle::Band => "cap-style-band",
            CaptionStyle::Outline => "cap-style-outline",
            CaptionStyle::WordByWord => "cap-style-word",
            CaptionStyle::Top => "cap-style-top",
        });
        b.update_property(&[gtk::accessible::Property::Label(tr(st.title()))]);
        crate::ui::widgets::flow_add(&styles, &b, STYLE_CARD_W);
        style_cards.push((st, card, b));
    }
    styles.set_vexpand(false);
    left.append(&styles);
    // the page's picture follows the style (picked here, or in the scene editor) and what the captions show (a line, each
    // word, the line gone)
    let refresh_style: Rc<dyn Fn()> = {
        let caption = caption.downgrade();
        Rc::new(move || {
            let now = crate::caption_layer::style();
            if let Some(c) = caption.upgrade() {
                show_on_picture(&c, now, crate::caption_layer::line_for(now).as_deref());
            }
        })
    };
    refresh_style();
    crate::caption_layer::on_style({
        let r = refresh_style.clone();
        move || r()
    });
    crate::caption_layer::on_shown({
        let r = refresh_style.clone();
        move || r()
    });
    body.append(&left);

    // the delay (the voice model's time per piece, on the design's scale) and the tracks
    let middle = vbox(16);
    middle.set_size_request(424, -1);
    middle.set_hexpand(false);
    let dp = vbox(0);
    dp.add_css_class("perf-panel");
    dp.set_widget_name("cap-delay-panel");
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
    // the spoken language's track (on screen), then one per translation (a track only)
    let tracks = vbox(18);
    tracks.set_margin_top(12);
    let (spoken_row, track_name, track_last) = track_row("", tr("On screen"));
    tracks.append(&spoken_row);
    tp.append(&tracks);
    let translated: Rc<RefCell<Vec<(String, gtk::Box, gtk::Label)>>> = Rc::default();
    let tnote = crate::planned::wrap(
        tr("Pick a language under “Translate also into” for a track in it: a .vtt for each, next to the recording."),
        &["t11", "dim"],
    );
    tnote.set_margin_top(18);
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
    right.append(&side_title(tr("Spoken language"), 0));
    let spoken = crate::ui::widgets::wrapping(
        tr("The language people speak: the captions are written in it. Another one makes the model translate, and many captions are dropped."),
        &["t11", "muted"],
    );
    spoken.set_margin_top(4);
    right.append(&spoken);
    let seg = hbox(2);
    seg.add_css_class("approve-seg");
    seg.add_css_class("seg30");
    seg.set_halign(gtk::Align::Start);
    seg.set_margin_top(7);
    // the language spoken: the worker reads it at each piece (a change counts from the next one, marked: L08)
    let language: std::sync::Arc<std::sync::Mutex<String>> = std::sync::Arc::new(std::sync::Mutex::new(String::from("pt")));
    let lock = |l: &std::sync::Mutex<String>| l.lock().unwrap_or_else(std::sync::PoisonError::into_inner).clone();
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
            *language.lock().unwrap_or_else(std::sync::PoisonError::into_inner) = me.widget_name().to_string();
            track_name.set_label(&speech_name(me.widget_name().as_str()));
            for x in &all {
                x.remove_css_class("on");
            }
            me.add_css_class("on");
        });
    }
    right.append(&seg);
    // Spanish only with a kalango-agente that asks the voice model for it (an older one asked for English): until it
    // says so the button is off, and when it does not the page says why
    if let Some(es) = lang_btns.iter().find(|b| b.widget_name() == "es") {
        let why = tr("This kalango-agente does not transcribe in Spanish: update it.");
        es.set_sensitive(false);
        es.set_tooltip_text(Some(why));
        let es_note = crate::ui::widgets::wrapping(why, &["t11", "muted"]);
        es_note.set_visible(false);
        right.append(&es_note);
        let (es, note) = (es.downgrade(), es_note.downgrade());
        let (picked, buttons) = (std::sync::Arc::downgrade(&language), lang_btns.iter().map(|b| b.downgrade()).collect::<Vec<_>>());
        glib::spawn_future_local(async move {
            // looked at again every 20 s, on or off: a kalango-agente installed, updated or swapped meanwhile (asked again
            // only when its file changed: [`agent_captions`] keeps what a file said), or one whose `capacidades` did not
            // answer at first (asked again when its wait is over)
            loop {
                let (tx, rx) = async_channel::bounded(1);
                std::thread::spawn(move || {
                    let _ = tx.send_blocking(transcriber().is_some_and(|bin| transcribes_in(&bin, "es")));
                });
                let yes = rx.recv().await == Ok(true);
                let (Some(es), Some(note)) = (es.upgrade(), note.upgrade()) else { return };
                es.set_sensitive(yes);
                es.set_tooltip_text((!yes).then_some(tr("This kalango-agente does not transcribe in Spanish: update it.")));
                note.set_visible(!yes);
                // Spanish picked and gone: back to Portuguese (never captions asked in a language it does not write)
                if let Some(picked) = picked.upgrade().filter(|p| !yes && lock(p) == "es") {
                    *picked.lock().unwrap_or_else(std::sync::PoisonError::into_inner) = String::from("pt");
                    let now = lock(&picked);
                    for b in buttons.iter().filter_map(|b| b.upgrade()) {
                        if b.widget_name() == now.as_str() {
                            b.add_css_class("on");
                        } else {
                            b.remove_css_class("on");
                        }
                    }
                }
                drop((es, note));
                glib::timeout_future_seconds(SPANISH_LOOK_EVERY_S).await;
            }
        });
    }
    let tr_l = label(tr("Translate also into"), &["t11", "muted"]);
    line_height(&tr_l, 13);
    tr_l.set_margin_top(12);
    right.append(&tr_l);
    let tr_chips = hbox(6);
    tr_chips.set_margin_top(5);
    // the languages picked: the translator reads them at each caption (a change counts from the next one)
    let targets: std::sync::Arc<std::sync::Mutex<Vec<String>>> = std::sync::Arc::default();
    let mut chips: Vec<gtk::ToggleButton> = Vec::new();
    for (code, name) in TRANSLATION_LANGUAGES {
        let b = gtk::ToggleButton::builder().label(name).css_classes(["cap-chip"]).build();
        b.set_widget_name(code);
        // German and Italian come from "+"; the spoken language never
        b.set_visible(matches!(code, "en" | "es" | "fr"));
        tr_chips.append(&b);
        chips.push(b);
    }
    let more_box = vbox(6);
    let mut more_checks: Vec<gtk::CheckButton> = Vec::new();
    for (code, name) in TRANSLATION_LANGUAGES.into_iter().filter(|(c, _)| matches!(*c, "de" | "it")) {
        let c = gtk::CheckButton::builder().label(name).build();
        c.set_widget_name(code);
        more_checks.push(c.clone());
        let chip = chips.iter().find(|b| b.widget_name() == code).cloned();
        c.connect_toggled(move |c| {
            if let Some(chip) = &chip {
                chip.set_visible(c.is_active());
                chip.set_active(c.is_active());
            }
        });
        more_box.append(&c);
    }
    more_box.set_margin_top(8);
    more_box.set_margin_bottom(8);
    more_box.set_margin_start(8);
    more_box.set_margin_end(8);
    // (from the chip's left edge to the right: the chip wraps to the page's left on narrow windows)
    let more_pop = gtk::Popover::builder().halign(gtk::Align::Start).build();
    more_pop.set_child(Some(&more_box));
    // (a label of its own: the button's own label comes with an arrow the design does not have)
    let more = gtk::MenuButton::builder().child(&label("+", &[])).css_classes(["cap-chip"]).popover(&more_pop).build();
    more.set_tooltip_text(Some(tr("More languages")));
    tr_chips.append(&more);
    right.append(&tr_chips);
    // the spoken language is never a translation's: its chip goes while it is spoken, the others come back. A chip picked
    // stays picked (F18: it was turned off, its track stopped, and the person's choice was lost): its track goes on with
    // the captions as said, and is a translation again once another language is spoken
    for b in &lang_btns {
        let chips = chips.clone();
        b.connect_clicked(move |me| {
            let spoken = me.widget_name();
            for c in &chips {
                let code = c.widget_name();
                if code == spoken {
                    c.set_visible(false);
                } else if matches!(code.as_str(), "pt" | "en" | "es" | "fr") {
                    c.set_visible(true);
                }
            }
            set_status(|s| s.language = spoken.to_string());
        });
    }
    let tr_note = crate::ui::widgets::wrapping(tr("This kalango-agente does not translate captions: update it."), &["t11", "muted"]);
    tr_note.set_visible(false);
    right.append(&tr_note);
    // the language of the recording's main track (`a.vtt`), while one is kept: it keeps a row of its own when another
    // language is spoken (its captions reach it translated)
    let main_lang: Rc<RefCell<Option<String>>> = Rc::default();
    // a chip turned on or off: the languages the translator reads, and a track for each
    let set_targets: Rc<dyn Fn()> = {
        let (chips, targets, tracks, translated, tnote) = (chips.clone(), targets.clone(), tracks.clone(), translated.clone(), tnote.clone());
        let (spoken, main_lang) = (language.clone(), main_lang.clone());
        Rc::new(move || {
            // a language picked and then spoken keeps its track (its chip is hidden while it is the one spoken): from then
            // on it gets the captions as said (L08)
            let spoken = spoken.lock().unwrap_or_else(std::sync::PoisonError::into_inner).clone();
            let now: Vec<String> = chips
                .iter()
                .filter(|b| b.is_active() && b.is_sensitive() && (b.is_visible() || b.widget_name() == spoken.as_str()))
                .map(|b| b.widget_name().to_string())
                .collect();
            // a row for each track but the spoken one (its captions are the first row's): the languages picked, and the
            // main track's while another is spoken
            let mut shown: Vec<String> = main_lang.borrow().iter().filter(|m| !now.contains(m)).cloned().chain(now.iter().cloned()).collect();
            shown.retain(|l| *l != spoken);
            let mut rows = translated.borrow_mut();
            rows.retain(|(l, row, _)| {
                let keep = shown.contains(l);
                if !keep {
                    tracks.remove(row);
                }
                keep
            });
            for l in &shown {
                if !rows.iter().any(|(r, _, _)| r == l) {
                    let name = TRANSLATION_LANGUAGES.iter().find(|(c, _)| c == l).map_or(l.as_str(), |(_, n)| n);
                    let (row, _, last) = track_row(name, tr("Track only"));
                    tracks.append(&row);
                    rows.push((l.clone(), row, last));
                }
            }
            tnote.set_visible(shown.is_empty());
            // (the last translation of a track no longer made is not this moment's: the Director's panel lets it go)
            set_status(|s| {
                s.translations = shown.clone();
                if s.last_translation.as_ref().is_some_and(|(l, _)| !shown.contains(l)) {
                    s.last_translation = None;
                }
            });
            *targets.lock().unwrap_or_else(std::sync::PoisonError::into_inner) = now;
        })
    };
    // the language spoken changed: the rows again (the one spoken is the first row's)
    for b in &lang_btns {
        let f = set_targets.clone();
        b.connect_clicked(move |_| f());
    }
    for b in &chips {
        let (on_toggle, on_visible) = (set_targets.clone(), set_targets.clone());
        b.connect_toggled(move |_| on_toggle());
        b.connect_visible_notify(move |_| on_visible());
    }
    // the kalango-agente translates, or the chips are off and the page says why (looked at again every 20 s)
    {
        let (chips, more, note) = (chips.iter().map(|b| b.downgrade()).collect::<Vec<_>>(), more.downgrade(), tr_note.downgrade());
        let quiet = quiet.clone();
        glib::spawn_future_local(async move {
            loop {
                let (tx, rx) = async_channel::bounded(1);
                std::thread::spawn(move || {
                    let _ = tx.send_blocking(transcriber().map(|bin| translates_into(&bin)).unwrap_or_default());
                });
                let langs: Vec<String> = rx.recv().await.unwrap_or_default();
                let (Some(more), Some(note)) = (more.upgrade(), note.upgrade()) else { return };
                for b in chips.iter().filter_map(|b| b.upgrade()) {
                    let yes = langs.iter().any(|l| *l == b.widget_name().as_str());
                    if !yes {
                        quiet.set(true);
                        b.set_active(false);
                        quiet.set(false);
                    }
                    b.set_sensitive(yes);
                }
                more.set_sensitive(!langs.is_empty());
                note.set_visible(langs.is_empty());
                drop((more, note));
                glib::timeout_future_seconds(SPANISH_LOOK_EVERY_S).await;
            }
        });
    }
    right.append(&side_title(tr("Output"), 20));
    // a choice as drawn: the box, its text and the line under it, 46 px apart
    let first_output = Cell::new(true);
    let output = |text: &str, sub: &str, active: bool| {
        let c = gtk::CheckButton::builder().active(active).css_classes(["route-box"]).build();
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
        right.append(&r);
        c
    };
    // burning in is a captions layer in each scene of the profile in use (where the scene editor puts it)
    let burn = output(tr("Burn into the video"), tr("A Live captions layer in every scene · also in the clips"), false);
    burn.set_widget_name("cap-burn");
    // each caption also in the live's video, as closed captions the audience turns on (CEA-608 in the H.264)
    let live_check = output(tr("Separate track on the live"), tr("CEA-608/708 · the audience turns it on and off"), true);
    if let Some(row) = live_check.parent() {
        row.set_tooltip_text(Some(tr(
            "While the live is on, each caption also goes in its video as closed captions (CEA-608, in the language spoken), which the platform and the audience turn on and off",
        )));
    }
    let vtt_check = output(tr(".vtt file with the recording"), tr("One per language · goes to the editor with it"), true);
    // the size of the text burned in and its margin from the edge it sits on, in every scene
    right.append(&side_title(tr("Size and position"), 20));
    let slider = |k: usize, t: &str, range: &std::ops::RangeInclusive<u32>, name: &str| {
        let r = hbox(0);
        r.set_margin_top(if k == 0 { 11 } else { 3 });
        let l = label(t, &["t11", "muted"]);
        l.set_size_request(74, -1);
        r.append(&l);
        let sc = gtk::Scale::with_range(gtk::Orientation::Horizontal, f64::from(*range.start()), f64::from(*range.end()), 1.0);
        sc.set_hexpand(true);
        sc.set_draw_value(false);
        sc.set_widget_name(name);
        sc.update_property(&[gtk::accessible::Property::Label(t)]);
        r.append(&sc);
        let v = label("", &["t11", "muted", "tnum"]);
        v.set_size_request(44, -1);
        v.set_xalign(1.0);
        r.append(&v);
        right.append(&r);
        (sc, v)
    };
    let (size_sc, size_v) = slider(0, tr("Size"), &crate::scenes::CAPTION_SIZES, "cap-size");
    let (margin_sc, margin_v) = slider(1, tr("Margin"), &crate::caption_layer::MARGINS, "cap-margin");
    // what the controls above change, and when they cannot (said on the page)
    let look_note = crate::ui::widgets::wrapping("", &["t11", "muted"]);
    look_note.set_margin_top(6);
    look_note.connect_label_notify(|l| l.set_visible(!l.label().is_empty()));
    look_note.set_visible(false);
    right.append(&look_note);
    right.append(&side_title(tr("Live transcription"), 24));
    let history = vbox(8);
    history.add_css_class("cap-history");
    let scroll = gtk::ScrolledWindow::builder().hscrollbar_policy(gtk::PolicyType::Never).child(&history).css_classes(["cap-history-box"]).build();
    scroll.set_size_request(-1, 170);
    scroll.set_vexpand(true);
    scroll.set_margin_top(7);
    right.append(&scroll);
    let note = label(if transcriber().is_some() { tr("Off: the microphone is not read.") } else { unavailable() }, &["t11", "dim"]);
    note.set_wrap(true);
    note.set_max_width_chars(1);
    note.set_hexpand(true);
    note.set_margin_top(8);
    right.append(&note);
    // why nothing comes while the Studio's microphone is off
    let mic_note = crate::ui::widgets::wrapping(tr("The microphone is off in the Studio: nothing said becomes a caption."), &["t11", "muted"]);
    mic.bind_property("active", &mic_note, "visible").sync_create().invert_boolean().build();
    right.append(&mic_note);
    main.append(&right);
    root.append(&main);
    // the columns side by side only where the picture keeps room for two styles a line (the design's 1920 px: three
    // columns, four styles a line); narrower, the settings go under the rest, then the delay and the tracks under the
    // picture: the page never asks for more than the window (it used to stay three columns down to 1300 px, the
    // styles in a row holding it 1300 px wide)
    crate::ui::widgets::reflow(&main, THREE_COLUMNS, vec![(right.clone().upcast(), 420)]);
    crate::ui::widgets::reflow(&body, TWO_COLUMNS, vec![(middle.clone().upcast(), 424)]);
    burned_in(&root, &style_cards, &burn, (&size_sc, &size_v), (&margin_sc, &margin_v), &look_note);
    {
        // the microphone muted: what is on screen goes, and the page says why nothing comes
        let (refresh, last) = (refresh_style.clone(), track_last.clone());
        MUTE_WATCHERS.with(|w| {
            w.borrow_mut().push(Rc::new(move || {
                refresh();
                if EAR.closed() {
                    last.set_label("—");
                }
            }));
        });
    }

    // the listening: the capture (microphone) and the worker that transcribes; a new start makes the old one's
    // results stale (generation)
    let capture: Rc<RefCell<Option<cast_capture::audio::AudioCapture>>> = Rc::new(RefCell::new(None));
    let generation = Rc::new(Cell::new(0u64));
    {
        let (capture, generation, quiet) = (capture.clone(), generation.clone(), quiet.clone());
        let (delay, note, history, language, vtt_check, live_check) =
            (delay.clone(), note.clone(), history.clone(), language.clone(), vtt_check.clone(), live_check.clone());
        let (targets, translated, dnote) = (targets.clone(), translated.clone(), dnote.clone());
        let (main_lang, set_targets) = (main_lang.clone(), set_targets.clone());
        on.connect_active_notify(move |sw| {
            if let Some(c) = capture.borrow_mut().take() {
                c.stop();
            }
            generation.set(generation.get() + 1);
            ON.with(|o| o.set(sw.is_active()));
            set_status(|s| s.on = sw.is_active());
            // a new session: new voices
            VOICES.with(|v| *v.borrow_mut() = Voices::default());
            crate::caption_layer::set_on(sw.is_active());
            if !sw.is_active() {
                note.set_label(tr("Off: the microphone is not read."));
                return;
            }
            let Some(bin) = transcriber() else {
                note.set_label(unavailable());
                off_quietly(sw, &quiet);
                return;
            };
            // the speech detector, before the microphone (it loads in tens of milliseconds)
            let mut gate = match Gate::new() {
                Ok(g) => g,
                Err(e) => {
                    note.set_label(&trf("The speech detection could not start: {why}", &[("why", cast_core::text::escape_unsafe(&e))]));
                    off_quietly(sw, &quiet);
                    return;
                }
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
                    off_quietly(sw, &quiet);
                    return;
                }
            }
            note.set_label(tr("Listening: each 4 s of speech becomes a caption (on screen and in the video sooner, as the model keeps up)."));
            let (heard_tx, heard_rx) = async_channel::unbounded::<Heard>();
            let (spoken, write_vtt_on) = (language.clone(), vtt_check.is_active());
            // the translator: each piece's caption into the languages picked, on a thread of its own (a translation
            // never delays the next caption); at most TRANSLATIONS_WAITING wait, and a caption behind them gets none
            let (job_tx, job_rx) = async_channel::bounded::<TranslateJob>(TRANSLATIONS_WAITING);
            let (done_tx, done_rx) = async_channel::unbounded::<TranslationDone>();
            {
                let bin = bin.clone();
                std::thread::spawn(move || {
                    while let Ok(job) = job_rx.recv_blocking() {
                        if done_tx.send_blocking(translate_job(&bin, job, write_vtt_on)).is_err() {
                            return;
                        }
                    }
                });
            }
            let targets = targets.clone();
            std::thread::spawn(move || {
                let (mut rest, mut switching) = (Rest::default(), Switching::default());
                // the voices of this session, told apart from what the gate heard (never from an early look: the pieces
                // follow each other, the looks overlap them)
                let mut speakers = crate::speakers::Speakers::new();
                let mut last_lang = String::new();
                while let Ok(mut window) = piece_rx.recv_blocking() {
                    // the language spoken now (a change: the switching seen so far was of the other one)
                    let lang = spoken.lock().unwrap_or_else(std::sync::PoisonError::into_inner).clone();
                    if lang != last_lang {
                        switching = Switching::default();
                        last_lang = lang.clone();
                    }
                    // an early look with something behind it (a piece, or a newer look) gives way: a piece never waits
                    // for a look, and the newest look wins
                    while matches!(window, Window::Early(..)) {
                        let Ok(next) = piece_rx.try_recv() else { break };
                        if let Window::Early(stale, _) = std::mem::replace(&mut window, next) {
                            let _ = back_tx.try_send(stale);
                        }
                    }
                    let (piece, start_ns) = match window {
                        Window::Piece(p, s) => (p, s),
                        // an early look: what was just said goes on screen sooner (never while resting, nor when the
                        // model is not quick any more); only speech the gate hears, and only what would stand as a
                        // piece's caption (the same rules: never a made-up or unsure answer)
                        Window::Early(look, start_ns) => {
                            if !rest.resting() && early_every() > 0 {
                                // (cut to the recording as a piece is: what was said in a pause, muted or before it never shows)
                                let cut = to_hear(&look, start_ns, recording_now());
                                if let Some((part, kept)) = cut {
                                    let hearing = gate.hear(part);
                                    if hearing.is_speech() {
                                        let said = caption_of(part, hearing, &lang, |p| transcribe(&bin, p, &lang));
                                        if let Ok((Some(text), took, _)) = said.map(|(t, took, x)| (t.filter(|t| says_something(t)), took, x)) {
                                            let air = kept.as_ref().and_then(|k| airable(recording_now().as_ref(), k));
                                            let h = Heard { early: true, text: Some(text), took, speech_ms: hearing.voice_ms, air, ..Heard::default() };
                                            if heard_tx.send_blocking(h).is_err() {
                                                return;
                                            }
                                        }
                                    }
                                }
                            }
                            let _ = back_tx.try_send(look);
                            continue;
                        }
                    };
                    // the part inside the recording (all of it when there is none), and only what is heard in it
                    // (nothing of it when the one running did not hear it: paused, muted, said before it)
                    let cut = to_hear(&piece, start_ns, recording_now());
                    let Some((part, kept)) = cut else {
                        let _ = back_tx.try_send(piece);
                        continue;
                    };
                    let hearing = gate.hear(part);
                    let turns = if hearing.is_speech() {
                        let (mono, probabilities) = gate.heard_now();
                        // where the part starts (CLOCK_MONOTONIC s): the piece's start and the part's place in it
                        let offset = (part.as_ptr() as usize).saturating_sub(piece.as_ptr() as usize) / std::mem::size_of::<f32>();
                        let at_s = start_ns.map_or_else(
                            || (cast_core::clock::monotonic_ns().saturating_sub(length_ns(part.len()))) as f64 / 1e9,
                            |s| (s + length_ns(offset)) as f64 / 1e9,
                        );
                        speakers
                            .hear(mono, probabilities)
                            .into_iter()
                            .map(|t| SpeakerTurn { speaker: t.speaker, from_s: at_s + f64::from(t.start_ms) / 1e3, to_s: at_s + f64::from(t.end_ms) / 1e3 })
                            .collect()
                    } else {
                        Vec::new()
                    };
                    if !goes_to_model(hearing, &mut rest) {
                        let _ = back_tx.try_send(piece);
                        continue;
                    }
                    let heard = process_piece(part, hearing, kept, &lang, |p| transcribe(&bin, p, &lang), write_vtt_on);
                    let _ = back_tx.try_send(piece);
                    let Some(mut heard) = heard else { continue };
                    heard.turns = turns;
                    heard.voices = std::array::from_fn(|k| speakers.heard_ms(k));
                    heard.switching = switching.see(heard.answered_in, &lang);
                    // whether it may go out, asked now (the model took its time: the recording may be paused since)
                    heard.air = heard.kept.as_ref().filter(|_| heard.text.is_some()).and_then(|k| airable(recording_now().as_ref(), k));
                    rest.heard(&heard);
                    // its translations, when languages are picked (never an early look's: only a piece's caption)
                    let to = targets.lock().unwrap_or_else(std::sync::PoisonError::into_inner).clone();
                    if let Some(job) = to_translate(&heard, to, &lang) {
                        heard.translation_skipped = job_tx.try_send(job).is_err();
                    }
                    if heard_tx.send_blocking(heard).is_err() {
                        return;
                    }
                }
            });
            let (gen_now, generation) = (generation.get(), generation.clone());
            // the translations as they come: the tracks' last lines, the delay, the Director
            {
                let (generation, translated, dnote, note) = (generation.clone(), translated.clone(), dnote.clone(), note.clone());
                glib::spawn_future_local(async move {
                    while let Ok(t) = done_rx.recv().await {
                        if generation.get() != gen_now {
                            return;
                        }
                        if let Some(why) = t.error.as_ref().or(t.unsaved.as_ref()) {
                            note.set_label(&cast_core::text::escape_unsafe(why));
                        }
                        for (l, text) in &t.texts {
                            if let Some((_, _, last)) = translated.borrow().iter().find(|(c, _, _)| c == l) {
                                last.set_label(text);
                            }
                        }
                        let ms = t.took.as_millis() as u64;
                        set_status(|s| {
                            s.translate_ms = Some(ms);
                            if let Some((l, text)) = t.texts.first() {
                                s.last_translation = Some((l.clone(), text.clone()));
                            }
                        });
                        dnote.set_label(&delay_note());
                    }
                });
            }
            let (delay, note, history, live_check) = (delay.clone(), note.clone(), history.clone(), live_check.clone());
            let (delay_big, marker, scale, track_last, dnote) = (delay_big.clone(), marker.clone(), scale.clone(), track_last.clone(), dnote.clone());
            let (main_lang, set_targets) = (main_lang.clone(), set_targets.clone());
            glib::spawn_future_local(async move {
                // the language of the last line shown (a change: a line says so)
                let mut shown_in = String::new();
                while let Ok(h) = heard_rx.recv().await {
                    if generation.get() != gen_now {
                        return;
                    }
                    // the recording's main track (a new recording, or none): its row
                    if !h.early && h.error.is_none() && *main_lang.borrow() != h.main_language {
                        main_lang.replace(h.main_language.clone());
                        set_targets();
                    }
                    // answered just as the microphone was muted: not shown, not told, not put in the video
                    if EAR.closed() {
                        continue;
                    }
                    if let Some(e) = h.error {
                        note.set_label(&trf("The voice model did not answer: {why}", &[("why", cast_core::text::escape_unsafe(&e))]));
                        continue;
                    }
                    match &h.unsaved {
                        Some(why) => note.set_label(&cast_core::text::escape_unsafe(why)),
                        None if h.translation_skipped => note.set_label(tr(
                            "The translations are behind the speech: this caption has none (fewer languages keep up better).",
                        )),
                        None if h.switching => note.set_label(tr(
                            "The voice model keeps switching between languages: check that the spoken language below is the one people speak (in another one, many captions are dropped).",
                        )),
                        None => note.set_label(tr(
                            "Listening: each 4 s of speech becomes a caption (on screen and in the video sooner, as the model keeps up).",
                        )),
                    }
                    // the voice model's time, as the design shows it (0 … 1,25 s; the marker on its place)
                    let ms = h.took.as_millis();
                    LAST_TOOK_MS.store(ms as u64, std::sync::atomic::Ordering::Relaxed);
                    set_status(|s| s.took_ms = Some(ms as u64));
                    dnote.set_label(&delay_note());
                    delay.set_label(&format!("{ms} ms"));
                    delay_big.set_label(&format!("{ms} ms"));
                    delay_big.set_tooltip_text(Some(&delay_text(h.took)));
                    let frac = (h.took.as_secs_f64() / 1.25).clamp(0.0, 1.0);
                    marker.set_margin_start(((f64::from(scale.width()) - 2.0) * frac).round() as i32);
                    marker.set_visible(true);
                    publish(&h, live_check.is_active());
                    // an early look only puts what was just said on screen and in the video sooner
                    if h.early {
                        continue;
                    }
                    if let Some(t) = h.text.filter(|t| says_something(t)) {
                        if !shown_in.is_empty() && h.language != shown_in {
                            let said = trf("Spoken language from here: {language}", &[("language", language_name(&h.language).to_string())]);
                            let mark = label(&said, &["t11", "dim"]);
                            mark.set_xalign(0.0);
                            history.prepend(&mark);
                        }
                        shown_in = h.language.clone();
                        track_last.set_label(&t);
                        // as drawn: "01:12:31 · Pessoa 1" over the line (the voice that spoke most of it)
                        let who = heard_voices(&h.turns, &h.voices);
                        let row = vbox(2);
                        let clock = glib::DateTime::now_local().ok().and_then(|d| d.format("%H:%M:%S").ok()).map(|s| s.to_string()).unwrap_or_default();
                        let head = match who {
                            Some(n) => format!("{clock} · {}", person(n)),
                            None => clock,
                        };
                        row.append(&label(&head, &["t11", "mono", "dim"]));
                        let line = label(&t, &["t12", "text2"]);
                        line.set_wrap(true);
                        line.set_max_width_chars(1);
                        line.set_hexpand(true);
                        line.set_xalign(0.0);
                        row.append(&line);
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
    // the choices kept in Ajustes come back as the person left them, and each change of theirs is kept (a language or a
    // translation this kalango-agente does not have stays theirs: off here, back once it has it). Captions left on come
    // on again alone only with an «Always» permission for the microphone ([`grants_known`])
    {
        let kept = crate::settings::prefs().captions;
        vtt_check.set_active(kept.vtt);
        live_check.set_active(kept.live_track);
        if let Some(b) = lang_btns.iter().find(|b| b.widget_name() == kept.language.as_str()) {
            b.emit_clicked();
        }
        for code in &kept.translations {
            match more_checks.iter().find(|c| c.widget_name() == code.as_str()) {
                Some(c) => c.set_active(true),
                None => {
                    if let Some(chip) = chips.iter().find(|b| b.widget_name() == code.as_str()) {
                        chip.set_active(true);
                    }
                }
            }
        }
        for b in &lang_btns {
            b.connect_clicked(|me| keep_choice(|c| c.language = me.widget_name().to_string()));
        }
        for b in &chips {
            let (all, quiet) = (chips.clone(), quiet.clone());
            b.connect_toggled(move |_| {
                if !quiet.get() {
                    let now = all.iter().filter(|b| b.is_active()).map(|b| b.widget_name().to_string()).collect();
                    keep_choice(|c| c.translations = now);
                }
            });
        }
        vtt_check.connect_toggled(|c| keep_choice(|p| p.vtt = c.is_active()));
        live_check.connect_toggled(|c| keep_choice(|p| p.live_track = c.is_active()));
        let restore: Option<Restore> = kept.on.then(|| {
            let (on, note) = (on.downgrade(), note.downgrade());
            Rc::new(move |alone: bool| {
                let (Some(on), Some(note)) = (on.upgrade(), note.upgrade()) else { return };
                // (turned on by the person meanwhile: nothing to do)
                if on.is_active() {
                    return;
                }
                if alone {
                    on.set_active(true);
                } else {
                    note.set_label(tr(
                        "The captions were on when the app closed. They come on alone only when recordings with the microphone are allowed \"Always for this app\": turn them on to read it again.",
                    ));
                }
            }) as Restore
        });
        RESTORE.with(|r| *r.borrow_mut() = restore);
    }
    root
}

/// What turns the captions on again as the person left them (given whether they may come on alone).
type Restore = std::rc::Rc<dyn Fn(bool)>;

thread_local! {
    /// What turns the captions on again as the person left them, once the service said what it allows always.
    static RESTORE: std::cell::RefCell<Option<Restore>> = const { std::cell::RefCell::new(None) };
}

/// Whether captions left on may come on again alone at the start: only with an «Always» permission for Kalango Cast's
/// window that covers the microphone (one for this session, or for the meters only, does not count).
pub fn may_start_alone(grants: &[crate::model::GrantRow]) -> bool {
    grants.iter().any(|g| g.window && g.scope == "always" && g.mic)
}

/// The service listed what it allows (`grants`): captions left on come on again ([`may_start_alone`]) or the page says
/// how they were left. Once a run.
pub fn grants_known(grants: &[crate::model::GrantRow]) {
    if let Some(f) = RESTORE.with(|r| r.borrow_mut().take()) {
        f(may_start_alone(grants));
    }
}

/// Keeps a change of the captions' choices in Ajustes.
fn keep_choice(f: impl FnOnce(&mut crate::settings::CaptionPrefs)) {
    crate::settings::change(|p| f(&mut p.captions));
}

/// Turns `sw` off without that being the person's choice (starting failed: they still want the captions).
fn off_quietly(sw: &gtk::Switch, quiet: &std::cell::Cell<bool>) {
    quiet.set(true);
    sw.set_active(false);
    quiet.set(false);
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A transcriber named where there is no program is none (the screens say "not installed", round D04), never a
    /// path that fails when run; one that is there is that one.
    #[test]
    fn a_transcriber_named_where_there_is_none_is_not_installed() {
        assert_eq!(transcriber_named(Some("/nonexistent/kalango-agente".into())), None);
        let here = std::env::current_exe().unwrap();
        assert_eq!(transcriber_named(Some(here.clone().into_os_string())), Some(here));
        // a folder is no program either
        assert_eq!(transcriber_named(Some(std::env::temp_dir().into_os_string())), None);
    }

    /// A grant as the service lists it.
    fn grant(scope: &str, window: bool, levels: bool, mic: bool) -> crate::model::GrantRow {
        crate::model::GrantRow {
            key: format!("{scope}:{window}:{levels}:{mic}"),
            scope: scope.into(),
            window,
            levels,
            pid: (!window && !levels).then_some(42),
            path: if window || levels { String::new() } else { "/usr/bin/obs".into() },
            mic,
            sound: true,
            others: Vec::new(),
        }
    }

    /// Captions left on come on alone at the next start only with an «Always» permission for the window that covers
    /// the microphone: never with one for this session, one for the meters only, one without the microphone, or another
    /// program's.
    #[test]
    fn captions_come_on_alone_only_with_an_always_permission_for_the_microphone() {
        assert!(!may_start_alone(&[]), "nothing allowed");
        assert!(may_start_alone(&[grant("always", true, false, true)]));
        for (why, g) in [
            ("this session only", grant("session", true, false, true)),
            ("without the microphone", grant("always", true, false, false)),
            ("the meters only", grant("always", false, true, true)),
            ("another program's", grant("always", false, false, true)),
        ] {
            assert!(!may_start_alone(&[g]), "{why}");
        }
        assert!(may_start_alone(&[grant("session", true, false, true), grant("always", true, false, true)]));
    }

    /// [`the_page_comes_back_as_it_was_left`] on every run of the tests, on a private display.
    #[test]
    fn the_page_comes_back_on_a_private_display() {
        crate::on_private_display("captions::tests::the_page_comes_back_as_it_was_left");
    }

    /// The captions' page and the Director's, built again, show the choices the person left (kept in Ajustes) and keep
    /// each new one; the captions left on come on again only with an «Always» permission for the microphone, and a
    /// start that fails (no kalango-agente here) leaves the person's choice kept.
    #[test]
    #[ignore = "needs a display: DISPLAY (the pages are built)"]
    fn the_page_comes_back_as_it_was_left() {
        use gtk::prelude::*;
        crate::gtk_thread::on_gtk(|| {
            fn find<T: IsA<gtk::Widget>>(w: &gtk::Widget, name: &str) -> Option<T> {
                if w.widget_name() == name {
                    if let Some(t) = w.downcast_ref::<T>() {
                        return Some(t.clone());
                    }
                }
                let mut c = w.first_child();
                while let Some(x) = c {
                    if let Some(t) = find(&x, name) {
                        return Some(t);
                    }
                    c = x.next_sibling();
                }
                None
            }
            let path = cast_core::testing::path("captions-kept").join("ajustes.json");
            let _ = std::fs::remove_file(&path);
            crate::settings::keep_in(path.clone());
            let ctx = gtk::glib::MainContext::default();
            // what is waiting on the main loop, a bounded number of times
            let spin = || {
                for _ in 0..500 {
                    if !ctx.iteration(false) {
                        break;
                    }
                }
            };
            // what the person left last time
            crate::settings::change(|p| {
                p.captions = crate::settings::CaptionPrefs {
                    on: true,
                    language: "en".into(),
                    translations: vec!["fr".into(), "de".into()],
                    vtt: false,
                    live_track: true,
                };
                p.director = crate::settings::DirectorPrefs {
                    on: true,
                    level: crate::director::Autonomy::Acts,
                    marks: false,
                    clips: true,
                    scenes: true,
                    mutes: false,
                };
            });
            let left = crate::settings::prefs();
            let first = page(&gtk::Switch::builder().active(true).build());
            let w = first.upcast_ref::<gtk::Widget>();
            let chip = |code: &str| find::<gtk::ToggleButton>(w, code).unwrap_or_else(|| panic!("chip {code}"));
            assert_eq!(status().language, "en", "the language spoken");
            assert!(find::<gtk::Button>(w, "en").unwrap().has_css_class("on"));
            assert!(chip("fr").is_active() && chip("de").is_active() && chip("de").is_visible(), "the translations");
            assert!(!chip("en").is_visible() && !chip("es").is_active());
            let on = find::<gtk::Switch>(w, "cap-on").unwrap();
            assert!(!on.is_active(), "never on before the service says what it allows");
            assert_eq!(crate::settings::prefs(), left, "building the page changed nothing kept");
            // no «Always» for the microphone: still off, and the person's choice is still on
            grants_known(&[]);
            assert!(!on.is_active());
            assert!(crate::settings::prefs().captions.on);
            // once a run only: a later listing turns nothing on
            grants_known(&[grant("always", true, false, true)]);
            assert!(!on.is_active());
            // no kalango-agente here translates: the chips go off, and the person's translations stay kept
            let t0 = std::time::Instant::now();
            while chip("fr").is_active() && t0.elapsed() < std::time::Duration::from_secs(10) {
                ctx.iteration(false);
                std::thread::sleep(std::time::Duration::from_millis(5));
            }
            assert!(!chip("fr").is_active() && !chip("de").is_active());
            assert_eq!(crate::settings::prefs().captions.translations, vec![String::from("fr"), String::from("de")]);
            // built again with «Always» for the microphone: it is turned on; here there is no kalango-agente, so it goes
            // off again, and the person's choice stays
            let again = page(&gtk::Switch::builder().active(true).build());
            let w = again.upcast_ref::<gtk::Widget>();
            let on = find::<gtk::Switch>(w, "cap-on").unwrap();
            let turned: std::rc::Rc<std::cell::Cell<u32>> = std::rc::Rc::default();
            {
                let turned = turned.clone();
                on.connect_state_set(move |_, state| {
                    if state {
                        turned.set(turned.get() + 1);
                    }
                    gtk::glib::Propagation::Proceed
                });
            }
            grants_known(&[grant("session", true, false, true), grant("always", true, false, true)]);
            assert_eq!(turned.get(), 1, "turned on alone");
            assert!(!on.is_active(), "no kalango-agente here: off again");
            assert!(crate::settings::prefs().captions.on, "a start that failed is not the person turning them off");
            // the person's own changes are kept
            find::<gtk::Button>(w, "es").unwrap().emit_clicked();
            let fr = find::<gtk::ToggleButton>(w, "fr").unwrap();
            assert!(fr.is_active(), "restored again on the new page");
            fr.set_active(false);
            let c = crate::settings::prefs().captions;
            assert_eq!((c.language.as_str(), c.translations.clone(), c.on), ("es", vec![String::from("de")], true));
            spin();

            // the Director's page: its switches and its level as left; turned on again as by hand (here no
            // kalango-agente answers: it stays off, and the choice is kept)
            let dir = crate::director::page();
            let d = dir.upcast_ref::<gtk::Widget>();
            let switch = |name: &str| find::<gtk::Switch>(d, name).unwrap_or_else(|| panic!("{name}"));
            assert!(switch("dir-clips").is_active() && switch("dir-scenes").is_active() && !switch("dir-mutes").is_active());
            assert!(crate::director::allowed().scenes, "what the Director may deal with is in use, not only shown");
            assert!(switch("dir-manual").is_active(), "no local model here: off");
            assert_eq!(crate::settings::prefs().director, left.director, "and the person's choice is kept");
            switch("dir-mutes").set_active(true);
            assert!(crate::settings::prefs().director.mutes);
            find::<gtk::Button>(d, "1").unwrap().emit_clicked();
            let k = crate::settings::prefs().director;
            assert_eq!((k.on, k.level), (true, crate::director::Autonomy::Watches), "a level picked: on at it");
            assert!(switch("dir-manual").is_active(), "(still no local model here)");
            // Manual mode turned off by the person: their word is kept, even when the model is then not there
            crate::settings::change(|p| p.director.on = false);
            switch("dir-manual").set_active(false);
            assert!(crate::settings::prefs().director.on);
            assert!(switch("dir-manual").is_active(), "(off again: no local model)");
            // and it is all in the file, for the next start
            std::thread::sleep(std::time::Duration::from_millis(300));
            let file = crate::settings::load_from(&path);
            assert_eq!((file.director.level, file.captions.language.as_str()), (crate::director::Autonomy::Watches, "es"));
            // the next tests on this thread find the defaults
            crate::settings::keep_in(cast_core::testing::path("captions-kept").join("none.json"));
        });
    }

    fn tone(hz: f32, amp: f32) -> Vec<f32> {
        (0..RATE * PIECE_S)
            .flat_map(|i| {
                let v = (i as f32 * hz * std::f32::consts::TAU / RATE as f32).sin() * amp;
                [v, v]
            })
            .collect()
    }

    /// What the detector hears in a piece.
    /// A moment in the tests' recordings.
    const THEN: Spoken = Spoken { from_ns: 1, to_ns: 2 };

    /// A sink no page mutes (the real one's mute is the whole app's: a page test must not silence these).
    fn sink(tx: async_channel::Sender<Window>, back: std::sync::mpsc::Receiver<Vec<f32>>) -> PieceSink {
        static HEARD: Ear = Ear::new();
        let mut s = PieceSink::new(tx, back);
        s.ear = &HEARD;
        s
    }

    /// The Studio's microphone switch, on.
    fn mic_on() -> gtk::Switch {
        gtk::Switch::builder().active(true).build()
    }

    fn hears(pcm: &[f32]) -> Hearing {
        Gate::new().unwrap().hear(pcm)
    }

    /// A piece the detector was sure of, and one it was not sure of.
    const SURE: Hearing = Hearing { speech_ms: 2000, sure_ms: 2000, voice_ms: 2200, boosted: false, muffled: false };
    /// One word said, and the detector sure of it ("olá": 0.6 s).
    const SAID_WORD: Hearing = Hearing { speech_ms: 640, sure_ms: 576, voice_ms: 704, boosted: false, muffled: false };
    const UNSURE: Hearing = Hearing { speech_ms: 400, sure_ms: 0, voice_ms: 1200, boosted: false, muffled: false };

    /// Real speech: 3,1 s of someone reading (Common Voice, CC0; crates/cast-vad/testdata), as the capture gives it
    /// (48 kHz stereo), in a 4 s piece.
    fn speech() -> Vec<f32> {
        let raw = include_bytes!("../../cast-vad/testdata/fala-cc0.s16le");
        let mut pcm: Vec<f32> = raw.as_chunks::<2>().0.iter().flat_map(|b| [f32::from(i16::from_le_bytes(*b)) / 32768.0; 3 * CHANNELS]).collect();
        pcm.resize(RATE * CHANNELS * PIECE_S, 0.0);
        pcm
    }

    /// The CC0 speech at 16 kHz mono, as a far microphone would hear it (a room impulse at `drr` dB direct-to-reverberant,
    /// RT60 `rt60` s), low-passed at `wall_hz` (6th order) when given — a wall.
    fn heard_in_a_room(drr: f32, rt60: f32, wall_hz: Option<f32>) -> Vec<f32> {
        let raw = include_bytes!("../../cast-vad/testdata/fala-cc0.s16le");
        let n = cast_vad::RATE * PIECE_S;
        let mut x: Vec<f32> = raw.as_chunks::<2>().0.iter().map(|b| f32::from(i16::from_le_bytes(*b)) / 32768.0).collect();
        x.resize(n, 0.0);
        let mut seed = 0x2468_ace1_u32;
        let mut white = move || {
            seed ^= seed << 13;
            seed ^= seed >> 17;
            seed ^= seed << 5;
            seed as f32 / u32::MAX as f32 * 2.0 - 1.0
        };
        if let Some(fc) = wall_hz {
            // three Butterworth sections: a 6th-order low-pass
            let w = std::f32::consts::TAU * fc / cast_vad::RATE as f32;
            let (cw, alpha) = (w.cos(), w.sin() / std::f32::consts::SQRT_2);
            let (b0, b1, a0, a1, a2) = ((1.0 - cw) / 2.0, 1.0 - cw, 1.0 + alpha, -2.0 * cw, 1.0 - alpha);
            for _ in 0..3 {
                let (mut x1, mut x2, mut y1, mut y2) = (0.0, 0.0, 0.0, 0.0);
                for v in x.iter_mut() {
                    let y = (b0 * *v + b1 * x1 + b0 * x2 - a1 * y1 - a2 * y2) / a0;
                    (x2, x1, y2, y1) = (x1, *v, y1, y);
                    *v = y;
                }
            }
        }
        // the room: a direct path and a decaying noise tail (convolved by FFT)
        let taps = (rt60 * cast_vad::RATE as f32) as usize;
        let mut ir: Vec<f32> = (0..taps).map(|i| white() * (-6.9 * i as f32 / taps as f32).exp()).collect();
        let energy: f32 = ir.iter().map(|v| v * v).sum();
        let k = (10f32.powf(-drr / 10.0) / energy).sqrt();
        ir.iter_mut().for_each(|v| *v *= k);
        ir[0] = 1.0;
        let size = (n + taps).next_power_of_two();
        let (mut xr, mut xi, mut hr, mut hi) = (x.clone(), vec![0.0; size], ir, vec![0.0; size]);
        xr.resize(size, 0.0);
        hr.resize(size, 0.0);
        fft(&mut xr, &mut xi);
        fft(&mut hr, &mut hi);
        let (mut yr, mut yi): (Vec<f32>, Vec<f32>) = (0..size).map(|i| (xr[i] * hr[i] - xi[i] * hi[i], xr[i] * hi[i] + xi[i] * hr[i])).unzip();
        // (the inverse by the forward transform of the conjugate)
        yi.iter_mut().for_each(|v| *v = -*v);
        fft(&mut yr, &mut yi);
        yr[..n].iter().map(|v| v / size as f32).collect()
    }

    /// `x` (16 kHz mono) with its peak at `peak` dBFS and pink room noise at `noise` dBFS, at 48 kHz stereo for the gate.
    fn at_level(x: &[f32], peak: f32, noise: f32) -> Vec<f32> {
        let n = x.len();
        let mut seed = 0x1357_9bdf_u32;
        let mut white = move || {
            seed ^= seed << 13;
            seed ^= seed >> 17;
            seed ^= seed << 5;
            seed as f32 / u32::MAX as f32 * 2.0 - 1.0
        };
        let mut y = x.to_vec();
        let top = y.iter().fold(0.0f32, |m, v| m.max(v.abs()));
        y.iter_mut().for_each(|v| *v *= 10f32.powf(peak / 20.0) / top);
        // pink room noise (Paul Kellet's filter) at `noise` dBFS
        let (mut b0, mut b1, mut b2) = (0.0f32, 0.0f32, 0.0f32);
        let mut pink: Vec<f32> = (0..n)
            .map(|_| {
                let w = white();
                b0 = 0.99765 * b0 + w * 0.0990460;
                b1 = 0.96300 * b1 + w * 0.2965164;
                b2 = 0.57000 * b2 + w * 1.0526913;
                b0 + b1 + b2 + w * 0.1848
            })
            .collect();
        let rms = (pink.iter().map(|v| v * v).sum::<f32>() / n as f32).sqrt();
        pink.iter_mut().for_each(|v| *v *= 10f32.powf(noise / 20.0) / rms);
        y.iter().zip(&pink).flat_map(|(a, b)| [a + b; 3 * CHANNELS]).collect()
    }

    /// Through a wall is told from far by what a wall takes away — the consonants' band — never by how quiet it is: the
    /// same speech far (a direct-to-reverberant ratio of +3 to -10 dB, a room of 0.3 to 0.9 s) and through a wall
    /// (low-passed at 300 to 650 Hz), at the same levels (-24 to -36 dBFS) and room noise: far is never muffled, the wall
    /// always is; 0.5 dB more or less never changes either (the 10 dB of gain the rule of round 21 hung on flipped on
    /// that), and no equaliser — a high shelf at 2 kHz of +-1.5 or +-3 dB, a broad tilt (a shelf at 500 Hz) of +-3 dB —
    /// makes far muffled (a 1.5 dB shelf did in round 22); one may make a wall not muffled (near the threshold: an
    /// invention lost, as in the base, never a real caption). The class under it: the tilt follows every equaliser its
    /// way, and by no more than its gain.
    #[test]
    fn a_wall_is_told_from_a_far_microphone_by_its_consonants() {
        let mut gate = Gate::new().unwrap();
        let mut verdict = |pcm: &[f32], what: &str, far: bool| {
            let h = gate.hear(pcm);
            assert!(h.is_speech(), "{what}");
            let tilt = gate.last_bands.2;
            let scaled = |db: f32| pcm.iter().map(|v| v * 10f32.powf(db / 20.0)).collect::<Vec<f32>>();
            for db in [0.5, -0.5] {
                assert_eq!(gate.hear(&scaled(db)).muffled, h.muffled, "{what}: {db} dB flipped it ({h:?})");
            }
            let mut last = f32::NEG_INFINITY;
            for db in [-3.0, -1.5, 0.0, 1.5, 3.0] {
                let e = gate.hear(&shelved(pcm, 2000.0, db));
                let moved = gate.last_bands.2 - tilt;
                assert!(!(far && e.muffled), "{what}: a high shelf of {db} dB made it muffled ({h:?}, tilt {tilt:.2} moved {moved:.2})");
                assert!(gate.last_bands.2 >= last, "{what}: the tilt went the other way at {db} dB ({last:.2} → {:.2})", gate.last_bands.2);
                assert!(moved.abs() <= db.abs(), "{what}: a shelf of {db} dB moved the tilt {moved:.2} dB");
                last = gate.last_bands.2;
            }
            for db in [3.0, -3.0] {
                let e = gate.hear(&shelved(pcm, 500.0, db));
                let moved = gate.last_bands.2 - tilt;
                assert!(!(far && e.muffled), "{what}: a tilt of {db} dB made it muffled ({h:?}, tilt {tilt:.2} moved {moved:.2})");
                assert!(moved * db > 0.0 && moved.abs() <= db.abs(), "{what}: a tilt of {db} dB moved the tilt {moved:.2} dB");
            }
            h.muffled
        };
        // (the room noise alternating between -64 and -68 dBFS)
        let noise = |i: usize| if i.is_multiple_of(2) { -64.0 } else { -68.0 };
        for (i, (drr, rt60)) in [(3.0, 0.4), (0.0, 0.5), (-4.0, 0.6), (-8.0, 0.7), (-10.0, 0.9), (-6.0, 0.3)].into_iter().enumerate() {
            let far = heard_in_a_room(drr, rt60, None);
            for (j, peak) in [-24.0, -30.0, -36.0].into_iter().enumerate() {
                let noise = noise(i + j);
                let what = format!("far ({drr} dB, {rt60} s, {peak} dBFS, noise {noise})");
                assert!(!verdict(&at_level(&far, peak, noise), &what, true), "{what}: not a wall");
            }
        }
        for (i, wall) in [300.0, 450.0, 650.0].into_iter().enumerate() {
            let through = heard_in_a_room(0.0, 0.6, Some(wall));
            for (j, peak) in [-24.0, -30.0].into_iter().enumerate() {
                let noise = noise(i + j);
                let what = format!("through a wall ({wall} Hz, {peak} dBFS, noise {noise})");
                assert!(verdict(&at_level(&through, peak, noise), &what, false), "{what}");
            }
        }
        // the edge of "does not rise": a voice low-passed at 1.2 kHz, its consonants 50 dB below its vowels, as a wall's;
        // over a floor at -84 dBFS they still rise 4.8 dB above it — heard, not through a wall; over -72, 0.8 dB — a wall
        let deep = heard_in_a_room(9.0, 0.3, Some(1200.0));
        for (floor, wall) in [(-84.0, false), (-72.0, true)] {
            let h = gate.hear(&at_level(&deep, -24.0, floor));
            let (high, tilt) = (gate.last_bands.1, gate.last_bands.2);
            assert!(tilt <= MUFFLED_TILT_DB && h.muffled == wall, "low-passed over {floor} dBFS: {high} {tilt} {h:?}");
        }
    }

    /// Real speech whose consonants barely rise above the floor — the 22nd critic's far rooms, its far, dark and quiet
    /// speech, hiss, and its far "Thanks, Mom." under a level change and shelves; the far microphones, hiss and noise of
    /// the round-22 harness — at its level and under high shelves of +-1.5 and +-3 dB at 2 kHz and tilts of +-3 dB, as
    /// the gate measured it (tests-data/fala-longe-com-equalizador.tsv, the measures nearest the threshold, round 23):
    /// never muffled; and where its consonants do not rise, at least 3 dB from the tilt's threshold — the margin, where
    /// the rule is the base's (in round 22 the threshold sat 0.1 dB from such a piece, and a 1.5 dB shelf crossed it).
    #[test]
    fn far_speech_under_an_equaliser_is_never_muffled_and_keeps_a_margin() {
        let mut n = 0;
        for line in include_str!("../tests-data/fala-longe-com-equalizador.tsv").lines().filter(|l| !l.starts_with('#') && !l.trim().is_empty()) {
            let f: Vec<&str> = line.split('\t').collect();
            let (rise, tilt): (f32, f32) = (f[2].parse().unwrap(), f[3].parse().unwrap());
            assert!(!muffled(rise, tilt), "muffled: {line}");
            if rise < MUFFLED_RISE_DB {
                assert!(tilt >= MUFFLED_TILT_DB + 3.0, "less than 3 dB from the threshold: {line}");
            }
            n += 1;
        }
        assert!(n >= 1000, "{n}");
    }

    /// The tilt never jumps when the detector's sureness of a step moves a little — a step at 0.49 or at 0.51 is the same
    /// step, and an equaliser moves the detector that much: each step counts as much as the detector is sure, never
    /// all or nothing at 0.5 (round 23: the plain mean over the speech steps went up to 2.6 dB the wrong way under a
    /// shelf, the median of each step's tilt 2 dB). Dark steps (300 Hz) it is sure of, bright ones (3 kHz) it is not.
    #[test]
    fn the_tilt_never_jumps_with_the_detectors_sureness() {
        const N: usize = cast_vad::FRAME;
        let tone = |hz: f32, k: usize| (0..N).map(move |i| (std::f32::consts::TAU * hz * (k * N + i) as f32 / cast_vad::RATE as f32).sin() * 0.3);
        let mono: Vec<f32> = (0..60).flat_map(|k| tone(if k % 3 == 2 { 3000.0 } else { 300.0 }, k)).collect();
        let tilt = |unsure: f32| {
            let p: Vec<f32> = (0..60).map(|k| if k % 3 == 2 { unsure } else { 0.9 }).collect();
            band_rises(&mono, &p).2
        };
        for (a, b) in [(0.49, 0.51), (0.64, 0.66)] {
            let (low, high) = (tilt(a), tilt(b));
            assert!((high - low).abs() < 1.0 && high >= low, "sureness {a} → {b}: the tilt {low:.2} → {high:.2}");
        }
    }

    /// The tilt counts no step the detector heard no speech in — under 0.35, where its own speech ends: room noise there
    /// (a fan, a hum, hiss) would make real speech look darker or brighter than it is — and counts every step it is
    /// sure of (from 0.65) the same: only the steps in between are weighed (round 24: weighed by the sureness itself,
    /// the dark noise of a far room at 0.2 counted a fifth). Bright steps (3 kHz), dark ones (300 Hz).
    #[test]
    fn the_tilt_counts_only_the_steps_heard_as_speech() {
        const N: usize = cast_vad::FRAME;
        let tone = |hz: f32, k: usize| (0..N).map(move |i| (std::f32::consts::TAU * hz * (k * N + i) as f32 / cast_vad::RATE as f32).sin() * 0.3);
        let mono: Vec<f32> = (0..60).flat_map(|k| tone(if k % 3 == 2 { 3000.0 } else { 300.0 }, k)).collect();
        let tilt = |bright: f32, dark: f32| {
            let p: Vec<f32> = (0..60).map(|k| if k % 3 == 2 { bright } else { dark }).collect();
            band_rises(&mono, &p).2
        };
        // the dark steps not speech: as if they were not there, at any sureness under 0.35
        let none = tilt(0.9, 0.0);
        for dark in [0.1, 0.2, 0.34] {
            assert_eq!(tilt(0.9, dark), none, "dark steps at {dark}");
        }
        // every step sure: the same, at 0.65 or 1
        let both = tilt(0.95, 0.95);
        for (bright, dark) in [(0.7, 0.95), (0.95, 0.66), (0.66, 1.0)] {
            assert_eq!(tilt(bright, dark), both, "bright at {bright}, dark at {dark}");
        }
    }

    /// `pcm` (48 kHz stereo) through a one-pole high shelf at `hz`: `db` above it, 0 below.
    fn shelved(pcm: &[f32], hz: f32, db: f32) -> Vec<f32> {
        let a = (-std::f32::consts::TAU * hz / 48000.0).exp();
        let g = 10f32.powf(db / 20.0) - 1.0;
        let (mut l, mut r) = (0.0f32, 0.0f32);
        pcm.chunks(2)
            .flat_map(|f| {
                l = (1.0 - a) * f[0] + a * l;
                r = (1.0 - a) * f[1] + a * r;
                [f[0] + g * (f[0] - l), f[1] + g * (f[1] - r)]
            })
            .collect()
    }

    /// `pcm` with `other` added `db` below it (by their loudness).
    fn under(pcm: &[f32], other: &[f32], db: f32) -> Vec<f32> {
        let rms = |v: &[f32]| (v.iter().map(|x| x * x).sum::<f32>() / v.len() as f32).sqrt();
        let k = rms(pcm) / 10f32.powf(db / 20.0) / rms(other);
        pcm.iter().zip(other).map(|(a, b)| a + b * k).collect()
    }

    /// Noise of 4 s (stereo): white, or pink (Paul Kellet's filter).
    fn noise(seed: u64, pink: bool) -> Vec<f32> {
        let mut seed = seed;
        let (mut b0, mut b1, mut b2) = (0f32, 0f32, 0f32);
        (0..RATE * PIECE_S)
            .flat_map(|_| {
                seed ^= seed << 13;
                seed ^= seed >> 7;
                seed ^= seed << 17;
                let w = (seed >> 11) as f32 / (1u64 << 53) as f32 * 2.0 - 1.0;
                b0 = 0.99765 * b0 + w * 0.0990460;
                b1 = 0.96300 * b1 + w * 0.2965164;
                b2 = 0.57000 * b2 + w * 1.0526913;
                let v = if pink { (b0 + b1 + b2 + w * 0.1848) * 0.2 } else { w * 0.3 };
                [v, v]
            })
            .collect()
    }

    /// A chord whose loudness swells and fades (`swell` Hz; a tremolo when fast), its pitch held on its notes.
    fn chord(swell: f32, amp: f32) -> Vec<f32> {
        let tau = std::f32::consts::TAU;
        (0..RATE * PIECE_S)
            .flat_map(|i| {
                let t = i as f32 / RATE as f32;
                let env = (0.5 + 0.5 * (t * swell * tau).sin()).powi(2);
                let v = ((t * 262.0 * tau).sin() + (t * 330.0 * tau).sin() + (t * 392.0 * tau).sin()) * amp * env;
                [v, v]
            })
            .collect()
    }

    /// Only speech goes to the model: silence, a tone, a hum never do; real speech does, and the detector is sure.
    #[test]
    fn only_speech_goes_to_the_model() {
        assert_eq!(hears(&vec![0.0; RATE * CHANNELS * PIECE_S]), Hearing::default());
        assert!(!hears(&tone(220.0, 0.3)).is_speech(), "a steady tone (it became \"Obrigado.\")");
        assert!(!hears(&tone(50.0, 0.003)).is_speech(), "a hum");
        let h = hears(&speech());
        assert!(h.is_speech() && h.is_sure(), "real speech: {h:?}");
        assert!(h.speech_ms >= 2000 && h.voice_ms >= h.speech_ms, "about 2,2 s of it: {h:?}");
        let asked = std::cell::Cell::new(0);
        let r = process_piece(
            &tone(220.0, 0.3),
            hears(&tone(220.0, 0.3)),
            None,
            "pt",
            |_| {
                asked.set(asked.get() + 1);
                Ok((Some("x".into()), Duration::ZERO, None))
            },
            false,
        );
        assert!(r.is_none() && asked.get() == 0, "never asked");
        // the gate's own buffers: one gate hears piece after piece, each afresh
        let mut gate = Gate::new().unwrap();
        assert_eq!(gate.hear(&speech()), h);
        assert!(!gate.hear(&tone(220.0, 0.3)).is_speech());
        assert_eq!(gate.hear(&speech()), h);
    }

    /// Speech, certainty and voice from the detector's probabilities: speech from 0,5 for 250 ms (the silero-vad
    /// package's defaults), certainty from 0,95 for 250 ms, voice every step from 0,3.
    #[test]
    fn the_detectors_probabilities_make_the_hearing() {
        let steps = |p: f32, n: usize| vec![p; n];
        let h = Hearing::of(&steps(0.6, 10));
        assert_eq!(h, Hearing { speech_ms: 320, sure_ms: 0, voice_ms: 320, boosted: false, muffled: false });
        assert!(h.is_speech() && !h.is_sure());
        assert!(!Hearing::of(&steps(0.6, 7)).is_speech(), "224 ms: too short");
        assert_eq!(
            Hearing::of(&steps(0.45, 20)),
            Hearing { speech_ms: 0, sure_ms: 0, voice_ms: 640, boosted: false, muffled: false },
            "under 0,5: a voice, not speech"
        );
        assert_eq!(Hearing::of(&steps(0.96, 8)), Hearing { speech_ms: 256, sure_ms: 256, voice_ms: 256, boosted: false, muffled: false });
        assert!(Hearing::of(&steps(0.96, 8)).is_sure());
        assert_eq!(Hearing::of(&steps(0.94, 20)).sure_ms, 0, "under 0,95: not sure");
        assert_eq!(Hearing::of(&steps(0.29, 20)).voice_ms, 0);
        assert_eq!(Hearing::of(&steps(0.3, 20)).voice_ms, 640);
        // a voice that dips in a big room: from its first step to its last
        let mut dips = steps(0.1, 30);
        dips[3] = 0.9;
        dips[14] = 0.35;
        assert_eq!(Hearing::of(&dips).voice_ms, 12 * 32);
    }

    /// A silent piece (a muted microphone) is not even given to the detector; one channel of speech is speech.
    #[test]
    fn silence_skips_the_detector_and_one_channel_is_heard() {
        let mut gate = Gate::new().unwrap();
        assert_eq!(gate.hear(&vec![0.0; RATE * CHANNELS * PIECE_S]), Hearing::default());
        let faint: Vec<f32> = speech().iter().map(|x| x * 1e-4).collect();
        assert_eq!(gate.hear(&faint), Hearing::default(), "-80 dB: silence");
        assert_eq!(gate.runs, 0, "the detector never ran");
        assert!(gate.hear(&speech()).is_speech());
        assert_eq!(gate.runs, 1);
        // a microphone on the right channel only: the left one is silent
        let right: Vec<f32> = speech().as_chunks::<2>().0.iter().flat_map(|c| [0.0, c[1]]).collect();
        let h = gate.hear(&right);
        assert!(h.is_speech() && h.is_sure(), "{h:?}");
    }

    /// Answers in another language than the one picked are seen; four of the last eight whose language is clear make
    /// the warning.
    #[test]
    fn answers_that_keep_switching_languages_are_told() {
        assert_eq!(language_of("Para morrer assim, é uma vergonha, você não acha?"), Some("pt"));
        assert_eq!(language_of("To die this way, such a shame, and it is not fair."), Some("en"));
        assert_eq!(language_of("Okay."), None);
        assert_eq!(language_of("Thank you."), None, "a stock phrase alone is not clear");
        let mut s = Switching::default();
        assert!(!s.see(Some("en"), "pt") && !s.see(None, "pt") && !s.see(Some("pt"), "pt") && !s.see(Some("en"), "pt"));
        assert!(!s.see(Some("en"), "pt"), "3 of the last 4: not yet");
        assert!(s.see(Some("en"), "pt"), "4 of the last 8");
        for _ in 0..3 {
            assert!(s.see(Some("pt"), "pt"), "still 4 of the last 8");
        }
        assert!(!s.see(Some("pt"), "pt"), "the old ones went out of the window");
        // the piece's first answer, through process_piece
        let mut answers = ["Para morrer assim, é uma vergonha, você não acha?", "To die this way, such a shame, and it is not fair."].into_iter();
        let unclear = Hearing { boosted: true, ..SURE };
        let h = process_piece(&speech(), unclear, None, "pt", |_| Ok((answers.next().map(str::to_string), Duration::ZERO, None)), false).unwrap();
        assert_eq!((h.text, h.answered_in), (None, Some("pt")));
        // a short answer says too little of its language for the warning: "It's out, show." for "Tchau, tchau." four
        // times in a row never makes it
        assert_eq!(language_of("It's out, show, show."), Some("en"));
        assert_eq!(answer_language("It's out, show."), None);
        let mut s = Switching::default();
        for _ in 0..8 {
            let mut answers = ["It's out, show.", "Tchau, tchau."].into_iter();
            let h = process_piece(&speech(), unclear, None, "pt", |_| Ok((answers.next().map(str::to_string), Duration::ZERO, None)), false).unwrap();
            assert!(!s.see(h.answered_in, "pt"), "short mishearings never make the warning");
        }
        assert_eq!(answer_language("To die this way."), Some("en"), "four words or more count");
    }

    /// A model that says how sure it was: an answer it was not sure of (under MIN_CONFIDENCE), or one that ran on, is no
    /// caption; one that does not say is judged as before.
    #[test]
    fn an_answer_the_model_is_not_sure_of_is_no_caption_of_an_unclear_piece() {
        assert_eq!(confidence_of(r#"{"texto":"oi","confianca":0.82}"#), Some(Sure { mean: 0.82, least: None, cut: false }));
        assert_eq!(
            confidence_of(r#"{"tipo":"transcricao","texto":"oi","confianca":0.9,"logprob_medio":-0.1,"prob_minima":0.4,"tokens":3,"cortada":true}"#),
            Some(Sure { mean: 0.9, least: Some(0.4), cut: true })
        );
        assert!((confidence_of(r#"{"texto":"oi","logprob_medio":-1.5}"#).unwrap().mean - (-1.5f32).exp()).abs() < 1e-6);
        assert_eq!(confidence_of(r#"{"texto":"oi"}"#), None, "an older kalango-agente");
        assert_eq!(confidence_of(r#"{"texto":"oi","confianca":"alta"}"#), None);
        assert_eq!(confidence_of(r#"{"texto":"oi","confianca":3}"#), None, "not a probability");
        assert_eq!(confidence_of(r#"{"texto":"oi","logprob_medio":0.5}"#), None);
        let unclear = Hearing { boosted: true, ..SURE };
        let clear = Hearing { speech_ms: 4000, sure_ms: 3500, voice_ms: 4000, boosted: false, muffled: false };
        let sure = |mean: f32| Some(Sure { mean, ..Sure::default() });
        let says = |c: Option<Sure>, h: Hearing| {
            caption_of(&speech(), h, "pt", |_| Ok((Some("O nosso foco é a justiça e a paz".to_string()), Duration::ZERO, c))).unwrap().0
        };
        assert_eq!(says(sure(0.2), unclear), None, "unsure, of an unclear piece");
        assert_eq!(says(sure(0.55), clear), None, "unsure, of a clear one too");
        assert!(says(sure(0.99), unclear).is_some() && says(sure(0.65), clear).is_some() && says(None, unclear).is_some());
        let ran_on = Some(Sure { mean: 0.99, least: None, cut: true });
        assert_eq!((says(ran_on, clear), says(ran_on, unclear)), (None, None), "it ran on: never a caption");
        // unsure the second time: no agreement
        let mut c = [sure(0.99), sure(0.1)].into_iter();
        let r =
            caption_of(&speech(), unclear, "pt", |_| Ok((Some("O nosso foco é a justiça e a paz".to_string()), Duration::ZERO, c.next().flatten())))
                .unwrap();
        assert_eq!(r.0, None);
    }

    /// The fields are taken from a kalango-agente that says it has them: its file's mark, or its `capacidades` (asked only
    /// of one with the mark for that command; never of one without: the word would go to the general agent).
    #[test]
    fn only_a_kalango_agente_that_says_so_is_read_for_its_confidence() {
        let dir = std::env::temp_dir().join(format!("kalango-cast-sure-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let log = dir.join("log");
        let agent = |name: &str, body: &str| {
            let p = dir.join(name);
            cast_core::fork::write_program(&p, format!("#!/bin/sh\necho \"$*\" >> '{}'\n{body}\n", log.display())).unwrap();
            p
        };
        let marked = agent("marcado", "# kalango-agente:transcrever:confianca");
        let asks = agent("pergunta", "# kalango-agente:comando:capacidades\necho '{\"tipo\":\"capacidades\",\"protocolos\":{\"transcrever\":2}}'");
        let spanish = agent(
            "espanhol",
            "# kalango-agente:comando:capacidades\necho '{\"tipo\":\"capacidades\",\"protocolos\":{\"transcrever\":3},\"transcrever_idiomas\":[\"pt\",\"en\",\"es\"]}'",
        );
        let old = agent("antigo", "# kalango-agente:comando:capacidades\necho '{\"tipo\":\"capacidades\",\"protocolos\":{\"transcrever\":1}}'");
        let plain = agent("publicado", "echo 'general agent'");
        assert!(says_how_sure(&marked), "the mark");
        assert!(transcribes_in(&marked, "pt") && transcribes_in(&marked, "en") && !transcribes_in(&marked, "es"), "no list: pt and en");
        assert!(says_how_sure(&asks), "its capabilities");
        assert!(!transcribes_in(&asks, "es"), "an agent that does not list Spanish asks for English in es_ES");
        assert!(transcribes_in(&spanish, "es") && transcribes_in(&spanish, "pt") && says_how_sure(&spanish), "it lists Spanish");
        assert!(!says_how_sure(&old), "protocol 1");
        assert!(!says_how_sure(&plain), "no mark");
        let asked = std::fs::read_to_string(&log).unwrap_or_default();
        assert_eq!(asked.lines().collect::<Vec<_>>(), ["--json capacidades"; 3], "only the three with the command were asked, once each");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A different first answer stands only when the other one says next to nothing: every form of a second answer
    /// beside "Eu digo a todos." (4 words, 0.906), through a wall. Says nothing — the first stands: none, a hesitation,
    /// a translation, one or two other words. Says something — no caption: a stock phrase in any form, alone too
    /// ("Obrigado.", "Muito obrigado!", "Thank you.", "Obrigado, mãe.", "Valeu, irmão.", "Thanks, Mom.", "Gracias,
    /// hermano.", "Obrigada a todos.", "Ah, obrigado."; round 24: alone it beat a made-up first answer three times in
    /// the recorded corpora, and an invention of the model's in a later cut once), several other words. ("A lot of
    /// thanks." / "Oh, thanks." is a caption — as in the base — by agreement, not by this: "ohthanks" is found in
    /// "alotofthanks" at 87%.)
    #[test]
    fn a_second_answer_that_says_something_never_rescues_another() {
        let wall = Hearing { speech_ms: 1312, sure_ms: 384, voice_ms: 1344, boosted: true, muffled: true };
        let answers = |a: &'static str, b: &'static str| {
            let mut it = [(a, 0.906), (b, 0.9)].into_iter();
            move |_: &[f32]| {
                let (t, m) = it.next().unwrap_or(("", 0.4));
                Ok((Some(t.to_string()).filter(|t| !t.is_empty()), Duration::ZERO, Some(Sure { mean: m, least: None, cut: false })))
            }
        };
        let first = "Eu digo a todos.";
        for little in ["", "Hmm.", "Uh, um.", "Agora.", "Meus amigos.", "I tell everyone here."] {
            let r = caption_of(&speech(), wall, "pt", answers(first, little)).unwrap();
            assert_eq!(r.0.as_deref(), Some(first), "says nothing: {little:?}");
        }
        for something in [
            "Obrigado.",
            "Muito obrigado!",
            "Obrigadão.",
            "Thank you.",
            // an English stock phrase beside a Portuguese first answer says something too: never a translation
            "Thank you so much.",
            "Thank you very much!",
            "Thanks for watching!",
            "Thank you for watching.",
            "Oh, thank you.",
            "Thank you, everyone.",
            "Thank you. Thank you.",
            "Obrigado, obrigado.",
            "Obrigado, mãe.",
            "Valeu, irmão.",
            "Thanks, Mom.",
            "Gracias, hermano.",
            "Obrigada a todos.",
            "Ah, obrigado.",
            "Tchau, tchau, gente.",
            "O cachorro está dormindo.",
        ] {
            let r = caption_of(&speech(), wall, "pt", answers(first, something)).unwrap();
            assert_eq!(r.0, None, "says something: {something:?}");
        }
        // the same beside a Spanish first answer
        for something in ["Gracias.", "Muchísimas gracias.", "Thank you so much.", "Thanks for watching!", "Oh, thank you.", "Thank you. Thank you."]
        {
            let r = caption_of(&speech(), wall, "es", answers("Yo les digo a todos.", something)).unwrap();
            assert_eq!(r.0, None, "says something beside Spanish: {something:?}");
        }
        let r = caption_of(&speech(), wall, "es", answers("Yo les digo a todos.", "I tell everyone here.")).unwrap();
        assert_eq!(r.0.as_deref(), Some("Yo les digo a todos."), "a translation says nothing");
        // a tag or a credit says nothing, through a wall or heard surely (brought up from quiet, so asked twice)
        let surely = Hearing { speech_ms: 2400, sure_ms: 2300, voice_ms: 2400, boosted: true, muffled: false };
        for heard in [wall, surely] {
            for tag in ["[Música]", "Música.", "Legendas pela comunidade Amara.org", "Legendas pela comunidade Amara.org."] {
                let r = caption_of(&speech(), heard, "pt", answers(first, tag)).unwrap();
                assert_eq!(r.0.as_deref(), Some(first), "a tag says nothing: {tag:?} ({heard:?})");
            }
        }
    }

    /// An answer that leans to no language ("Barcelona, Madrid, Lisboa.") is not heard in the language asked: with a
    /// translation beside it, nothing is mixed and no third try is asked.
    #[test]
    fn a_neutral_answer_is_not_heard_in_the_language_asked() {
        let unclear = Hearing { boosted: true, ..SURE };
        let neutral = "Barcelona, Madrid, Lisboa.";
        assert_eq!(leaning(neutral, "es"), 0.0);
        let calls = std::cell::Cell::new(0);
        let mut answers = [neutral, "The match was suspended because of the rain."].into_iter();
        caption_of(&speech(), unclear, "es", |_| {
            calls.set(calls.get() + 1);
            Ok((answers.next().map(str::to_string), Duration::ZERO, Some(Sure { mean: 0.9, least: None, cut: false })))
        })
        .unwrap();
        assert_eq!(calls.get(), 2, "no third try");
    }

    /// `capacidades` is asked within [`CAPABILITIES_WITHIN`], and never more: one that writes "· " on its error output
    /// (a model starting) is still given up on at 10 s, not the 150 s a piece of speech gets while the model loads.
    #[test]
    fn capabilities_never_get_the_time_of_a_model_starting() {
        let dir = std::env::temp_dir().join(format!("kalango-cast-caps-cold-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let bin = dir.join("agente");
        cast_core::fork::write_program(&bin, "#!/bin/sh\n# kalango-agente:comando:capacidades\necho '· starting the voice model…' >&2\nsleep 30\n")
            .unwrap();
        let t0 = Instant::now();
        let caps = agent_captions_at(&bin, t0);
        let took = t0.elapsed();
        assert!(took >= CAPABILITIES_WITHIN && took < CAPABILITIES_WITHIN + Duration::from_secs(3), "{took:?}");
        assert!(!caps.languages.iter().any(|l| l == "es"), "not answered: what the marks say");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The limit is the limit, however the program ends: one that answers and exits leaving a child holding its output
    /// (a model it started) is read and done within a moment of its end (it was 30 s); one killed at the limit too; and
    /// one that writes on and on is read no further than 64 KiB.
    #[test]
    fn a_program_is_never_waited_for_past_its_end() {
        let dir = std::env::temp_dir().join(format!("kalango-cast-pipes-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let leaves = dir.join("deixa");
        cast_core::fork::write_program(&leaves, "#!/bin/sh\necho '{\"ok\":true}'\necho '· done' >&2\nsleep 30 &\nexit 0\n").unwrap();
        let t0 = Instant::now();
        let (ok, out, err) = run_within(std::process::Command::new(&leaves).stdin(std::process::Stdio::null()), Duration::from_secs(10)).unwrap();
        assert!(t0.elapsed() < Duration::from_secs(2), "answered and gone: {:?}", t0.elapsed());
        assert!(ok && String::from_utf8_lossy(&out).contains("\"ok\":true") && String::from_utf8_lossy(&err).contains("done"));
        let hangs = dir.join("trava");
        cast_core::fork::write_program(&hangs, "#!/bin/sh\nsleep 30\n").unwrap();
        let t0 = Instant::now();
        assert!(run_within(std::process::Command::new(&hangs).stdin(std::process::Stdio::null()), Duration::from_secs(1)).is_err());
        assert!(t0.elapsed() < Duration::from_secs(2), "killed at its limit: {:?}", t0.elapsed());
        // what is still written in the pipes just after the end, within the grace, is read
        let late = dir.join("tarde");
        cast_core::fork::write_program(&late, "#!/bin/sh\necho first\n(sleep 0.05; echo late) &\nexit 0\n").unwrap();
        let (_, out, _) = run_within(std::process::Command::new(&late).stdin(std::process::Stdio::null()), Duration::from_secs(10)).unwrap();
        assert!(String::from_utf8_lossy(&out).contains("late"), "{}", String::from_utf8_lossy(&out));
        // the grace counts from the end, not the start: a program that runs 0.4 s, whose child writes 50 ms after it
        // ended, is read to that line too
        let later = dir.join("mais-tarde");
        cast_core::fork::write_program(&later, "#!/bin/sh\necho first\n(sleep 0.45; echo late) &\nsleep 0.4\nexit 0\n").unwrap();
        let (_, out, _) = run_within(std::process::Command::new(&later).stdin(std::process::Stdio::null()), Duration::from_secs(10)).unwrap();
        assert!(String::from_utf8_lossy(&out).contains("late"), "after a 0.4 s run: {}", String::from_utf8_lossy(&out));
        let floods = dir.join("enche");
        cast_core::fork::write_program(&floods, "#!/bin/sh\nhead -c 2000000 /dev/zero\n").unwrap();
        let (_, out, _) = run_within(std::process::Command::new(&floods).stdin(std::process::Stdio::null()), Duration::from_secs(10)).unwrap();
        assert_eq!(out.len(), 64 << 10, "read no further than 64 KiB, and never blocked");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A kalango-agente file that changed, whose `capacidades` does not answer in time, keeps what that path last
    /// answered (Spanish, here) — a timeout is not "no Spanish" — and is asked again later; when it answers, its
    /// answer counts (no Spanish).
    #[test]
    fn a_timeout_keeps_what_the_agent_last_answered() {
        let dir = std::env::temp_dir().join(format!("kalango-cast-caps-keep-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let bin = dir.join("agente");
        let answers = |languages: &str| {
            format!(
                "#!/bin/sh\n# kalango-agente:comando:capacidades\necho '{{\"tipo\":\"capacidades\",\"protocolos\":{{\"transcrever\":3}},\"transcrever_idiomas\":[{languages}]}}'\n"
            )
        };
        cast_core::fork::write_program(&bin, answers("\"pt\",\"en\",\"es\"")).unwrap();
        let t0 = Instant::now();
        assert!(agent_captions_at(&bin, t0).languages.iter().any(|l| l == "es"));
        // swapped for one whose `capacidades` hangs past CAPABILITIES_WITHIN (a new file: another inode)
        let hangs = dir.join("trava");
        cast_core::fork::write_program(&hangs, "#!/bin/sh\n# kalango-agente:comando:capacidades\nsleep 15\n").unwrap();
        std::fs::rename(&hangs, &bin).unwrap();
        // the worker's read at once, before anything about the new file is known (its ask has only just begun on a
        // thread of its own): what the path last answered — Spanish — not what the file's marks say
        let at_once = Instant::now();
        assert!(agent_captions_now(&bin).languages.iter().any(|l| l == "es"), "the worker's read right after the swap");
        assert!(at_once.elapsed() < Duration::from_millis(500), "and at once");
        let asked = Instant::now();
        let now = agent_captions_at(&bin, t0);
        let took = asked.elapsed();
        assert!(took >= CAPABILITIES_WITHIN, "it was asked, and timed out");
        assert!(
            took < CAPABILITIES_WITHIN + Duration::from_secs(2),
            "and the limit is the limit: {took:?} (the shell's `sleep` holds the pipes 15 s)"
        );
        assert!(now.languages.iter().any(|l| l == "es"), "the timeout keeps what was last answered");
        assert!(agent_captions_now(&bin).languages.iter().any(|l| l == "es"), "the worker's read too");
        // replaced by one that answers without Spanish: once asked (a new file), its answer counts
        let without = dir.join("sem");
        cast_core::fork::write_program(&without, answers("\"pt\",\"en\"")).unwrap();
        std::fs::rename(&without, &bin).unwrap();
        assert!(!agent_captions_at(&bin, t0).languages.iter().any(|l| l == "es"), "a real answer: no Spanish");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// What a kalango-agente translates into: what its `capacidades` lists for `traduzir`; one that only carries the
    /// mark (not answered yet), every language; one without the command, none (the chips are off and the page says why).
    #[test]
    fn the_languages_translated_into_follow_the_kalango_agente() {
        let dir = std::env::temp_dir().join(format!("kalango-cast-traduz-caps-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let t0 = Instant::now();
        let answering = dir.join("responde");
        cast_core::fork::write_program(
            &answering,
            "#!/bin/sh\n# kalango-agente:comando:capacidades\n# kalango-agente:comando:traduzir\necho '{\"tipo\":\"capacidades\",\"protocolos\":{\"transcrever\":3,\"traduzir\":1},\"traduzir_idiomas\":[\"en\",\"fr\",\"xx\"]}'\n",
        )
        .unwrap();
        assert_eq!(agent_captions_at(&answering, t0).translates, vec!["en", "fr"], "what it lists (a language the page has no name for, out)");
        let marked = dir.join("marca");
        cast_core::fork::write_program(&marked, "#!/bin/sh\n# kalango-agente:comando:traduzir\nexit 1\n").unwrap();
        assert_eq!(agent_captions_at(&marked, t0).translates.len(), TRANSLATION_LANGUAGES.len(), "the mark promises them all");
        let older = dir.join("antigo");
        cast_core::fork::write_program(
            &older,
            "#!/bin/sh\n# kalango-agente:comando:capacidades\necho '{\"tipo\":\"capacidades\",\"protocolos\":{\"transcrever\":3}}'\n",
        )
        .unwrap();
        assert!(agent_captions_at(&older, t0).translates.is_empty(), "an older one does not translate");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A caption goes to `traduzir` as JSON on its input (its text as said, the language spoken, the ones picked), from
    /// a private file gone by the time it answers; the translations come back for the languages asked for only, as text.
    #[test]
    fn a_caption_is_translated_through_the_kalango_agente() {
        let dir = std::env::temp_dir().join(format!("kalango-cast-traduz-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let (bin, seen) = (dir.join("agente"), dir.join("entrada.json"));
        cast_core::fork::write_program(
            &bin,
            format!(
                "#!/bin/sh\necho \"$*\" > '{a}.args'\ncat > '{a}'\nls '{d}/run' > '{a}.files'\necho '· iniciando o modelo local…' >&2\necho '{{\"tipo\":\"traducao\",\"gerado\":true,\"traducoes\":{{\"en\":\"What the fuck <b>is</b> this?\",\"es\":\"  \",\"de\":\"nicht gefragt\"}}}}'\n",
                a = seen.display(),
                d = dir.display()
            ),
        )
        .unwrap();
        let to = vec!["en".to_string(), "es".to_string()];
        let (texts, _) = translate_in(&dir.join("run"), &bin, "Que porra é essa?", "pt", &to).unwrap();
        assert_eq!(texts, vec![("en".to_string(), cast_core::text::escape_unsafe("What the fuck <b>is</b> this?"))], "the swearing as written");
        let input: Value = serde_json::from_str(&std::fs::read_to_string(&seen).unwrap()).unwrap();
        assert_eq!(input, json!({"texto": "Que porra é essa?", "de": "pt", "para": ["en", "es"]}));
        assert_eq!(std::fs::read_to_string(seen.with_extension("json.args")).unwrap().trim(), "--json traduzir");
        assert_eq!(std::fs::read_to_string(seen.with_extension("json.files")).unwrap().trim(), "", "the input's file was gone");
        // one that fails says why
        cast_core::fork::write_program(&bin, "#!/bin/sh\necho 'sem modelo de texto' >&2\nexit 3\n").unwrap();
        assert_eq!(translate_in(&dir.join("run"), &bin, "Olá", "pt", &to).unwrap_err(), "sem modelo de texto");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Each translation goes in its language's track next to the recording (`a.en.vtt`…) at the caption's moment, ours
    /// and owned by the recording; another program's track is never replaced (and the page is told); a failed
    /// translation writes nothing and says why.
    #[test]
    fn translations_go_in_a_track_per_language() {
        let _alone = tracks_alone();
        let dir = std::env::temp_dir().join(format!("kalango-cast-faixas-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let rec = dir.join("aula.mp4");
        std::fs::write(&rec, b"").unwrap();
        let kept = Kept { id: "7-42".into(), path: rec.clone(), at_s: 12.0, len_s: 4.0, spoken: THEN };
        let job = |text: &str| TranslateJob {
            text: text.into(),
            from: "pt".into(),
            to: vec!["en".into(), "fr".into()],
            kept: Some(kept.clone()),
            main: None,
        };
        let answer = |t: &str, to: &[String]| -> Result<Translated, String> {
            Ok((to.iter().map(|l| (l.clone(), format!("{l}: {t}"))).collect(), Duration::from_millis(300)))
        };
        CUES.lock().unwrap().clear();
        let done = translate_job_with(job("olá"), true, answer);
        assert_eq!(done.texts.len(), 2);
        assert!(done.error.is_none() && done.unsaved.is_none());
        translate_job_with(job("tchau"), true, answer);
        for l in ["en", "fr"] {
            let (id, cues) = read_vtt(&std::fs::read_to_string(vtt_path_for(&rec, Some(l))).unwrap()).unwrap();
            assert_eq!(id, "7-42");
            assert_eq!(
                cues,
                vec![Cue { start: 12.0, end: 16.0, text: format!("{l}: olá") }, Cue { start: 12.0, end: 16.0, text: format!("{l}: tchau") }]
            );
        }
        assert_eq!(vtt_path_for(&rec, Some("en")), dir.join("aula.en.vtt"));
        // another program's German track stays, and the page hears why
        std::fs::write(vtt_path_for(&rec, Some("de")), b"WEBVTT\n\n1\n00:00:00.000 --> 00:00:02.000\nnicht unseres\n").unwrap();
        let theirs = TranslateJob { text: "x".into(), from: "pt".into(), to: vec!["de".into()], kept: Some(kept.clone()), main: None };
        let done = translate_job_with(theirs, true, answer);
        assert!(done.unsaved.is_some_and(|w| w.contains("aula.de.vtt")));
        assert!(std::fs::read_to_string(vtt_path_for(&rec, Some("de"))).unwrap().contains("nicht unseres"));
        // the tracks off (".vtt file with the recording" unticked): shown, never written
        std::fs::remove_file(vtt_path_for(&rec, Some("en"))).unwrap();
        CUES.lock().unwrap().clear();
        translate_job_with(job("de novo"), false, answer);
        assert!(!vtt_path_for(&rec, Some("en")).exists());
        let failed = translate_job_with(job("x"), true, |_, _| Err("sem modelo".into()));
        assert!(failed.texts.is_empty() && failed.error.is_some_and(|e| e.contains("sem modelo")));
        CUES.lock().unwrap().clear();
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A piece's person is the voice that spoke most of it, the people named in the order their voices became sure (5 s
    /// of speech); a voice with less is nobody yet (it may be a stray segment).
    #[test]
    fn people_are_named_in_the_order_their_voices_are_sure() {
        VOICES.with(|v| *v.borrow_mut() = Voices::default());
        let t = |speaker, from_s, to_s| SpeakerTurn { speaker, from_s, to_s };
        assert_eq!(heard_voices(&[t(0, 10.0, 11.0), t(1, 11.2, 14.0)], &[2000, 6000, 0, 0]), Some(1), "voice 1 is sure first");
        assert_eq!(heard_voices(&[t(0, 14.5, 17.5)], &[5200, 6000, 0, 0]), Some(2), "then voice 0");
        assert_eq!(heard_voices(&[t(2, 18.0, 19.0)], &[5200, 6000, 1000, 0]), None, "a voice heard 1 s is nobody yet");
        assert_eq!(heard_voices(&[], &[5200, 6000, 1000, 0]), None);
        let now = cast_core::clock::monotonic_ns() as f64 / 1e9;
        heard_voices(&[t(1, now - 30.0, now - 20.0), t(1, now - 500.0, now - 499.0)], &[5200, 6000, 1000, 0]);
        let shown = speakers_now(120.0);
        assert_eq!(shown.len(), 2);
        let first = &shown[0];
        assert_eq!(first.0, 1);
        assert!(
            first.1.len() == 1 && first.1.iter().all(|(from, to)| *from <= 120.0 + 10.0 && to < from),
            "the last 2 minutes, as seconds ago: {first:?}"
        );
        VOICES.with(|v| *v.borrow_mut() = Voices::default());
    }

    /// The real kalango-agente and text model translate a caption (`KALANGO_AGENTE`, the model installed).
    #[test]
    #[ignore = "needs the real kalango-agente and LFM3 1.7B"]
    fn the_local_model_translates_a_caption() {
        let bin = transcriber().expect("kalango-agente");
        let to = vec!["en".to_string(), "es".to_string(), "fr".to_string()];
        let (texts, took) = translate(&bin, "e o borrow checker garante isso em tempo de compilação.", "pt", &to).unwrap();
        eprintln!("{texts:?} in {took:?}");
        assert_eq!(texts.iter().map(|(l, _)| l.as_str()).collect::<Vec<_>>(), vec!["en", "es", "fr"]);
        assert!(texts[0].1.to_lowercase().contains("borrow checker"), "{texts:?}");
    }

    /// The caption worker never waits for `capacidades`: with a kalango-agente that hangs on it, what the file's marks
    /// say comes at once, `capacidades` is asked once on a thread of its own (a second look meanwhile does not ask
    /// again), and an answer it gives later is used.
    #[test]
    fn the_worker_never_waits_for_capabilities() {
        let dir = std::env::temp_dir().join(format!("kalango-cast-caps-async-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let (bin, asked) = (dir.join("agente"), dir.join("asked"));
        // the first `capacidades` hangs 3 s and then answers (Spanish); the confidence mark is in the file
        let body = format!(
            "#!/bin/sh\n# kalango-agente:comando:capacidades\n# kalango-agente:transcrever:confianca\necho x >> '{a}'\nsleep 3\n\
             echo '{{\"tipo\":\"capacidades\",\"protocolos\":{{\"transcrever\":3}},\"transcrever_idiomas\":[\"pt\",\"en\",\"es\"]}}'\n",
            a = asked.display()
        );
        cast_core::fork::write_program(&bin, body).unwrap();
        // (on a thread of the test's own: a call that waited, or locked up, fails here instead of hanging the tests)
        let (tx, rx) = std::sync::mpsc::channel();
        let b = bin.clone();
        std::thread::spawn(move || {
            let _ = tx.send((agent_captions_now(&b), agent_captions_now(&b)));
        });
        let (first, second) = rx.recv_timeout(Duration::from_millis(1500)).expect("at once, never waiting for `capacidades`");
        assert!(first.says_how_sure && second.says_how_sure, "the mark in the file");
        assert!(!first.languages.iter().any(|l| l == "es"), "Spanish not yet known");
        let end = Instant::now() + Duration::from_secs(10);
        while !agent_captions_now(&bin).languages.iter().any(|l| l == "es") {
            assert!(Instant::now() < end, "the answer is used when it comes");
            std::thread::sleep(Duration::from_millis(50));
        }
        assert_eq!(std::fs::read_to_string(&asked).unwrap().lines().count(), 1, "asked once, on a thread of its own");
        // and through the worker's own path: a piece is transcribed at once while a new kalango-agente's `capacidades`
        // hangs
        let slow = dir.join("lento");
        cast_core::fork::write_program(
            &slow,
            "#!/bin/sh\n# kalango-agente:comando:capacidades\n# kalango-agente:transcrever:confianca\n\
             [ \"$2\" = capacidades ] && { sleep 5; exit 1; }\ncat > /dev/null\necho '{\"texto\":\"olá\",\"confianca\":0.9}'\n",
        )
        .unwrap();
        let (tx, rx) = std::sync::mpsc::channel();
        let (pieces, s2) = (dir.join("pieces"), slow.clone());
        std::thread::spawn(move || {
            let _ = tx.send(transcribe_declared(&pieces, &s2, &speech(), "pt"));
        });
        let (text, _, sure) = rx.recv_timeout(Duration::from_secs(3)).expect("the piece at once").unwrap();
        assert_eq!((text.as_deref(), sure.map(|s| s.mean)), (Some("olá"), Some(0.9)), "its confidence by the mark");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// [`the_page_never_asks_for_more_than_the_window_now`] on every run of the tests, on a private display.
    #[test]
    fn the_page_never_asks_for_more_than_the_window() {
        crate::on_private_display("captions::tests::the_page_never_asks_for_more_than_the_window_now");
    }

    /// The page lays itself out for the window's width, as the Audio page and the scene editor do: from a narrow window
    /// to the design's, it asks for no more than the window has beside the rail (64 px), its columns going under one
    /// another and the styles onto more lines (round of the screens: at 1000 px it scrolled sideways, the four styles in
    /// a row holding it 1300 px wide); at the design's width (1920 px) it is as drawn: three columns, the four styles in
    /// a row.
    #[test]
    #[ignore = "needs a display (headless: xvfb-run -a)"]
    fn the_page_never_asks_for_more_than_the_window_now() {
        use gtk::prelude::*;
        // in Portuguese, the longer texts (this test runs alone in its own process: `on_private_display`, which starts it
        // in English; set before the first text is looked up)
        // SAFETY: no other thread reads the environment meanwhile
        unsafe { std::env::set_var("LANGUAGE", "pt_BR") };
        crate::gtk_thread::on_gtk(|| {
            let _t = crate::gtk_thread::PageTest::new("captions-width");
            let ctx = gtk::glib::MainContext::default();
            let spin = |secs: f64| {
                let t0 = Instant::now();
                while t0.elapsed().as_secs_f64() < secs {
                    ctx.iteration(false);
                    std::thread::sleep(Duration::from_millis(5));
                }
            };
            fn find(w: &gtk::Widget, name: &str) -> Option<gtk::Widget> {
                if w.widget_name() == name {
                    return Some(w.clone());
                }
                let mut c = w.first_child();
                while let Some(x) = c {
                    if let Some(f) = find(&x, name) {
                        return Some(f);
                    }
                    c = x.next_sibling();
                }
                None
            }
            let page = super::page(&gtk::Switch::new());
            // (in a window, with no size of its own: the page is given each width below)
            let window = gtk::Window::new();
            window.set_child(Some(&page));
            let mut rows_of_styles = Vec::new();
            for width in [560, 640, 800, 999, 1000, 1100, 1300, 1499, 1500, 1700, 1920] {
                crate::ui::widgets::set_window_width(width);
                let room = width - 64;
                let (min_w, _, _, _) = page.measure(gtk::Orientation::Horizontal, -1);
                assert!(min_w <= room, "a {width} px window: the page asks for {min_w} px of the {room} beside the rail");
                // laid out in that room (given to it: the private display's screen is narrower than the widest
                // windows): the four styles on as many lines as it takes
                let (min_h, _, _, _) = page.measure(gtk::Orientation::Vertical, room);
                page.size_allocate(&gtk::Allocation::new(0, 0, room, min_h), -1);
                spin(0.05);
                assert!(page.width() <= room, "{width}: laid out {} px wide in {room}", page.width());
                let tops: std::collections::BTreeSet<i32> = ["cap-style-band", "cap-style-outline", "cap-style-word", "cap-style-top"]
                    .iter()
                    .map(|n| {
                        let b = find(page.upcast_ref(), n).expect(n);
                        b.compute_point(&page, &gtk::graphene::Point::new(0.0, 0.0)).expect("on the page").y() as i32
                    })
                    .collect();
                rows_of_styles.push((width, tops.len()));
                if width == 1920 {
                    // the three columns side by side: the delay beside the picture, the spoken language beside the delay
                    let x = |n: &str| {
                        let w = find(page.upcast_ref(), n).expect(n);
                        let p = w.compute_point(&page, &gtk::graphene::Point::new(0.0, 0.0)).expect("on the page");
                        (p.x() as i32, p.y() as i32, w.width())
                    };
                    let (styles, delay, spoken) = (x("cap-styles"), x("cap-delay-panel"), x("pt"));
                    assert!(delay.0 >= styles.0 + styles.2 && spoken.0 > delay.0 + delay.2, "{styles:?} {delay:?} {spoken:?}");
                    assert!(delay.1 < styles.1 && spoken.1 < styles.1, "side by side, at the top: {styles:?} {delay:?} {spoken:?}");
                }
            }
            window.set_child(None::<&gtk::Widget>);
            window.close();
            // as drawn at the design's width (1920 px); on more lines where the window is narrower, never fewer than two
            // styles a line (the picture is never left a strip beside the other columns)
            assert_eq!(rows_of_styles.last(), Some(&(1920, 1)), "{rows_of_styles:?}");
            assert!(rows_of_styles.iter().any(|(_, rows)| *rows > 1), "{rows_of_styles:?}");
            assert!(rows_of_styles.iter().all(|(_, rows)| *rows <= 2), "{rows_of_styles:?}");
        });
    }

    /// The 20th critic's: Spanish picked stays picked across several looks while the kalango-agente has it; the
    /// kalango-agente removed, the page goes back to Portuguese; a Spanish one back at the same path turns the button on
    /// again, and the choice stays Portuguese until picked again.
    #[test]
    #[ignore = "needs a display"]
    fn spanish_stays_picked_while_the_agent_has_it_and_falls_back_when_it_goes() {
        use gtk::prelude::*;
        crate::gtk_thread::on_gtk(|| {
            // (its own choices from a first start, and the kalango-agente put back however it ends)
            let t = crate::gtk_thread::PageTest::new("spanish-stays");
            let dir = t.dir().to_path_buf();
            let agent = |name: &str, languages: &str| {
                let p = dir.join(name);
                let caps = format!("{{\"tipo\":\"capacidades\",\"protocolos\":{{\"transcrever\":3}}{languages}}}");
                cast_core::fork::write_program(&p, format!("#!/bin/sh\n# kalango-agente:comando:capacidades\necho '{caps}'\n")).unwrap();
                p
            };
            let ctx = gtk::glib::MainContext::default();
            let spin = |secs: f64| {
                let t0 = Instant::now();
                while t0.elapsed().as_secs_f64() < secs {
                    ctx.iteration(false);
                    std::thread::sleep(Duration::from_millis(5));
                }
            };
            fn find(w: &gtk::Widget, name: &str) -> Option<gtk::Widget> {
                if w.widget_name() == name {
                    return Some(w.clone());
                }
                let mut c = w.first_child();
                while let Some(x) = c {
                    if let Some(f) = find(&x, name) {
                        return Some(f);
                    }
                    c = x.next_sibling();
                }
                None
            }
            let bin = agent("com", ",\"transcrever_idiomas\":[\"pt\",\"en\",\"es\"]");
            t.use_agente(&bin);
            let page = super::page(&mic_on());
            spin(1.5);
            let es = find(page.upcast_ref(), "es").expect("the Español button");
            let pt = find(page.upcast_ref(), "pt").expect("the Português button");
            assert!(es.is_sensitive(), "on");
            es.downcast_ref::<gtk::Button>().unwrap().emit_clicked();
            spin(4.5);
            assert!(es.has_css_class("on") && !pt.has_css_class("on"), "Spanish stays picked across four looks while the agent has it");
            assert!(es.is_sensitive());
            // swapped for one whose `capacidades` hangs past its 10 s: a timeout is not "no Spanish" — still on, still
            // picked (what the path last answered is kept)
            let hangs = dir.join("trava");
            cast_core::fork::write_program(&hangs, "#!/bin/sh\n# kalango-agente:comando:capacidades\nsleep 15\n").unwrap();
            std::fs::rename(&hangs, &bin).unwrap();
            spin(13.0);
            assert!(es.is_sensitive() && es.has_css_class("on") && !pt.has_css_class("on"), "a timeout keeps Spanish on and picked");
            // the kalango-agente removed: back to Portuguese
            std::fs::remove_file(&bin).unwrap();
            spin(2.5);
            assert!(!es.is_sensitive(), "gone: off");
            assert!(pt.has_css_class("on") && !es.has_css_class("on"), "gone: back to Portuguese");
            // a Spanish one back at the same path: on again, the choice stays Portuguese
            agent("com", ",\"transcrever_idiomas\":[\"pt\",\"en\",\"es\"]");
            spin(2.5);
            assert!(es.is_sensitive(), "back: on again");
            assert!(pt.has_css_class("on"), "the choice stays Portuguese until picked again");
            drop(page);
        });
    }

    /// The page's "Español": off, with the reason shown, for a kalango-agente that does not say it transcribes in
    /// Spanish; on for one that says so (the page looks at the one the app would use).
    #[test]
    #[ignore = "needs a display: DISPLAY (the page is built)"]
    fn the_spanish_choice_follows_the_kalango_agente() {
        use gtk::prelude::*;
        crate::gtk_thread::on_gtk(|| {
            // (its own choices from a first start, and the kalango-agente put back however it ends)
            let t = crate::gtk_thread::PageTest::new("spanish-page");
            let dir = t.dir().to_path_buf();
            let agent = |name: &str, languages: &str| {
                let p = dir.join(name);
                let caps = format!("{{\"tipo\":\"capacidades\",\"protocolos\":{{\"transcrever\":3}}{languages}}}");
                cast_core::fork::write_program(&p, format!("#!/bin/sh\n# kalango-agente:comando:capacidades\necho '{caps}'\n")).unwrap();
                p
            };
            let ctx = gtk::glib::MainContext::default();
            let spin = |secs: f64| {
                let t0 = Instant::now();
                while t0.elapsed().as_secs_f64() < secs {
                    ctx.iteration(false);
                    std::thread::sleep(Duration::from_millis(5));
                }
            };
            fn find(w: &gtk::Widget, name: &str) -> Option<gtk::Widget> {
                if w.widget_name() == name {
                    return Some(w.clone());
                }
                let mut c = w.first_child();
                while let Some(x) = c {
                    if let Some(f) = find(&x, name) {
                        return Some(f);
                    }
                    c = x.next_sibling();
                }
                None
            }
            fn shown(w: &gtk::Widget, text: &str) -> bool {
                if w.downcast_ref::<gtk::Label>().is_some_and(|l| l.text() == text && l.is_visible()) {
                    return true;
                }
                let mut c = w.first_child();
                while let Some(x) = c {
                    if shown(&x, text) {
                        return true;
                    }
                    c = x.next_sibling();
                }
                false
            }
            let why = tr("This kalango-agente does not transcribe in Spanish: update it.");
            // `capacidades` that hangs: off at once and while it hangs (never clickable before it answered)
            let hangs = dir.join("trava");
            cast_core::fork::write_program(&hangs, "#!/bin/sh\n# kalango-agente:comando:capacidades\nsleep 30\n").unwrap();
            t.use_agente(&hangs);
            let page = super::page(&mic_on());
            let es = find(page.upcast_ref(), "es").expect("the Español button");
            assert!(!es.is_sensitive(), "off at once");
            spin(2.0);
            assert!(!es.is_sensitive(), "off while `capacidades` hangs");
            drop(page);
            // one without Spanish, updated in place to one with it: the page looks again and turns it on
            let updated = agent("atualizado", ",\"transcrever_idiomas\":[\"pt\",\"en\"]");
            t.use_agente(&updated);
            let page = super::page(&mic_on());
            spin(1.5);
            let es = find(page.upcast_ref(), "es").expect("the Español button");
            assert!(!es.is_sensitive(), "off: it does not say Spanish");
            std::thread::sleep(Duration::from_millis(1100));
            agent("atualizado", ",\"transcrever_idiomas\":[\"pt\",\"en\",\"es\"]");
            spin(4.0);
            assert!(es.is_sensitive(), "looked at again: on");
            // Spanish picked, then the file swapped for one without Spanish — renamed over it with the same length and
            // time, so only its inode tells it is another: the page looks again, turns it off and goes back to Portuguese
            es.downcast_ref::<gtk::Button>().unwrap().emit_clicked();
            assert!(es.has_css_class("on"));
            let other = agent("trocado", ",\"transcrever_idiomas\":[\"pt\",\"en\",\"xx\"]");
            let meta = std::fs::metadata(&updated).unwrap();
            assert_eq!(std::fs::metadata(&other).unwrap().len(), meta.len(), "the same length");
            std::fs::File::options().write(true).open(&other).unwrap().set_modified(meta.modified().unwrap()).unwrap();
            std::fs::rename(&other, &updated).unwrap();
            spin(4.0);
            assert!(!es.is_sensitive(), "swapped for one without Spanish: off");
            assert!(!es.has_css_class("on"), "not picked");
            let pt = find(page.upcast_ref(), "pt").expect("the Português button");
            assert!(pt.has_css_class("on"), "back to Portuguese");
            drop(page);
            for (name, languages, on) in [
                ("sem-espanhol", ",\"transcrever_idiomas\":[\"pt\",\"en\"]", false),
                ("com-espanhol", ",\"transcrever_idiomas\":[\"pt\",\"en\",\"es\"]", true),
            ] {
                let bin = agent(name, languages);
                t.use_agente(&bin);
                let page = super::page(&mic_on());
                spin(2.0);
                let es = find(page.upcast_ref(), "es").expect("the Español button");
                assert_eq!(es.is_sensitive(), on, "{name}");
                assert_eq!(shown(page.upcast_ref(), why), !on, "{name}: the reason is shown when it is off");
                drop(page);
                spin(0.2);
            }
        });
    }

    /// `capacidades` that does not answer (here: it fails the first time) is asked again after its wait, twice as long
    /// after each failure; an answer is kept for the file (asked once). Spanish and the confidence come as soon as it
    /// answers, not when the file changes.
    #[test]
    fn capabilities_that_failed_are_asked_again_later() {
        let dir = std::env::temp_dir().join(format!("kalango-cast-caps-retry-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let (bin, count) = (dir.join("agente"), dir.join("asked"));
        // fails while fewer than two lines were written before this one: the first two calls fail, then it answers
        let body = format!(
            "#!/bin/sh\n# kalango-agente:comando:capacidades\necho x >> '{c}'\n[ $(wc -l < '{c}') -le 2 ] && exit 1\n\
             echo '{{\"tipo\":\"capacidades\",\"protocolos\":{{\"transcrever\":3}},\"transcrever_idiomas\":[\"pt\",\"en\",\"es\"]}}'\n",
            c = count.display()
        );
        cast_core::fork::write_program(&bin, body).unwrap();
        let asked = || std::fs::read_to_string(&count).map_or(0, |t| t.lines().count());
        let t0 = Instant::now();
        let es = |at: Instant| agent_captions_at(&bin, at).languages.iter().any(|l| l == "es");
        assert!(!es(t0), "the first answer failed: what the marks say");
        assert!(!es(t0 + Duration::from_secs(5)) && asked() == 1, "not asked again before its wait");
        assert!(!es(t0 + CAPABILITIES_RETRY_FIRST) && asked() == 2, "asked again after 15 s: it failed again");
        assert!(!es(t0 + CAPABILITIES_RETRY_FIRST * 2) && asked() == 2, "the next wait is twice as long");
        assert!(es(t0 + CAPABILITIES_RETRY_FIRST * 3) && asked() == 3, "asked again: it answers, and Spanish is there");
        assert!(agent_captions_at(&bin, t0 + CAPABILITIES_RETRY_FIRST * 3).says_how_sure);
        assert!(es(t0 + Duration::from_secs(86_400)) && asked() == 3, "an answer is kept: never asked again");
        // one that never answers: 15 s, then twice as long each time, and never more than 10 min between two asks
        let never = dir.join("nunca");
        cast_core::fork::write_program(
            &never,
            format!("#!/bin/sh\n# kalango-agente:comando:capacidades\necho x >> '{}'\nexit 1\n", dir.join("never").display()),
        )
        .unwrap();
        let tries = || std::fs::read_to_string(dir.join("never")).map_or(0, |t| t.lines().count());
        let (mut at, mut wait) = (t0, CAPABILITIES_RETRY_FIRST);
        agent_captions_at(&never, at);
        for n in 2..=10 {
            agent_captions_at(&never, at + wait - Duration::from_secs(1));
            assert_eq!(tries(), n - 1, "not before its wait ({wait:?})");
            at += wait;
            agent_captions_at(&never, at);
            assert_eq!(tries(), n, "asked when its wait is over ({wait:?})");
            wait = (wait * 2).min(CAPABILITIES_RETRY_MOST);
        }
        assert_eq!(wait, CAPABILITIES_RETRY_MOST, "the wait has reached its ceiling: 10 min");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Through the path the worker uses: an answer's confidence fields count only when the kalango-agente says it has
    /// them; the same answer from one that does not say so is judged as before (no confidence).
    #[test]
    fn confidence_counts_only_from_a_kalango_agente_that_declares_it() {
        let dir = std::env::temp_dir().join(format!("kalango-cast-declared-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let answer = r#"{"tipo":"transcricao","texto":"O nosso foco é a justiça e a paz","confianca":0.31,"prob_minima":0.02,"cortada":false}"#;
        let agent = |name: &str, mark: &str| {
            let p = dir.join(name);
            cast_core::fork::write_program(&p, format!("#!/bin/sh\n{mark}\ncat > /dev/null\necho '{answer}'\n")).unwrap();
            p
        };
        let silent = agent("sem-marca", "");
        let declared = agent("declara", "# kalango-agente:transcrever:confianca");
        let pieces = dir.join("pieces");
        let (text, _, sure) = transcribe_declared(&pieces, &silent, &speech(), "pt").unwrap();
        assert_eq!((text.as_deref(), sure), (Some("O nosso foco é a justiça e a paz"), None), "not declared: ignored");
        let (_, _, sure) = transcribe_declared(&pieces, &declared, &speech(), "pt").unwrap();
        assert_eq!(sure, Some(Sure { mean: 0.31, least: Some(0.02), cut: false }), "declared: used");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Every spelling or ending that counts for one language ([`SPELLINGS`]) is rare in the other two: over the 3 000
    /// most common words of each (tests-data/palavras-comuns-pt-en-es.tsv), it fires on at most 0.5% of another one's,
    /// counted plainly and weighted by how common each word is (its rank's inverse), and more often on its own
    /// language's than on any other's. "ie" fired on 2.9% of the English words (friend, believe, cities) and 0.8% of the
    /// Portuguese (cliente, ambiente); "ue" on 0.6% of English by weight (true, blue, value).
    #[test]
    fn every_spelling_is_rare_in_the_other_languages() {
        let mut words: [Vec<&str>; 3] = Default::default();
        for line in include_str!("../tests-data/palavras-comuns-pt-en-es.tsv").lines().filter(|l| !l.starts_with('#')) {
            let (l, w) = line.split_once('\t').unwrap();
            words[LANGUAGES.iter().position(|x| *x == l).unwrap()].push(w);
        }
        assert!(words.iter().all(|w| w.len() >= 3000), "{:?}", words.iter().map(Vec::len).collect::<Vec<_>>());
        let mut wrong = Vec::new();
        for (name, lang, has) in SPELLINGS {
            let share = |l: usize| {
                let ws = &words[l];
                let plain = ws.iter().filter(|w| has(w)).count() as f64 / ws.len() as f64 * 100.0;
                let all: f64 = (1..=ws.len()).map(|r| 1.0 / r as f64).sum();
                let weighted = ws.iter().enumerate().filter(|(_, w)| has(w)).map(|(r, _)| 1.0 / (r + 1) as f64).sum::<f64>() / all * 100.0;
                (plain, weighted)
            };
            let own = share(lang);
            for other in (0..3).filter(|o| *o != lang) {
                let (plain, weighted) = share(other);
                if plain > 0.5 || weighted > 0.5 || plain >= own.0 {
                    let some: Vec<&&str> = words[other].iter().filter(|w| has(w)).take(6).collect();
                    wrong.push(format!("{name} ({}): {:.2}% / {:.2}% of {} {some:?}", LANGUAGES[lang], plain, weighted, LANGUAGES[other]));
                }
            }
        }
        assert!(wrong.is_empty(), "{}", wrong.join("\n"));
    }

    /// Each piece of the language score on its own: a word two or three languages have counts for every one of them
    /// ("dos" once counted only for Portuguese: "El teléfono sonó dos veces." was neutral), and each spelling or ending
    /// of one language counts for that one (none of these words is in the lists: only the spelling tells).
    #[test]
    fn each_shared_word_and_each_spelling_counts_for_its_languages() {
        let of = |t: &str| {
            let s = language_scores(t);
            LANGUAGES.iter().zip(s).filter(|(_, v)| *v > 0.0).map(|(l, _)| *l).collect::<Vec<_>>()
        };
        for (t, langs) in [
            ("a", &["pt", "en", "es"][..]),
            ("no", &["pt", "en", "es"]),
            ("me", &["pt", "en", "es"]),
            ("dos", &["pt", "es"]),
            ("como", &["pt", "es"]),
            ("para", &["pt", "es"]),
            ("o", &["pt", "es"]),
            ("todos", &["pt", "es"]),
            ("da", &["pt", "es"]),
            ("mas", &["pt"]),
            ("e", &["pt"]),
            ("as", &["pt", "en"]),
            ("son", &["en", "es"]),
            // Portuguese: the past, nh and lh, the gerund, ç ã õ ê ô à
            ("comprei", &["pt"]),
            ("chegou", &["pt"]),
            ("comeu", &["pt"]),
            ("vinho", &["pt"]),
            ("olho", &["pt"]),
            ("dormindo", &["pt"]),
            ("coração", &["pt"]),
            ("felicidade", &["pt"]),
            ("possível", &["pt"]),
            ("ninguém", &["pt"]),
            // Spanish: -dad, -ía after a consonant, ñ, -ión, ll at the start, ¿ ¡ — not "ie"/"ue", which Portuguese
            // and English have too
            ("felicidad", &["es"]),
            ("tenían", &["es"]),
            ("saía", &[]),
            ("caía", &[]),
            ("leyendo", &[]),
            ("cliente", &[]),
            ("friend", &[]),
            ("true", &[]),
            ("niño", &["es"]),
            ("canción", &["es"]),
            ("llave", &["es"]),
            ("¿ok?", &["es"]),
            ("¡ok!", &["es"]),
            // English: a consonant and y at the end, th, w, an apostrophe
            ("happy", &["en"]),
            ("bath", &["en"]),
            ("window", &["en"]),
            ("don't", &["en"]),
            // nothing
            ("ok", &[]),
            ("you", &["en"]),
        ] {
            assert_eq!(of(t), langs, "{t}");
        }
    }

    /// The same sentence in Portuguese, English and Spanish (tests-data/frases-pt-en-es.tsv: everyday sentences, and
    /// answers the voice model gave asked for Spanish, often the second in English): each is told to be in its own
    /// language, and each leans to its own against the others. "Mi hermana estudia medicina en una universidad de
    /// Barcelona." / "My sister studies medicine at a university in Barcelona." used to be "not clear" both (two of
    /// eighteen words needed), and the translation went unseen.
    #[test]
    fn a_language_is_told_by_its_small_words_and_spellings() {
        // ours (everyday sentences, and pairs the model gave), the 18th critic's 56 short ones and the 19th critic's 50
        // (many with "ie" and "ue" in Portuguese and English): each leans to its own language against both others, and
        // is never told to be in another (a short one may be "not clear")
        let data = [
            include_str!("../tests-data/frases-pt-en-es.tsv"),
            include_str!("../tests-data/frases-curtas-pt-en-es.tsv"),
            include_str!("../tests-data/frases-ie-ue-pt-en-es.tsv"),
        ]
        .concat();
        let (mut told, mut clear, mut wrong) = (0, 0, Vec::new());
        for line in data.lines().filter(|l| !l.starts_with('#') && !l.trim().is_empty()) {
            let three: Vec<&str> = line.split('\t').collect();
            assert_eq!(three.len(), 3, "{line}");
            for (l, text) in LANGUAGES.iter().zip(&three).filter(|(_, t)| **t != "-") {
                let said = language_of(text);
                if said.is_some_and(|s| s != *l) || LANGUAGES.iter().filter(|o| *o != l).any(|o| leaning(text, l) <= 0.0 || leaning(text, o) >= 0.0) {
                    wrong.push(format!("{l} {text} {:?} told {said:?}", language_scores(text)));
                }
                clear += usize::from(said.is_some());
                told += 1;
            }
        }
        assert!(wrong.is_empty(), "{} of {told}:\n{}", wrong.len(), wrong.join("\n"));
        assert!(told >= 550 && clear * 10 >= told * 8, "{told} sentences, {clear} clear");
        // and the 19th critic's sentences in one language, Portuguese and English full of "cliente", "ambiente",
        // "friend", "true", "blue" (once 8 of 20 Portuguese ones were told Spanish): never told another language, never
        // behind another ("Fique quieto, por favor." has no word only Portuguese has but "fique": even), and most lean
        // to their own
        let (mut n, mut even) = (0, Vec::new());
        for line in include_str!("../tests-data/frases-ie-ue-pt-en.tsv").lines().filter(|l| !l.starts_with('#') && !l.trim().is_empty()) {
            let (l, text) = line.split_once('\t').unwrap();
            assert!(language_of(text).is_none_or(|s| s == l), "{text}: told {:?}", language_of(text));
            assert!(leaning(text, l) >= 0.0, "{text}: {:?}", language_scores(text));
            n += 1;
            if leaning(text, l) == 0.0 {
                even.push(text);
            }
        }
        assert!(n >= 56 && even.len() * 10 <= n, "{} of {n} even: {even:?}", even.len());
        // a contraction is one word: "I'm coming." is two words, never a translation
        assert_eq!(words_of("I'm coming."), ["i'm", "coming"]);
        assert_eq!(words_of("Don't, they're 'here'."), ["don't", "they're", "here"]);
        // what is not clear stays so: a single word, a stock phrase, a name
        for t in ["Okay.", "Barcelona.", "Sim.", "Gracias.", "Show!", "Hmm."] {
            assert_eq!(language_of(t), None, "{t}");
        }
        // and a translation is seen by the answers' leanings even where one alone is not clear
        let unclear = Hearing { boosted: true, ..SURE };
        let es = "Mi hermana estudia medicina en una universidad de Barcelona.";
        let en = "My sister studies medicine at a university in Barcelona.";
        let mut answers = [(es, 0.97), (en, 0.95), (es, 0.96)].into_iter();
        let r = caption_of(&speech(), unclear, "es", |_| {
            let (t, m) = answers.next().unwrap();
            Ok((Some(t.to_string()), Duration::ZERO, Some(Sure { mean: m, least: None, cut: false })))
        })
        .unwrap();
        assert_eq!(r.0.as_deref(), Some(es), "the English one is a translation: the third try decides");
        // one or two words are no translation: "Ya voy." / "a vos." agree as they did
        let mut answers = [("Ya voy.", 0.93), ("a vos.", 0.81)].into_iter();
        let r = caption_of(&speech(), unclear, "es", |_| {
            let (t, m) = answers.next().unwrap_or(("", 0.4));
            Ok(((!t.is_empty()).then(|| t.to_string()), Duration::ZERO, Some(Sure { mean: m, least: None, cut: false })))
        })
        .unwrap();
        assert_eq!(r.0.as_deref(), Some("Ya voy."));
    }

    /// The language asked for reaches the kalango-agente in every variable a locale is read from, LANGUAGE first (it
    /// wins over LC_ALL in gettext's order, and a session's "LANGUAGE=pt_BR:en" used to); none is left from the
    /// session's.
    #[test]
    fn the_language_asked_for_is_pinned_in_every_locale_variable() {
        let dir = std::env::temp_dir().join(format!("kalango-cast-pinned-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let bin = dir.join("agente");
        let body =
            "cat > /dev/null\nprintf '{\"tipo\":\"transcricao\",\"texto\":\"%s %s %s %s\"}\\n' \"$LANGUAGE\" \"$LC_ALL\" \"$LC_MESSAGES\" \"$LANG\"";
        cast_core::fork::write_program(&bin, format!("#!/bin/sh\n{body}\n")).unwrap();
        for (language, locale) in [("es", "es_ES.UTF-8"), ("en", "en_US.UTF-8"), ("pt", "pt_BR.UTF-8")] {
            let (text, _, _) = transcribe_in(&dir.join("pieces"), &bin, &speech(), language).unwrap();
            assert_eq!(text.as_deref(), Some([locale; 4].join(" ").as_str()), "{language}");
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// An answer in another language than the one asked for is a translation, not a second hearing: it never vetoes
    /// the right one (LFM3-Audio, asked for Spanish, often gives the second cut in English: "El partido se suspendió por
    /// la lluvia." / "The match was suspended because of the rain."). One more try on a later cut decides; when that
    /// is a translation too, a confident answer in the language asked for stands.
    #[test]
    fn a_translated_answer_is_no_answer() {
        let unclear = Hearing { boosted: true, ..SURE };
        let piece = speech();
        let es = "El partido se suspendió por la lluvia en el segundo tiempo.";
        let en = "The match was suspended because of the rain in the second half.";
        let cuts = std::cell::RefCell::new(Vec::new());
        let run = |answers: Vec<(&'static str, f32)>| {
            let calls = std::cell::Cell::new(0);
            let mut it = answers.into_iter();
            cuts.borrow_mut().clear();
            let r = caption_of(&piece, unclear, "es", |p| {
                calls.set(calls.get() + 1);
                cuts.borrow_mut().push(piece.len() - p.len());
                let (t, m) = it.next().unwrap_or(("", 0.9));
                Ok(((!t.is_empty()).then(|| t.to_string()), Duration::ZERO, Some(Sure { mean: m, least: None, cut: false })))
            })
            .unwrap()
            .0;
            (r, calls.get())
        };
        // the second in English, the third in Spanish and agreeing: the Spanish one
        assert_eq!(run(vec![(es, 0.7), (en, 0.9), (es, 0.9)]), (Some(es.to_string()), 3));
        // each try on its own cut: the whole piece, from 250 ms, from 500 ms
        let ms = |n: usize| n / CHANNELS * 1000 / RATE;
        assert_eq!(cuts.borrow().iter().map(|n| ms(*n)).collect::<Vec<_>>(), [0, 250, 500], "the third try on a later cut");
        // second and third in English: the first, confident and long enough, stands
        assert_eq!(run(vec![(es, 0.9), (en, 0.9), (en, 0.9)]), (Some(es.to_string()), 3));
        // …but not one the model was not sure enough of
        assert_eq!(run(vec![(es, 0.7), (en, 0.9), (en, 0.9)]).0, None);
        // nor when the third says something else in Spanish: every other answer counts, not only the second
        let other = "Los niños hicieron un castillo de arena enorme en la playa.";
        assert_eq!(run(vec![(es, 0.9), (en, 0.9), (other, 0.9)]), (None, 3), "the third vetoes");
        // the first a translation, the second and third agreeing in Spanish: the Spanish caption
        assert_eq!(run(vec![(en, 0.9), (es, 0.9), (es, 0.9)]).0, Some(es.to_string()));
        // two answers in Spanish that agree: no third try
        assert_eq!(run(vec![(es, 0.9), (es, 0.9)]), (Some(es.to_string()), 2));
        // two different things in Spanish: no caption (no third try: neither is a translation)
        assert_eq!(run(vec![(es, 0.9), (other, 0.9)]), (None, 2));
        // all in English with Spanish picked: what was spoken (no translation), compared as it is
        assert_eq!(run(vec![(en, 0.9), (en, 0.9)]), (Some(en.to_string()), 2));
        let en2 = "The children made a huge sandcastle on the beach.";
        assert_eq!(run(vec![(en, 0.9), (en2, 0.9)]), (None, 2));
    }

    /// Every piece that is not clearly speech gets the second answer, a short one too (the edges of a recording, a
    /// pause, the captions turned off): its later cut is a quarter of it in.
    #[test]
    fn a_short_unclear_piece_gets_its_second_answer_too() {
        let unclear = Hearing { boosted: true, ..SURE };
        let short = &speech()[..(RATE * CHANNELS * 6 / 10)];
        let lens = std::cell::RefCell::new(Vec::new());
        let mut answers = ["O nosso foco é a justiça e a paz", "Hoje vamos falar de outra coisa completamente"].into_iter();
        let r = caption_of(short, unclear, "pt", |p| {
            lens.borrow_mut().push(p.len());
            Ok((answers.next().map(str::to_string), Duration::ZERO, None))
        })
        .unwrap();
        assert_eq!(r.0, None, "they do not agree");
        assert_eq!(lens.into_inner(), [short.len(), short.len() - short.len() / CHANNELS / 4 * CHANNELS]);
    }

    /// A failure is never an empty message: the last line that says something, or that it said nothing.
    #[test]
    fn a_failure_always_says_something() {
        assert_eq!(failure_of(b"loading\nerro: o servidor caiu\n\n  \n"), "erro: o servidor caiu");
        let silent = failure_of(b"");
        assert!(!silent.is_empty() && silent == failure_of(b"\n \n"), "{silent}");
    }

    /// What the kalango-agente is started with: its standard descriptors only, whatever this process holds open without
    /// close-on-exec.
    #[test]
    fn the_voice_model_inherits_no_descriptor() {
        use std::os::fd::{AsRawFd as _, FromRawFd as _, OwnedFd};
        let marker = std::env::temp_dir().join(format!("kalango-cast-plantado-{}", std::process::id()));
        std::fs::write(&marker, b"").unwrap();
        let opened = std::fs::File::open(&marker).unwrap();
        // SAFETY: dup of our own valid descriptor (without close-on-exec, as a library's might be)
        let leaky = unsafe { OwnedFd::from_raw_fd(libc::dup(opened.as_raw_fd())) };
        // (descriptor, what it points to): told by what it points to, never by its number
        let list = |cmd: &mut std::process::Command| -> Vec<(String, String)> {
            let out = cast_core::fork::output(cmd.args(["-c", "ls -l /proc/$$/fd"])).unwrap();
            String::from_utf8_lossy(&out.stdout)
                .lines()
                .filter_map(|l| l.split_once(" -> ").map(|(a, b)| (a.split_whitespace().last().unwrap_or("").to_string(), b.to_string())))
                .collect()
        };
        let to_marker = |fds: &[(String, String)]| fds.iter().any(|(_, to)| *to == marker.display().to_string());
        let plain = list(&mut std::process::Command::new("/bin/sh"));
        assert!(to_marker(&plain), "(without it, the child has it: {plain:?})");
        let fds = list(closing_inherited(&mut std::process::Command::new("/bin/sh")));
        assert!(!to_marker(&fds), "{fds:?}");
        assert_eq!(fds.iter().map(|(n, _)| n.as_str()).collect::<Vec<_>>(), ["0", "1", "2"], "{fds:?}");
        drop((leaky, opened));
        let _ = std::fs::remove_file(&marker);
    }

    /// A piece that is not clearly speech gets a second answer, 250 ms later, and its caption only if the two agree; a
    /// clearly-spoken one is asked once.
    #[test]
    fn unclear_pieces_need_two_answers_that_agree() {
        assert!(agreement("A memória de uma placa antiga", "memória de uma placa antiga guarda") > 0.8);
        assert!(agreement("Okay, now click that background.", "This is a first of its kind.") < 0.5);
        assert_eq!(agreement("", "algo"), 0.0);
        // (the later cut lost the first words; or the model left a start out of the first answer)
        assert!(agreement("Are you from Morocco too? No, I'm not. I'm from Costa Rica.", "No, I'm not. I'm from Costa Rica.") > 0.95);
        assert_eq!(agreement("Okay.", "Okay, now click that background. Welcome, boys."), 0.0, "under half: not the same");
        // the threshold, on answers the model gave (rounds 12 and 13): two tries at real speech agree; two inventions
        // out of muffled speech or a TV through a wall, that share a start or a few words, do not
        for (a, b) in [
            ("Esse é o meu filho amado.", "Este é o meu filho amado."),
            ("Ao amanhecer, no primeiro dia da semana, as mulheres", "Para amanhecer no primeiro dia da semana, as mulheres"),
            ("Congratulations! You have received soul shots.", "Congratulations, you have received soul shots."),
        ] {
            assert!(agreement(a, b) >= AGREE, "{a} / {b}: {}", agreement(a, b));
        }
        for (a, b) in [
            ("E vamos, então, aprova o pedido em favor dos senhores.", "E como eu aprovo, pido um favor do Senhor."),
            ("Oh, I'm feeling, I can't even hear at the moment.", "Oh, I'm feeling, I can't even feel what's going on."),
            ("De todos os homens, é possível, no favor de Deus.", "De todos os meus propósitos, em favor de Deus."),
            ("Este é o meu filho.", "Este é o next video."),
            ("This is the difference between the two.", "This is the position of the student."),
        ] {
            assert!(agreement(a, b) < AGREE, "{a} / {b}: {}", agreement(a, b));
            assert!(!part_of(a, b) && !part_of(b, a));
        }
        // a partial first answer, a fuller second: it stands; a short stock answer inside a long one does not
        assert!(part_of("You can build complex multi-step", "Zoom and human in the loop interrupts. You can build complex multi-stack"));
        assert!(part_of("Daniel San. Google to", "Separately on craigsdotio. Daniel San. Google the"));
        assert!(!part_of("Thank you.", "Thank you for watching, see you in the next video."));
        assert!(!part_of("Zoom and human in the loop interrupts. You can build complex multi-stack", "You can build complex multi-step"));
        let clear = Hearing { speech_ms: 4000, sure_ms: 3500, voice_ms: 4000, boosted: false, muffled: false };
        let unclear = Hearing { boosted: true, ..clear };
        assert!(clear.is_clearly_speech() && !unclear.is_clearly_speech() && !SURE.is_clearly_speech() && !UNSURE.is_clearly_speech());
        let piece = speech();
        let ask = |answers: Vec<&'static str>| {
            let calls = std::cell::RefCell::new(Vec::new());
            // (asked in the language of the answers: English ones in English)
            let lang = if answers.iter().any(|a| language_of(a) == Some("en")) { "en" } else { "pt" };
            let mut next = answers.into_iter();
            let r = caption_of(&piece, unclear, lang, |p| {
                calls.borrow_mut().push(p.len());
                Ok((next.next().map(str::to_string), Duration::from_millis(10), None))
            })
            .unwrap();
            (r, calls.into_inner())
        };
        let ((text, took, second), calls) = ask(vec!["O nosso foco é a justiça e a paz", "nosso foco é a justiça e a paz"]);
        assert_eq!(text.as_deref(), Some("O nosso foco é a justiça e a paz"), "they agree");
        assert_eq!((took, second.flatten().is_some()), (Duration::from_millis(20), true));
        assert_eq!(calls, [piece.len(), piece.len() - RATE * CHANNELS / 4], "the second from 250 ms later");
        let ((text, _, _), _) = ask(vec!["Okay, now click that background. Welcome, boys.", "Eu tenho a certeza de que vai dar certo"]);
        assert_eq!(text, None, "they do not agree: made up");
        let ((text, _, _), _) =
            ask(vec!["You can build complex multi-step", "Zoom and human in the loop interrupts. You can build complex multi-stack"]);
        assert_eq!(text.as_deref(), Some("You can build complex multi-step"), "part of the fuller second");
        // a second answer that says next to nothing does not overrule a long first one the model was sure of
        let rescue_of = |first: &'static str, sure_first: f32, second: &'static str, sure_second: f32| {
            let mut answers = [(sure_first, first), (sure_second, second)].into_iter();
            caption_of(&piece, unclear, "pt", |_| {
                let (m, t) = answers.next().unwrap();
                Ok(((!t.is_empty()).then(|| t.to_string()), Duration::ZERO, Some(Sure { mean: m, least: None, cut: false })))
            })
            .unwrap()
            .0
        };
        let rescue = |first: f32, second: &'static str| rescue_of("Era uma vez num tempo em que as máquinas ainda restringiam", first, second, 0.9);
        assert!(rescue(0.9, "Obrigado.").is_none(), "a stock phrase second says something (round 24)");
        assert!(rescue(0.9, "Nossa!").is_some(), "one word second");
        // next to nothing, whatever form it takes: nothing at all, a made-up form, a phrase the model was not sure of
        assert!(rescue(0.9, "").is_some(), "nothing the second time says as little as \"Nossa!\"");
        assert!(rescue(0.9, "[Música]").is_some() && rescue(0.9, "O, o, o, o.").is_some(), "a made-up form");
        assert!(rescue_of("Era uma vez num tempo em que as máquinas ainda restringiam", 0.9, "Nossa!", 0.3).is_some(), "an unsure \"Nossa!\"");
        assert!(rescue(0.7, "Nossa!").is_none(), "a first the model was not sure enough of");
        assert!(rescue(0.9, "Hoje vamos falar de outra coisa completamente").is_none(), "a real disagreement");
        assert!(
            rescue_of("Era uma vez num tempo em que as máquinas ainda restringiam", 0.9, "Hoje vamos falar de outra coisa completamente", 0.2)
                .is_none(),
            "several other words, even ones the model was not sure of"
        );
        // only an answer of RESCUE_WORDS words or more is rescued: a short one is what the model makes up out of sounds
        assert!(rescue_of("Era uma vez", 0.99, "Nossa!", 0.9).is_none() && rescue_of("Era uma vez", 0.99, "", 0.9).is_none(), "three words");
        assert!(rescue_of("Era uma vez assim", 0.99, "Nossa!", 0.9).is_some(), "four words");
        let ((text, _, _), _) = ask(vec!["O nosso foco é a justiça e a paz", ""]);
        assert_eq!(text, None, "nothing the second time");
        // clearly speech: one answer
        let calls = std::cell::Cell::new(0);
        let (text, _, second) = caption_of(&piece, clear, "pt", |_| {
            calls.set(calls.get() + 1);
            Ok((Some("Obrigado a todos".to_string()), Duration::ZERO, None))
        })
        .unwrap();
        assert_eq!((text.as_deref(), second, calls.get()), (Some("Obrigado a todos"), None, 1));
        // a made-up first answer is not asked again
        let calls = std::cell::Cell::new(0);
        let (text, _, _) = caption_of(&piece, unclear, "pt", |_| {
            calls.set(calls.get() + 1);
            Ok((Some("RKA4JL –".to_string()), Duration::ZERO, None))
        })
        .unwrap();
        assert_eq!((text, calls.get()), (None, 1));
    }

    /// The gain before the detector: a quiet piece is brought to -20 dBFS (at most +30 dB), never past -50 dBFS for
    /// its quietest tenth; a loud one is left as it is; quiet noise made louder is still not speech.
    #[test]
    fn quiet_pieces_are_brought_up_for_the_detector() {
        let frames = |db: &[f32]| -> Vec<f32> { db.iter().flat_map(|d| vec![10f32.powf(d / 20.0); cast_vad::FRAME]).collect() };
        assert_eq!(level_gain_db(&frames(&[-20.0; 10])), 0.0, "loud already");
        assert!((level_gain_db(&frames(&[-90.0, -90.0, -90.0, -90.0, -90.0, -90.0, -90.0, -90.0, -90.0, -45.0])) - 25.0).abs() < 0.01);
        assert!((level_gain_db(&frames(&[-90.0; 9].iter().copied().chain([-60.0]).collect::<Vec<_>>())) - 30.0).abs() < 0.01, "at most +30 dB");
        assert!((level_gain_db(&frames(&[-62.0; 10].iter().copied().chain([-45.0]).collect::<Vec<_>>())) - 12.0).abs() < 0.01, "the noise floor");
        assert_eq!(level_gain_db(&[]), 0.0);
        let mut gate = Gate::new().unwrap();
        let quiet_noise: Vec<f32> = noise(3, true).iter().map(|x| x * 0.003).collect();
        assert!(!gate.hear(&quiet_noise).is_speech(), "quiet pink noise, brought up: still not speech");
    }

    /// Music, noise, a tremolo, two notes beating, long sounds or a tone and a hiss in turn are not speech.
    #[test]
    fn music_and_noise_are_not_speech() {
        let tau = std::f32::consts::TAU;
        assert!(!hears(&chord(0.7, 0.1)).is_speech(), "a swelling chord");
        for hz in [4.0, 6.0, 8.0] {
            assert!(!hears(&chord(hz, 0.1)).is_speech(), "a tremolo at {hz} Hz");
        }
        let beat: Vec<f32> = (0..RATE * PIECE_S)
            .flat_map(|i| {
                let t = i as f32 / RATE as f32;
                let v = ((t * 440.0 * tau).sin() + (t * 445.0 * tau).sin()) * 0.2;
                [v, v]
            })
            .collect();
        assert!(!hears(&beat).is_speech(), "two notes beating at 5 Hz");
        assert!(!hears(&noise(7, false)).is_speech(), "white noise");
        assert!(!hears(&noise(9, true)).is_speech(), "pink noise");
        // long sounds with pauses, and a tone and a hiss in turn a quarter of a second each
        for (period, part) in [(1.3f32, 1.1f32), (0.5, 0.44)] {
            let mut seed = 21u64;
            let sounds: Vec<f32> = (0..RATE * PIECE_S)
                .flat_map(|i| {
                    let t = i as f32 / RATE as f32;
                    seed ^= seed << 13;
                    seed ^= seed >> 7;
                    seed ^= seed << 17;
                    let hiss = (seed >> 11) as f32 / (1u64 << 53) as f32 * 2.0 - 1.0;
                    let v = if t % period > part {
                        0.0
                    } else if (t / (period / 2.0)) as u32 % 2 == 1 {
                        hiss * 0.2
                    } else {
                        (t * 300.0 * tau).sin() * 0.2
                    };
                    [v, v]
                })
                .collect();
            assert!(!hears(&sounds).is_speech(), "sounds of {period} s");
        }
    }

    /// Speech stays speech over noise (white 10 or 6 dB below, pink 10 dB below), over a chord 6 dB below, with a
    /// dropout, cut short, quiet (-55 dBFS) or whispered-loud: the voice model gets it.
    #[test]
    fn speech_over_noise_or_music_is_speech() {
        let sp = speech();
        let says = |pcm: &[f32], what: &str| assert!(hears(pcm).is_speech(), "{what}: {:?}", hears(pcm));
        says(&under(&sp, &noise(7, false), 10.0), "10 dB over white noise");
        says(&under(&sp, &noise(7, false), 6.0), "6 dB over white noise");
        says(&under(&sp, &noise(9, true), 10.0), "10 dB over pink noise");
        says(&under(&sp, &chord(0.7, 1.0), 6.0), "6 dB over a chord");
        let mut dropout = sp.clone();
        let mid = dropout.len() / 4;
        dropout[mid..mid + RATE / 10 * CHANNELS].iter_mut().for_each(|x| *x = 0.0);
        says(&dropout, "with 100 ms of dropout");
        let mut short = vec![0.0f32; sp.len()];
        short[..RATE * CHANNELS * 3 / 2].copy_from_slice(&sp[..RATE * CHANNELS * 3 / 2]);
        says(&short, "only its first second and a half");
        let peak = sp.iter().fold(0.0f32, |m, x| m.max(x.abs()));
        let quiet: Vec<f32> = sp.iter().map(|x| x / peak * 10f32.powf(-55.0 / 20.0) * 4.0).collect();
        says(&quiet, "quiet");
        // quieter still: its loudest at -50 to -66 dBFS (far from the microphone), brought up for the detector
        for db in [-50.0f32, -55.0, -62.0, -66.0] {
            let rms = sp
                .as_chunks::<{ 3 * CHANNELS * cast_vad::FRAME }>()
                .0
                .iter()
                .map(|f| (f.iter().map(|x| x * x).sum::<f32>() / f.len() as f32).sqrt())
                .fold(0.0f32, f32::max);
            let low: Vec<f32> = sp.iter().map(|x| x / rms * 10f32.powf(db / 20.0)).collect();
            says(&low, &format!("loudest at {db} dBFS"));
        }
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
        let dir = std::env::temp_dir().join(format!("kalango-cast-pieces-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let log = dir.join("log");
        let bin = dir.join("fake-model");
        cast_core::fork::write_program(&bin, format!("#!/bin/sh\necho \"$3\" >> {}\n", log.display())).unwrap();
        let pieces = dir.join("pieces");
        transcribe_in(&pieces, &bin, &speech(), "pt").unwrap();
        transcribe_in(&pieces, &bin, &speech(), "pt").unwrap();
        let names: Vec<String> = std::fs::read_to_string(&log).unwrap().lines().map(str::to_string).collect();
        assert_eq!(names.len(), 2);
        assert_ne!(names[0], names[1], "a file of its own each");
        assert_eq!(std::fs::read_dir(&pieces).unwrap().count(), 0, "removed after the model");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A piece brought up by a few dB is a microphone a little low, not quiet speech: "boosted" (two answers needed) only
    /// past BOOSTED_DB.
    #[test]
    fn a_little_gain_is_not_quiet_speech() {
        let mut gate = Gate::new().unwrap();
        let at = |down_db: f32| speech().iter().map(|x| x * 10f32.powf(-down_db / 20.0)).collect::<Vec<f32>>();
        // the level where the gain starts (the loudest 32 ms at -20 dBFS): 2 dB under it, and 12 dB
        let start = (0..120).map(|i| i as f32 * 0.5).find(|d| {
            gate.hear(&at(*d));
            gate.last_gain_db > 0.0
        });
        let start = start.expect("the gain starts somewhere") - 0.5;
        let h = gate.hear(&at(start + 2.0));
        assert!(gate.last_gain_db > 0.0 && gate.last_gain_db <= BOOSTED_DB && !h.boosted, "{} dB: {h:?}", gate.last_gain_db);
        let h = gate.hear(&at(start + 12.0));
        assert!(gate.last_gain_db > BOOSTED_DB && h.boosted, "{} dB: {h:?}", gate.last_gain_db);
    }

    /// What the model makes up is judged by its form and by how sure the detector was, never by the words: a short
    /// answer stays only where the detector was sure; one word over and over, a description in brackets or more words
    /// than fit in a piece never do.
    #[test]
    fn made_up_answers_are_judged_by_form_and_by_the_detector() {
        for t in ["python3", "Olá", "Não.", "E aí?"] {
            assert!(!looks_made_up(t, SAID_WORD), "said, and the detector was sure: {t}");
            assert!(looks_made_up(t, UNSURE), "a short answer where it was not sure: {t}");
        }
        // one word cannot fill seconds of speech: "Okay." out of 3.3 s of muffled speech in another language
        let much = Hearing { speech_ms: 3328, sure_ms: 3168, voice_ms: 3360, boosted: true, muffled: false };
        for t in ["Okay.", "Okay!", "Sim.", "Nossa!"] {
            assert!(looks_made_up(t, much), "{t}");
        }
        assert!(!looks_made_up("E aí, tudo bem com você hoje?", much), "a sentence fills it");
        // the speech the detector heard counts, not the voice's span: "Próximo." said between other sounds (0.5 s of
        // speech in 2.7 s of voice) is that word
        assert!(!looks_made_up("Próximo.", Hearing { speech_ms: 512, sure_ms: 448, voice_ms: 2688, boosted: false, muffled: false }));
        // the answers the model writes out of sounds: alone, only when said clearly — a voice that fits its syllables,
        // the detector sure of all of it but its ramp ("Obrigado." at -6 or -18 dBFS: 0.77 to 0.83 s of voice, 92%
        // sure). Not out of a voice it was not sure of (muffled speech, through a wall: "Obrigado." two and three times),
        // nor out of a long one (a crowd: a lone "Obrigada." out of 3.9 s; 3 s of sure speech is a sentence, not "Thank
        // you.": said slowly, at 0.6x, "Thanks, thanks." took 2 s), nor out of one too short for it (14 syllables in
        // 0.8 s)
        let said = Hearing { speech_ms: 832, sure_ms: 768, voice_ms: 832, boosted: false, muffled: false };
        let crowd = Hearing { speech_ms: 3904, sure_ms: 3392, voice_ms: 3904, boosted: false, muffled: false };
        let muffled = Hearing { speech_ms: 1700, sure_ms: 990, voice_ms: 1700, boosted: true, muffled: false };
        for t in ["Obrigado.", "Thank you."] {
            assert!(!looks_made_up(t, said), "clearly said: {t}");
            assert!(!looks_made_up(t, Hearing { boosted: true, ..said }), "said clearly at -18 dBFS (brought up): the second answer judges it: {t}");
            let sentence = Hearing { speech_ms: 3000, sure_ms: 2900, voice_ms: 3100, boosted: false, muffled: false };
            assert!(looks_made_up(t, sentence) && looks_made_up(t, UNSURE) && looks_made_up(t, crowd) && looks_made_up(t, muffled), "{t}");
        }
        let amara = "Legendas pela comunidade Amara.org";
        assert!(looks_made_up(amara, said) && looks_made_up(amara, UNSURE) && looks_made_up(amara, muffled), "{amara}");
        assert!(
            !looks_made_up(amara, Hearing { speech_ms: 2600, sure_ms: 2500, voice_ms: 2700, boosted: false, muffled: false }),
            "said clearly: 2.7 s for 14 syllables"
        );
        assert!(!looks_made_up("Obrigado a todos por virem", SURE), "in a sentence, as any other");
        for t in ["E aí, tudo bem?", "Hoje eu vou mostrar a horta", "Uh, acho que sim", "Às 10h eu gravo o episódio 3", "A música de hoje é minha"]
        {
            assert!(!looks_made_up(t, SURE) && !looks_made_up(t, UNSURE), "{t}");
        }
        for t in ["O, o, o, o.", "Uh, uh, uh, uh, uh, uh, uh.", "Uau, uau, uau, uau, uuuh.", "E aí, olha, olha, olha, olha, olha, olha, olha."] {
            assert!(looks_made_up(t, SURE), "one word over and over: {t}");
        }
        assert!(!looks_made_up("não, não, eu disse que sim", SURE), "a word said twice");
        for t in ["[Música]", "(aplausos)", "[Music playing.]", "(risos)."] {
            assert!(looks_made_up(t, SURE), "a description, not words said: {t}");
        }
        assert!(!looks_made_up("(Risos) mas eu falei sério", SURE));
        // the words must fit the voice heard: 1 and 6 a second of it
        let words = |n: usize| (0..n).map(|i| format!("palavra{i}")).collect::<Vec<_>>().join(" ");
        let all = Hearing { speech_ms: 4000, sure_ms: 4000, voice_ms: 4000, boosted: false, muffled: false };
        assert!(!looks_made_up(&words(25), all) && looks_made_up(&words(26), all), "25 words in 4 s of voice at most");
        assert!(!looks_made_up(&words(8), UNSURE) && looks_made_up(&words(9), UNSURE), "8 in 1,2 s");
        let jingle = Hearing { speech_ms: 512, sure_ms: 0, voice_ms: 512, boosted: false, muffled: false };
        assert!(looks_made_up("So, what do you think?", jingle), "a sentence out of half a second of a game's jingle");
        // codes and symbols are no words: nothing else, made up; in a sentence, the sentence stays
        assert!(looks_made_up("RKA4JL –", SURE) && looks_made_up("–", SURE));
        assert!(!looks_made_up("o arquivo RKA4JL está pronto", SURE) && !looks_made_up("MP3 e H264", SURE), "{}", "short codes");
        // what the model writes out of a sound: a charger's chime gave 0,8 s sure of 1,06 s (76%)
        let chime = Hearing { speech_ms: 1056, sure_ms: 800, voice_ms: 1056, boosted: false, muffled: false };
        for t in ["Obrigado.", "Thank you."] {
            assert!(looks_made_up(t, chime), "{t}");
            assert!(looks_made_up(t, all), "a lone stock phrase out of 4 s of voice: {t}");
        }
        assert!(!looks_made_up("Obrigado a todos", chime), "in a sentence");
        // hesitations alone are not a caption; with words they are
        for t in ["So uhm, uh,", "Uh.", "Hmm.", "um, uh, uh,", "É... hã"] {
            assert!(looks_made_up(t, SURE), "{t}");
        }
        assert!(!looks_made_up("So, uh, vamos lá", SURE) && !looks_made_up("Então tá", SURE) && !looks_made_up("Ok.", SAID_WORD));
        // a phrase said over and over
        for t in ["It is the truth. It is the truth. It is the truth.", "eu acho que sim eu acho que sim", "de novo e de novo e de novo"] {
            assert!(looks_made_up(t, SURE), "{t}");
        }
        for t in ["não é isso, não é aquilo, é outra coisa", "a casa da avó e a casa do avô ficam perto", "um, dois, três, um, dois"] {
            assert!(!looks_made_up(t, SURE), "{t}");
        }
        // the model's answer for the piece goes through it: a short one from a piece the detector was not sure of is
        // shown nowhere
        let h = process_piece(&speech(), UNSURE, None, "pt", |_| Ok((Some("Obrigado.".into()), Duration::ZERO, None)), false).unwrap();
        assert_eq!(h.text, None);
        let h = process_piece(&speech(), said, None, "pt", |_| Ok((Some("Obrigado.".into()), Duration::ZERO, None)), false).unwrap();
        assert_eq!(h.text.as_deref(), Some("Obrigado."));
    }

    /// Every stock phrase (pt, en, es) alone, twice and three times, at every speed from 0.6x to 1.6x, as the real model
    /// wrote it and the detector heard it (tests-data/frases-de-sons.tsv, measured: tts18, tts19 and the 18th critic's):
    /// said clearly it is a caption — also with a word by it ("Thanks, thanks, thanks, sir.") —; muffled
    /// where the detector was not sure of it, it is not. And the same phrase from a crowd (3.9 s of voice) or a chime
    /// (0.4 s) is not.
    #[test]
    fn every_stock_phrase_said_clearly_is_a_caption_and_one_heard_unsurely_is_not() {
        let data = include_str!("../tests-data/frases-de-sons.tsv");
        let (mut said, mut made, mut wrong) = (0, 0, Vec::new());
        for line in data.lines().filter(|l| !l.starts_with('#') && !l.trim().is_empty()) {
            let f: Vec<&str> = line.split('\t').collect();
            let n = |i: usize| f[i].parse::<u32>().unwrap();
            let heard = Hearing { speech_ms: n(4), sure_ms: n(5), voice_ms: n(6), boosted: f[7] == "1", muffled: false };
            assert!(stock_phrase(f[3]) || (f[2].ends_with("+1") && stock_with_a_word(f[3])), "a stock phrase: {}", f[3]);
            let expected = f[1] == "made";
            if looks_made_up(f[3], heard) != expected {
                wrong.push(line.to_string());
            }
            if expected {
                made += 1;
            } else {
                said += 1;
            }
        }
        assert!(wrong.is_empty(), "{} of {} wrong:\n{}", wrong.len(), said + made, wrong.join("\n"));
        assert!(said >= 900 && made >= 120, "{said} said, {made} made");
        // a crowd's 3.9 s of voice holds no lone "Obrigada." (it does hold "Muito obrigado, muito obrigado.": 12
        // syllables, said slowly in 2.4 s); a chime's 0.4 s holds no stock phrase at all
        let crowd = Hearing { speech_ms: 3904, sure_ms: 3392, voice_ms: 3904, boosted: false, muffled: false };
        let chime = Hearing { speech_ms: 400, sure_ms: 380, voice_ms: 400, boosted: false, muffled: false };
        for t in ["Obrigada.", "Gracias.", "Thank you.", "Bye."] {
            assert!(looks_made_up(t, crowd), "{t}");
        }
        for t in ["Obrigado.", "Muito obrigado, muito obrigado.", "Gracias, gracias, gracias.", "Thank you, thank you."] {
            assert!(looks_made_up(t, chime), "{t}");
        }
        // the 18th critic's: slow Spanish (0.7x: "Gracias, gracias." in 1.79 s, "Gracias." in 1.15 s), fast Portuguese
        // (1.35x: 12 syllables in 1.47 s; 1.5x: "Muito obrigado!" in 0.7 s), and a word by a phrase said
        // over and over — captions; the same out of a voice the detector was not sure of — not
        let heard = |voice: u32, sure: u32| Hearing { speech_ms: voice, sure_ms: sure, voice_ms: voice, boosted: false, muffled: false };
        for (t, h) in [
            ("Gracias, gracias.", heard(1792, 1696)),
            ("Gracias.", heard(1152, 1088)),
            ("Muito obrigado, muito obrigado!", heard(1472, 1408)),
            ("Muito obrigado!", heard(704, 640)),
            ("Thanks, thanks, thanks, sir.", heard(1824, 1696)),
            ("Uh, thanks, thanks, thanks.", heard(1600, 1504)),
            ("Buh, bye, bye, bye.", heard(1376, 1312)),
            ("Thanks, thanks, and thanks.", heard(992, 928)),
        ] {
            assert!(!looks_made_up(t, h), "said: {t} {h:?}");
            // heard unsurely: not, for a phrase alone anywhere and one with a word heard through a wall
            assert!(looks_made_up(t, Hearing { sure_ms: h.voice_ms / 2, muffled: true, ..h }), "unsure: {t}");
        }
        // a phrase said over and over: the detector dips at each pause ("Thank you, thank you." said clearly at -6 and
        // -18 dBFS, 21 to 24% unsure — round 17 gave it, round 18 did not; "Bye bye." at 1.5x in a room; "Bye, bye, bye."
        // in a room with noise); a lone word is allowed no pause
        for (t, voice, sure) in
            [("Thank you, thank you.", 1216, 928), ("Thank you, thank you.", 1152, 896), ("Bye bye.", 672, 352), ("Bye, bye, bye.", 992, 640)]
        {
            assert!(!looks_made_up(t, heard(voice, sure)), "said: {t}");
        }
        assert!(looks_made_up("Thank you.", heard(1216, 928)), "one phrase, no pause: 288 ms unsure is too much");
        // and a word over and over that is not a stock phrase still is not a caption
        for t in ["O, o, o, o.", "Uh, uh, uh, uh, ah", "Sir, sir, sir, thanks."] {
            assert!(looks_made_up(t, heard(1600, 1504)), "{t}");
        }
    }

    /// A stock phrase with one more word, a sound or a real word ("Ah, obrigado.", "Gracias a todos.", "Thank you, sir."),
    /// is judged alike however many times the phrase is said: heard through a wall (the consonants gone) as
    /// the phrase is — over the speech the detector found, up to [`WITH_A_WORD_UNSURE_SHARE`] of it unsure — and at a
    /// normal level as a sentence, never dropped for its repetitions (in a room, over music, the detector is unsure of
    /// real speech).
    #[test]
    fn a_stock_phrase_with_a_word_is_judged_as_the_phrase_said_any_number_of_times() {
        for (phrase, added) in [("obrigado", "ah"), ("thanks", "oh"), ("thank you", "all"), ("gracias", "todos"), ("bye", "sir")] {
            for times in 1..=3 {
                let said = vec![phrase; times].join(", ");
                for t in [format!("{added}, {said}."), format!("{said}, {added}.")] {
                    assert!(stock_with_a_word(&t), "{t}");
                    let syl = syllables(&t);
                    let words = words_of(&t).len() as u32;
                    // in the middle of its time bounds, 20% unsure: a caption, through a wall or not
                    let speech = VOICE_MIN_MS + 160 * syl + 250 * (words - 1);
                    let clear = Hearing { speech_ms: speech, sure_ms: speech - speech / 5, voice_ms: speech, boosted: false, muffled: false };
                    assert!(!looks_made_up(&t, clear), "said clearly (20% unsure): {t} {clear:?}");
                    assert!(!looks_made_up(&t, Hearing { muffled: true, ..clear }), "said clearly, through a wall: {t}");
                    // half of it unsure: through a wall, not a caption; anywhere else (a room, a far microphone), a sentence
                    let unsure = Hearing { sure_ms: speech / 2, ..clear };
                    assert!(looks_made_up(&t, Hearing { muffled: true, ..unsure }), "unsure, through a wall: {t}");
                    assert!(!looks_made_up(&t, unsure), "unsure, in a room: {t}");
                    // music around it stretches the voice's span, never the speech: a caption either way
                    let music = Hearing { voice_ms: speech * 2 + 800, ..clear };
                    assert!(!looks_made_up(&t, music) && !looks_made_up(&t, Hearing { muffled: true, ..music }), "over music: {t}");
                    // through a wall, a voice too short for its syllables (a chime) is not
                    let chime = Hearing { speech_ms: 256, sure_ms: 256, voice_ms: 256, boosted: true, muffled: true };
                    assert!(looks_made_up(&t, chime), "a chime: {t}");
                }
            }
        }
        // the phrase alone keeps its own share, over its voice: 25% unsure is too much for "Obrigado, obrigado." alone
        let voice = VOICE_MIN_MS + 160 * 8 + 250;
        assert!(looks_made_up(
            "Obrigado, obrigado.",
            Hearing { speech_ms: voice, sure_ms: voice - voice / 4, voice_ms: voice, boosted: false, muffled: false }
        ));
        // the answers the real model gave: the 20th critic's short phrases over music and in a room (captions), and the
        // muffled ones it made up through a wall (not) — "Thank you, sir." 37.5% unsure, over the share; and the share's
        // edge from below (33%)
        let h = |speech: u32, sure: u32, voice: u32, wall: bool| Hearing {
            speech_ms: speech,
            sure_ms: sure,
            voice_ms: voice,
            boosted: true,
            muffled: wall,
        };
        for (t, heard) in [
            ("Gracias a todos.", h(1600, 1504, 3040, false)),
            ("Love you.", h(736, 704, 2816, false)),
            ("Thank you all.", h(1216, 1184, 1856, false)),
            ("Obrigada, Júlia.", h(1600, 1536, 2880, false)),
            ("Tchau, gente!", h(960, 864, 2592, false)),
            ("Adiós, chicos.", h(1472, 1376, 2144, false)),
            ("Bye, Mom.", h(768, 480, 832, false)),
            ("Thank you all.", h(768, 448, 768, false)),
            ("Oh, thanks, thanks.", h(896, 384, 1216, false)),
            ("Oh, bye, bye.", h(992, 774, 992, true)),
            ("Gracias, gracias, amigos.", h(1500, 1005, 1500, true)),
        ] {
            assert!(!looks_made_up(t, heard), "said: {t} {heard:?}");
        }
        for (t, heard) in [
            ("Thank you, sir.", h(1024, 640, 1024, true)),
            ("Thank you, David.", h(928, 0, 928, true)),
            ("Thank you, baby.", h(672, 0, 832, true)),
            ("Muito obrigado e muito obrigado.", h(1632, 736, 1664, true)),
        ] {
            assert!(looks_made_up(t, heard), "made up through a wall: {t} {heard:?}");
        }
    }

    /// Every stock phrase, alone, with one more word or said over and over, as the real model wrote it over a background
    /// — clean, quiet, far microphones (a direct-to-reverberant ratio of +3 to -10 dB, a room of 0.3 to 0.9 s, -24 to -40
    /// dBFS), soft, a room, noise, music; and the 22nd critic's eight far rooms, far, dark and quiet speech, cheap
    /// microphones, phone, hiss, and its far "Thanks, Mom." under a level change and high shelves of -1.5 to +2 dB — that
    /// the base rule (51c749d) captioned with that answer stays a caption; the ones the model made up through a wall,
    /// which the base rule captioned and the gate sees clearly muffled, are not (tests-data/frases-com-fundo.tsv, rounds
    /// 22 and 23). ("Obrigado a todos." from a far microphone, 62% unsure, was lost in round 21; "Thanks, Mom." under a
    /// 1.5 dB shelf in round 22; "Thank you, everybody." through a wall, made up, is not a caption.)
    #[test]
    fn stock_phrases_over_any_background_keep_their_captions_and_muffled_ones_do_not() {
        let (mut said, mut made, mut wrong) = (0, 0, Vec::new());
        for line in include_str!("../tests-data/frases-com-fundo.tsv").lines().filter(|l| !l.starts_with('#') && !l.trim().is_empty()) {
            let f: Vec<&str> = line.split('\t').collect();
            let n = |i: usize| f[i].parse::<u32>().unwrap();
            let (high, tilt): (f32, f32) = (f[8].parse().unwrap(), f[9].parse().unwrap());
            let heard = Hearing { speech_ms: n(4), sure_ms: n(5), voice_ms: n(6), boosted: f[7] == "1", muffled: muffled(high, tilt) };
            let expected = f[1] == "made";
            if looks_made_up(f[3], heard) != expected {
                wrong.push(line.to_string());
            }
            if expected {
                made += 1;
            } else {
                said += 1;
            }
        }
        assert!(wrong.is_empty(), "{} of {} wrong:\n{}", wrong.len(), said + made, wrong.join("\n"));
        assert!(said >= 2500 && made >= 25, "{said} said, {made} made");
    }

    /// The time bounds have room beyond what was measured (their margins): every phrase said in the table, said an eighth
    /// slower than the slowest of it was (0.6x) or 15% faster than the fastest (1.6x), still fits its words.
    #[test]
    fn the_time_bounds_hold_speech_slower_and_faster_than_measured() {
        let data = include_str!("../tests-data/frases-de-sons.tsv");
        let mut n = 0;
        for line in data.lines().filter(|l| !l.starts_with('#') && !l.trim().is_empty()) {
            let f: Vec<&str> = line.split('\t').collect();
            if f[1] != "said" {
                continue;
            }
            let at = |pct: u32| {
                let ms = |i: usize| f[i].parse::<u32>().unwrap() * pct / 100;
                Hearing { speech_ms: ms(4), sure_ms: ms(5), voice_ms: ms(6), boosted: f[7] == "1", muffled: false }
            };
            assert!(at(112).fits(f[3]), "an eighth slower: {line}");
            assert!(at(85).fits(f[3]), "15% faster: {line}");
            n += 1;
        }
        assert!(n >= 900, "{n}");
    }

    /// The caption shown and kept is exactly what the model wrote: no word is changed or hidden, profanity and slurs
    /// included (the person's decision: no censorship; a mishearing can write an offensive word — a known limit).
    #[test]
    fn the_caption_is_the_models_text() {
        let unclear = Hearing { boosted: true, ..SURE };
        let said = "Nigga there, you fucking retard.";
        let h = process_piece(&speech(), unclear, None, "en", |_| Ok((Some(said.into()), Duration::ZERO, None)), false).unwrap();
        assert_eq!(h.text.as_deref(), Some(said));
    }

    /// A stock phrase is one in any of the ways it is written: plural, feminine, case, punctuation, a stronger word, a
    /// word said twice ("Obrigados." used to pass where "Obrigado." did not). Only alone: in a sentence it is words.
    #[test]
    fn a_stock_phrase_is_known_in_any_of_its_forms() {
        for t in [
            "Obrigado.",
            "Obrigada!",
            "Obrigados.",
            "obrigadas",
            "Muito obrigado.",
            "Obrigadão.",
            "MUITO OBRIGADA!!",
            "Thank you.",
            "THANK YOU",
            "Thank you very much.",
            "Thank you so much!",
            "Thanks.",
            "Thanks a lot.",
            "Tchau, tchau.",
            "Bye.",
            "Gracias.",
            "Muchas gracias.",
            "Adiós.",
            "Valeu!",
            "Música.",
            "Legendas pela comunidade Amara.org",
        ] {
            assert!(stock_phrase(t), "{t}");
            assert!(looks_made_up(t, UNSURE), "{t}");
        }
        for t in ["Obrigado pela atenção.", "Muito.", "Thank you for coming tonight.", "Gracias por venir.", "So uhm", "Muito bom."] {
            assert!(!stock_phrase(t), "{t}");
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

    /// Only speech goes to the model, and silence never counts against the rest: after a long rest, the silent pieces
    /// in between leave it as it was (the next unsure piece is still skipped).
    #[test]
    fn silence_never_counts_against_the_rest() {
        let heard = Heard {
            early: false,
            kept: None,
            text: None,
            took: Duration::ZERO,
            error: None,
            unsaved: None,
            answered_in: None,
            switching: false,
            ..Heard::default()
        };
        let mut rest = Rest::default();
        for _ in 0..6 {
            rest.heard(&heard);
        }
        for _ in 0..20 {
            assert!(!goes_to_model(Hearing::default(), &mut rest), "silence never goes");
        }
        assert!(!goes_to_model(UNSURE, &mut rest), "the rest is still there");
        assert!(goes_to_model(SURE, &mut rest), "sure speech always goes");
    }

    /// Pieces the model wastes one after another make the worker rest (1, 2, then 4 pieces skipped at most); a caption
    /// ends the rest.
    #[test]
    fn wasted_pieces_make_the_worker_rest() {
        let heard = |text: Option<&str>| Heard {
            early: false,
            kept: None,
            text: text.map(str::to_string),
            took: Duration::ZERO,
            error: None,
            unsaved: None,
            answered_in: None,
            switching: false,
            ..Heard::default()
        };
        let run = |answers: &[Option<&str>]| -> String {
            let mut rest = Rest::default();
            let mut seen = String::new();
            for a in answers {
                if rest.skips(UNSURE) {
                    seen.push('-');
                    continue;
                }
                rest.heard(&heard(*a));
                seen.push(if a.is_some() { 'C' } else { 'x' });
            }
            seen
        };
        let junk: Vec<Option<&str>> = vec![None; 26];
        assert_eq!(run(&junk), "xx-x--x----x----x----x----", "a game's engine: the model sees 1 piece in 5, never fewer");
        assert_eq!(run(&[None, None, Some("olá"), Some("tudo bem"), None, None, None]), "xx-Cxx-", "a caption ends the rest");
        assert_eq!(run(&[None, Some("olá"), None, Some("sim")]), "xCxC", "speech with a pause: never skipped");
        // a piece the detector is sure of is never skipped, however long the rest, and does not shorten it
        let mut rest = Rest::default();
        for _ in 0..6 {
            rest.heard(&heard(None));
        }
        assert!((0..10).all(|_| !rest.skips(SURE)), "sure speech always goes to the model");
        assert_eq!((0..5).map(|_| rest.skips(UNSURE)).collect::<Vec<_>>(), [true, true, true, true, false], "the rest is still there");
    }

    /// The deadline is three times the slowest of the last 8 answers (6 s at least, 20 s at most); a slow answer stops
    /// counting once 8 faster ones followed it.
    #[test]
    fn the_pace_is_the_slowest_of_the_last_eight_answers() {
        let mut pace = Pace::new();
        assert_eq!(pace.within(), COLD_WITHIN);
        pace.answered(Duration::from_secs(40));
        assert_eq!(pace.within(), RUNAWAY_WITHIN, "the first answer (loading the model) does not count");
        pace.answered(Duration::from_secs(4));
        assert_eq!(pace.within(), Duration::from_secs(12));
        // (8 written out: the test pins the window, it does not follow it)
        for n in 1..=8 {
            pace.answered(Duration::from_millis(300));
            let want = if n < 8 { Duration::from_secs(12) } else { RUNAWAY_WITHIN };
            assert_eq!(pace.within(), want, "after {n} faster answers");
        }
        pace.answered(Duration::from_secs(9));
        assert_eq!(pace.within(), TRANSCRIBE_WITHIN, "27 s: at most 20");
    }

    /// A computer that gets slower: an answer cut at its deadline doubles the next one (6, 12, 20 s at most); the first
    /// answer that comes sets the pace again, and a faster computer brings it back down.
    #[test]
    fn the_pace_grows_when_answers_are_cut_and_comes_back() {
        let mut pace = Pace::new();
        pace.answered(Duration::from_secs(30));
        for _ in 0..3 {
            pace.answered(Duration::from_millis(500));
        }
        assert_eq!(pace.within(), RUNAWAY_WITHIN);
        pace.cut();
        assert_eq!(pace.within(), RUNAWAY_WITHIN * 2);
        pace.cut();
        assert_eq!(pace.within(), TRANSCRIBE_WITHIN, "24 s: at most 20");
        for _ in 0..10 {
            pace.cut();
        }
        assert_eq!(pace.within(), TRANSCRIBE_WITHIN, "never more");
        pace.answered(Duration::from_secs(7));
        assert_eq!(pace.within(), TRANSCRIBE_WITHIN, "7 s answers: 20 s");
        for _ in 0..8 {
            pace.answered(Duration::from_millis(500));
        }
        assert_eq!(pace.within(), RUNAWAY_WITHIN, "fast again");
        pace.failed();
        pace.cut();
        assert_eq!(pace.within(), COLD_WITHIN);
    }

    /// The model given up on at its deadline makes the next deadline longer; one that could not start does not.
    #[test]
    fn a_cut_answer_lengthens_the_next_deadline() {
        let dir = std::env::temp_dir().join(format!("kalango-cast-pace-cut-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let slow = dir.join("slow-model");
        cast_core::fork::write_program(&slow, "#!/bin/sh\nexec sleep 30\n").unwrap();
        let pieces = dir.join("pieces");
        let pace = std::sync::Mutex::new(Pace { warm: true, recent: [Duration::from_millis(300)].into(), cuts: 0, hold_until: None });
        assert!(transcribe_with(&pieces, Path::new("/nonexistent/model"), &speech(), "pt", &pace).is_err());
        assert_eq!(pace.lock().unwrap().within(), RUNAWAY_WITHIN, "could not start: not slow");
        let t0 = Instant::now();
        assert!(transcribe_with(&pieces, &slow, &speech(), "pt", &pace).is_err());
        assert!(t0.elapsed() < RUNAWAY_WITHIN + Duration::from_secs(2), "cut at 6 s: {:?}", t0.elapsed());
        assert_eq!(pace.lock().unwrap().within(), RUNAWAY_WITHIN * 2, "the next piece may take 12 s");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// kalango-agente gave up while starting the model (its server may still be loading): no other start is tried for
    /// a while, so a second server is never started next to the first; a failure that did not start one holds nothing.
    #[test]
    fn a_failed_start_of_the_model_is_waited_for() {
        let dir = std::env::temp_dir().join(format!("kalango-cast-cold-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let log = dir.join("log");
        let gave_up = dir.join("desistiu");
        cast_core::fork::write_program(
            &gave_up,
            format!("#!/bin/sh\necho x >> '{}'\necho '· iniciando o modelo de voz' >&2\nexit 1\n", log.display()),
        )
        .unwrap();
        let pieces = dir.join("pieces");
        let pace = std::sync::Mutex::new(Pace::new());
        let runs = || std::fs::read_to_string(&log).unwrap_or_default().lines().count();
        assert!(transcribe_with(&pieces, &gave_up, &speech(), "pt", &pace).is_err());
        assert_eq!(runs(), 1);
        for _ in 0..5 {
            let e = transcribe_with(&pieces, &gave_up, &speech(), "pt", &pace).unwrap_err();
            assert!(e.contains(tr("The voice model is still starting: the next pieces wait for it")), "{e}");
        }
        assert_eq!(runs(), 1, "no second start while the first may load");
        assert!(pace.lock().unwrap().hold_until.unwrap() > Instant::now() + COLD_HOLD - Duration::from_secs(5));
        pace.lock().unwrap().hold_until = Some(Instant::now());
        assert!(transcribe_with(&pieces, &gave_up, &speech(), "pt", &pace).is_err());
        assert_eq!(runs(), 2, "tried again after the wait");
        // a plain failure (no start under way) holds nothing
        let p2 = std::sync::Mutex::new(Pace::new());
        assert!(transcribe_with(&pieces, Path::new("/bin/false"), &speech(), "pt", &p2).is_err());
        assert!(!p2.lock().unwrap().holding());
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The pace learns from the model's answers, and only from them: a failure says nothing of it.
    #[test]
    fn the_pace_learns_from_answers_only() {
        let dir = std::env::temp_dir().join(format!("kalango-cast-pace-{}", std::process::id()));
        let pace = std::sync::Mutex::new(Pace::new());
        assert!(transcribe_with(&dir, Path::new("/bin/false"), &speech(), "pt", &pace).is_err());
        assert_eq!(pace.lock().unwrap().within(), COLD_WITHIN, "failed: it may still be loading");
        transcribe_with(&dir, Path::new("/bin/true"), &speech(), "pt", &pace).unwrap();
        assert_eq!(pace.lock().unwrap().within(), RUNAWAY_WITHIN, "answered: loaded");
        // its server crashed: the next piece may wait for it to start again
        assert!(transcribe_with(&dir, Path::new("/bin/false"), &speech(), "pt", &pace).is_err());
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
        let speech: Vec<f32> = raw.as_chunks::<4>().0.iter().map(|b| f32::from_le_bytes(*b)).collect();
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
            eprintln!("piece {k}: {:?} in {:?}, servers {:?}", r.as_ref().map(|(t, _, _)| t.is_some()), t0.elapsed(), audio_servers());
            match r {
                Ok((Some(_), _, _)) => written += 1,
                Ok((None, _, _)) => {}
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

    /// A piece that makes the real model repeat one sound (KALANGO_CAST_RUNAWAY, raw float stereo 48 kHz; a 440 Hz
    /// tone when unset: it made LFM3-Audio write "uh, uh," until its context was full) in KALANGO_CAST_LANG (pt when
    /// unset) is cut — by the kalango-agente, which caps the tokens by the sound's length and says `cortada`, or by the
    /// pace's deadline here (an older one) — within the deadline, and is never a caption; the next piece
    /// (KALANGO_CAST_FALA, speech in English, 4 s) is written at once: nothing was left working on the cut one.
    #[test]
    #[ignore = "needs kalango-agente, the LFM3-Audio model and KALANGO_CAST_FALA"]
    fn a_piece_the_real_model_would_run_on_is_cut_and_the_next_one_is_written() {
        let _alone = model_alone();
        let bin = transcriber().expect("kalango-agente");
        let read = |path: String| -> Vec<f32> {
            let raw = std::fs::read(path).unwrap();
            raw.as_chunks::<4>().0.iter().map(|b| f32::from_le_bytes(*b)).collect()
        };
        let runaway = std::env::var("KALANGO_CAST_RUNAWAY").map(read).unwrap_or_else(|_| {
            (0..RATE * PIECE_S)
                .flat_map(|i| {
                    let v = (i as f32 * 440.0 * std::f32::consts::TAU / RATE as f32).sin() * 0.3;
                    [v, v]
                })
                .collect()
        });
        let speech = read(std::env::var("KALANGO_CAST_FALA").expect("KALANGO_CAST_FALA"));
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
        let took = t0.elapsed();
        eprintln!("the piece that runs on: {r:?} after {took:?} (deadline {within:?})");
        assert!(took < within + Duration::from_secs(1), "within the deadline: {took:?}");
        let cut = match &r {
            Err(_) => true,
            Ok((_, _, sure)) => sure.is_some_and(|s| s.cut),
        };
        assert!(cut || r.as_ref().is_ok_and(|(t, _, _)| t.is_none()), "cut (by the kalango-agente or the deadline): {r:?}");
        let unsure = Hearing { speech_ms: 4000, sure_ms: 0, voice_ms: 4000, boosted: false, muffled: false };
        let mut again = vec![r.clone()].into_iter();
        let caption = caption_of(&runaway, unsure, &lang, |_| again.next().unwrap_or_else(|| Err("no more".to_string()))).ok().and_then(|c| c.0);
        assert_eq!(caption, None, "never a caption");
        let t1 = Instant::now();
        let (text, took, _) = transcribe_with(&dir, &bin, &speech, "en", &pace).unwrap();
        eprintln!("next: {text:?} in {took:?}");
        assert!(text.is_some() && t1.elapsed() < Duration::from_secs(PIECE_S as u64), "the next piece at once: {:?}", t1.elapsed());
        assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 0, "no piece of sound left behind");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The voice model writes real speech (and its piece of sound is deleted).
    #[test]
    #[ignore = "needs kalango-agente and the LFM3-Audio model (KALANGO_AGENTE)"]
    fn real_speech_is_written() {
        let _alone = model_alone();
        let bin = transcriber().expect("kalango-agente");
        // a folder of its own (another test asking the model at the same time never sees this piece)
        let dir = std::env::temp_dir().join(format!("kalango-cast-real-speech-{}", std::process::id()));
        let (text, took, _) = transcribe_in(&dir, &bin, &speech(), "pt").unwrap();
        eprintln!("texto: {text:?} em {took:?}");
        assert!(text.is_some_and(|t| !looks_made_up(&t, hears(&speech()))), "the model writes it");
        assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 0, "the piece of sound is deleted");
        let _ = std::fs::remove_dir_all(&dir);
    }

    const S: u64 = 1_000_000_000;

    /// The tests that ask the real model take it one at a time: it answers one request at a time, so one test's piece
    /// would wait behind another's (and the times a test checks would be the other's).
    fn model_alone() -> std::sync::MutexGuard<'static, ()> {
        static MODEL: std::sync::Mutex<()> = std::sync::Mutex::new(());
        MODEL.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// A look at "/v/a.mp4": a stretch since `since` s until `until` s (None: it goes on), `media` s in at its end (or at
    /// the look, `at` s).
    fn look(since: f64, until: Option<f64>, media: f64, at: f64) -> Look {
        let ns = |t: f64| (t * S as f64) as u64;
        Look {
            path: PathBuf::from("/v/a.mp4"),
            origin_ns: ns(1.0),
            since_ns: ns(since),
            until_ns: until.map(ns),
            media_s: media,
            at_ns: ns(at),
            air_since_ns: None,
            running: until.is_none(),
        }
    }

    /// What of a piece goes in the recording: all of it when the recording ran through it; the part after the start
    /// (or a resume) and the part before a pause or the stop when it straddles one; nothing said before the recording,
    /// in a pause or after the stop. Its moment is its first kept sample's.
    #[test]
    fn the_part_of_a_piece_inside_the_recording_is_kept() {
        let _alone = tracks_alone();
        const P: u64 = 4 * S;
        // recording since 10 s, 20 s in at the look (30 s)
        let l = look(10.0, None, 20.0, 30.0);
        assert_eq!(place(&l, Some(20 * S), P), Some(Keep { skip_ns: 0, keep_ns: P, at_s: 10.0 }), "all of it, at its first sample");
        assert_eq!(place(&l, Some(8 * S), P), Some(Keep { skip_ns: 2 * S, keep_ns: 2 * S, at_s: 0.0 }), "it straddles the start: from it");
        assert_eq!(place(&l, Some(6 * S + 3 * S / 10), P), None, "0,3 s inside: not worth it");
        assert_eq!(place(&l, Some(5 * S), P), None, "all before the recording");
        assert_eq!(place(&l, None, P), None, "when it began is not known");
        assert_eq!(place(&l, Some(31 * S), P), None, "after the look");
        // said in a pause (27 s to 32 s) and looked at late (the model took long): the resume is after it
        assert_eq!(place(&look(32.0, None, 21.0, 35.0), Some(26 * S), P), None);
        // stopped (or paused) at 25 s, 15 s in then
        let stopped = look(10.0, Some(25.0), 15.0, 30.0);
        assert_eq!(place(&stopped, Some(23 * S), P), Some(Keep { skip_ns: 0, keep_ns: 2 * S, at_s: 13.0 }), "it straddles the stop: up to it");
        assert_eq!(place(&stopped, Some(12 * S), P), Some(Keep { skip_ns: 0, keep_ns: P, at_s: 2.0 }));
        assert_eq!(place(&stopped, Some(26 * S), P), None, "after the stop");
        // the samples kept: whole groups of 3 frames, from where the part starts
        let piece = vec![0.0f32; RATE * CHANNELS * PIECE_S];
        assert_eq!(kept_samples(&piece, &Keep { skip_ns: 2 * S, keep_ns: 2 * S, at_s: 0.0 }), RATE * CHANNELS * 2..RATE * CHANNELS * 4);
        // what is heard and where it goes: the part inside, from the start of the recording
        let (part, kept) = to_hear(&piece, Some(8 * S), Some(l.clone())).unwrap();
        assert_eq!(part.len(), RATE * CHANNELS * 2);
        assert_eq!(kept.map(|k| (k.path, k.at_s, k.len_s)), Some((PathBuf::from("/v/a.mp4"), 0.0, 2.0)));
        assert!(to_hear(&piece, Some(5 * S), Some(l)).is_none(), "the one running did not hear it: nobody does");
        for none_running in [None, Some(stopped)] {
            let (part, kept) = to_hear(&piece, Some(26 * S), none_running).unwrap();
            assert_eq!((part.len(), kept), (piece.len(), None), "in no recording: all of it, for the page only");
        }
        // a caption from the part kept lasts the part
        let dir = std::env::temp_dir().join(format!("kalango-cast-vtt-part-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let rec = dir.join("p.mp4");
        std::fs::write(&rec, b"rec").unwrap();
        CUES.lock().unwrap().clear();
        let kept = Kept { id: identity(&rec, 5), path: rec.clone(), at_s: 22.0, len_s: 2.5, spoken: THEN };
        let h =
            process_piece(&piece[..RATE * CHANNELS * 5 / 2], SURE, Some(kept), "pt", |_| Ok((Some("até logo".into()), Duration::ZERO, None)), true)
                .unwrap();
        assert!(h.unsaved.is_none());
        let (_, cues) = read_vtt(&std::fs::read_to_string(vtt_path(&rec)).unwrap()).unwrap();
        assert_eq!((cues[0].start, cues[0].end), (22.0, 24.5));
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The captions going off with a piece half filled: it is handed over (what was said up to the end of a recording
    /// is not lost); a sliver (under half a second) is not.
    #[test]
    fn the_piece_being_filled_is_handed_over_when_the_captions_go_off() {
        use cast_capture::audio::AudioSink;
        let (tx, rx) = async_channel::bounded(1);
        let (_back_tx, back) = std::sync::mpsc::sync_channel(2);
        static NEVER: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
        let mut s = sink(tx, back);
        s.every = &NEVER;
        for k in 0..125 {
            s.samples(0, &[0.1; 960 * 2], 960, 1_000_000_000 + k * 20_000_000);
        }
        drop(s);
        let Ok(Window::Piece(piece, start)) = rx.try_recv() else { panic!("handed over") };
        assert_eq!((piece.len(), start), (125 * 960 * 2, Some(1_000_000_000)), "2,5 s, from its first sample");
        let (tx, rx) = async_channel::bounded(1);
        let (_back_tx, back) = std::sync::mpsc::sync_channel(2);
        let mut s = sink(tx, back);
        s.every = &NEVER;
        for k in 0..20 {
            s.samples(0, &[0.1; 960 * 2], 960, 1_000_000_000 + k * 20_000_000);
        }
        drop(s);
        assert!(rx.try_recv().is_err(), "0,4 s: not worth it");
    }

    /// When the captions cannot be kept next to the recording (another program's .vtt is there, or the folder cannot
    /// be written), the page is told why; the caption still shows.
    #[test]
    fn captions_that_cannot_be_saved_are_told() {
        let _alone = tracks_alone();
        use std::os::unix::fs::PermissionsExt;
        let dir = std::env::temp_dir().join(format!("kalango-cast-vtt-unsaved-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let say = |rec: &Path| {
            let kept = Kept { id: identity(rec, S), path: rec.to_path_buf(), at_s: 3.0, len_s: 4.0, spoken: THEN };
            CUES.lock().unwrap().clear();
            process_piece(&speech(), SAID_WORD, Some(kept), "pt", |_| Ok((Some("olá".into()), Duration::ZERO, None)), true).unwrap()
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

    /// The spoken language changed in the middle of a recording: its track marks where each starts (L08: Portuguese
    /// and English mixed with no mark), also after the app restarts; with no change, nothing is marked.
    #[test]
    fn a_change_of_the_spoken_language_is_marked_in_its_track() {
        let _alone = tracks_alone();
        let dir = std::env::temp_dir().join(format!("kalango-cast-vtt-lang-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let rec = dir.join("r.mp4");
        std::fs::write(&rec, b"rec").unwrap();
        let id = identity(&rec, 78);
        CUES.lock().unwrap().clear();
        let cue = |at: f64, t: &str| Cue { start: at, end: at + 4.0, text: t.into() };
        add_cue_in(&rec, None, &id, cue(0.0, "bom dia"), Some("pt")).unwrap();
        add_cue_in(&rec, None, &id, cue(4.0, "tudo bem"), Some("pt")).unwrap();
        let one = std::fs::read_to_string(vtt_path(&rec)).unwrap();
        assert!(!one.contains("kalango-idioma"), "one language: nothing marked\n{one}");
        add_cue_in(&rec, None, &id, cue(8.0, "good morning"), Some("en")).unwrap();
        let text = std::fs::read_to_string(vtt_path(&rec)).unwrap();
        assert_eq!(language_starts(&text), vec![(0, "pt".to_string()), (2, "en".to_string())], "{text}");
        let (pt, en) = (text.find("kalango-idioma pt").unwrap(), text.find("kalango-idioma en").unwrap());
        assert!(pt < text.find("bom dia").unwrap() && text.find("tudo bem").unwrap() < en && en < text.find("good morning").unwrap(), "{text}");
        assert!(text.contains(&trf("Spoken language from here: {language}", &[("language", "English".into())])), "{text}");
        assert_eq!(read_vtt(&text).unwrap().1.len(), 3, "the notes are no cues");
        // the app restarts: what was marked stays, and English goes on unmarked
        CUES.lock().unwrap().clear();
        add_cue_in(&rec, None, &id, cue(12.0, "thank you"), Some("en")).unwrap();
        let after = std::fs::read_to_string(vtt_path(&rec)).unwrap();
        assert_eq!(language_starts(&after), vec![(0, "pt".to_string()), (2, "en".to_string())], "{after}");
        assert_eq!(read_vtt(&after).unwrap().1.len(), 4);
        CUES.lock().unwrap().clear();
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A caption is translated from the language it was said in, never into it (L08: the first one after a change to
    /// English went, in Portuguese, to the English track); a caption that says nothing is none (L15).
    #[test]
    fn a_caption_is_translated_from_its_own_language() {
        let h = Heard { text: Some("good morning".into()), ..Heard::default() };
        let job = to_translate(&h, vec!["en".into(), "fr".into()], "en").unwrap();
        assert_eq!(job.from, "en");
        // the model is asked only for French; the English track has the caption as said ([`process_piece`])
        let asked = std::cell::RefCell::new(Vec::new());
        let done = translate_job_with(job, false, |text, to| {
            asked.borrow_mut().push((text.to_string(), to.to_vec()));
            Ok((to.iter().map(|l| (l.clone(), format!("[{l}] {text}"))).collect(), Duration::from_millis(5)))
        });
        assert_eq!(*asked.borrow(), vec![("good morning".to_string(), vec!["fr".to_string()])]);
        assert_eq!(done.texts, vec![("fr".to_string(), "[fr] good morning".to_string())]);
        // only its own language: nothing to translate
        assert!(to_translate(&h, vec!["en".into()], "en").is_none());
        assert!(to_translate(&h, vec![], "en").is_none());
        // said in English in a recording whose main track is Portuguese: translated into Portuguese too, for it
        let kept_pt = Heard { main_language: Some("pt".into()), ..Heard { text: Some("good morning".into()), ..Heard::default() } };
        let job = to_translate(&kept_pt, vec![], "en").unwrap();
        assert_eq!((job.to.clone(), job.main.clone()), (vec!["pt".to_string()], Some("pt".to_string())));
        let job = to_translate(&h, vec!["en".into()], "pt").unwrap();
        assert_eq!(job.from, "pt");
        assert!(!says_something("") && !says_something(" … ") && !says_something("..."));
        assert!(says_something("ok") && says_something("42"));
        assert_eq!(language_name("en"), "English");
    }

    /// The tests that use the recordings' tracks in memory ([`CUES`], one for the whole program) take turns: one clearing
    /// it while another wrote made the other's language marks (and main track's language) go.
    fn tracks_alone() -> std::sync::MutexGuard<'static, ()> {
        static ALONE: std::sync::Mutex<()> = std::sync::Mutex::new(());
        ALONE.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// F18: the spoken language changes in the middle of a recording (Portuguese, then English, then Portuguese again),
    /// with "Translate also into: English": each track keeps its language — the main track (`a.vtt`) Portuguese all
    /// along (the English said reaches it translated), `a.en.vtt` English all along (as said while English is spoken,
    /// translated otherwise) — and in time order.
    #[test]
    fn each_track_keeps_its_language_when_the_spoken_one_changes() {
        let _alone = tracks_alone();
        let dir = std::env::temp_dir().join(format!("kalango-cast-vtt-switch-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let rec = dir.join("aula.mp4");
        std::fs::write(&rec, b"rec").unwrap();
        let id = identity(&rec, 91);
        CUES.lock().unwrap().clear();
        // what is said, in which language, and the model's translation of it
        let said =
            [("pt", "bom dia"), ("pt", "vamos começar"), ("en", "holy shit this is great"), ("en", "thank you"), ("pt", "voltando ao português")];
        let translated = |text: &str, to: &str| format!("[{to}] {text}");
        let chosen = vec![String::from("en")];
        for (k, (lang, text)) in said.iter().enumerate() {
            let kept = Kept { id: id.clone(), path: rec.clone(), at_s: 4.0 * k as f64, len_s: 4.0, spoken: THEN };
            let h = process_piece(&speech(), SAID_WORD, Some(kept), lang, |_| Ok((Some(text.to_string()), Duration::ZERO, None)), true).unwrap();
            assert_eq!(h.main_language.as_deref(), Some("pt"), "the main track stays Portuguese");
            assert!(h.unsaved.is_none());
            if let Some(job) = to_translate(&h, chosen.clone(), lang) {
                let done = translate_job_with(job, true, |t, to| Ok((to.iter().map(|l| (l.clone(), translated(t, l))).collect(), Duration::ZERO)));
                assert!(done.error.is_none() && done.unsaved.is_none());
            }
        }
        let texts = |language: Option<&str>| -> Vec<String> {
            let file = std::fs::read_to_string(vtt_path_for(&rec, language)).unwrap();
            let (_, cues) = read_vtt(&file).unwrap();
            cues.into_iter().map(|c| c.text).collect()
        };
        assert_eq!(
            texts(None),
            ["bom dia", "vamos começar", "[pt] holy shit this is great", "[pt] thank you", "voltando ao português"],
            "the main track: Portuguese all along"
        );
        assert_eq!(
            texts(Some("en")),
            ["[en] bom dia", "[en] vamos começar", "holy shit this is great", "thank you", "[en] voltando ao português"],
            "English all along: as said while spoken, never a hole"
        );
        let main = std::fs::read_to_string(vtt_path(&rec)).unwrap();
        assert!(!main.contains("kalango-idioma"), "one language all along: nothing marked\n{main}");
        assert!(!vtt_path_for(&rec, Some("pt")).exists(), "no second Portuguese track");
        // a translation that comes after a caption said later goes in its place
        let late = |at: f64, t: &str| add_cue_to(&rec, None, &id, Cue { start: at, end: at + 4.0, text: t.into() }).unwrap();
        late(30.0, "depois");
        late(26.0, "antes");
        let (_, cues) = read_vtt(&std::fs::read_to_string(vtt_path(&rec)).unwrap()).unwrap();
        assert!(cues.windows(2).all(|w| w[0].start <= w[1].start), "in time order");
        // the app restarts while it goes on: the main track's language is read back from it (the one its captions are in:
        // one language all along is not marked)
        let rec = dir.join("outra.mp4");
        std::fs::write(&rec, b"rec").unwrap();
        let id = identity(&rec, 92);
        let said = ["bom dia a todos, hoje a gente vai falar de teclados mecânicos", "primeiro a gente escolhe os switches e depois a placa"];
        for (k, t) in said.iter().enumerate() {
            add_cue_in(&rec, None, &id, Cue { start: 4.0 * k as f64, end: 4.0 * k as f64 + 4.0, text: t.to_string() }, Some("pt")).unwrap();
        }
        CUES.lock().unwrap().clear();
        assert_eq!(main_language(&rec, &id).as_deref(), Some("pt"));
        assert_eq!(main_language(&rec, "another recording"), None);
        CUES.lock().unwrap().clear();
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The app restarted while the recording went on: its .vtt goes on (it says which file it belongs to).
    #[test]
    fn the_captions_go_on_after_the_app_restarts() {
        let _alone = tracks_alone();
        let dir = std::env::temp_dir().join(format!("kalango-cast-vtt-restart-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let rec = dir.join("r.mp4");
        std::fs::write(&rec, b"rec").unwrap();
        let id = identity(&rec, 77);
        write_vtt(&rec, &id, &[Cue { start: 0.0, end: 4.0, text: "primeira".into() }]).unwrap();
        // what the app knew is gone (a new process): the file on disk says it is this recording's
        CUES.lock().unwrap().clear();
        add_cue(&rec, &id, Cue { start: 4.0, end: 8.0, text: "segunda".into() }).unwrap();
        let text = std::fs::read_to_string(vtt_path(&rec)).unwrap();
        assert!(text.contains("primeira") && text.contains("segunda"), "{text}");
        let (_, cues) = read_vtt(&text).unwrap();
        assert_eq!(cues.iter().map(|c| c.text.as_str()).collect::<Vec<_>>(), ["primeira", "segunda"]);
        assert_eq!((cues[1].start, cues[1].end), (4.0, 8.0));
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// What the engine's status says: the stretch it records, since when; paused, the stretch before the pause and until
    /// when (what is said in the pause is outside it); stopped, the last recording's last stretch. Not saying since
    /// when: nothing can be placed.
    #[test]
    fn what_is_said_in_a_pause_or_after_the_stop_is_never_kept() {
        let v = json!({"recording": true, "paused": false, "path": "/v/a.mp4", "duration_s": 12.0, "running_since_ns": 5, "stretch_since_ns": 5, "origin_ns": 3});
        let running = Look {
            path: PathBuf::from("/v/a.mp4"),
            origin_ns: 3,
            since_ns: 5,
            until_ns: None,
            media_s: 12.0,
            at_ns: 9,
            air_since_ns: None,
            running: true,
        };
        assert_eq!(recording_of(&v, 9), Some(running.clone()));
        let mut paused = v.clone();
        paused["paused"] = json!(true);
        paused["running_since_ns"] = json!(0);
        paused["paused_since_ns"] = json!(8);
        assert_eq!(recording_of(&paused, 9), Some(Look { until_ns: Some(8), ..running.clone() }));
        let mut old = paused.clone();
        old.as_object_mut().unwrap().remove("paused_since_ns");
        assert_eq!(recording_of(&old, 9), None, "paused, an engine that does not say since when: fails closed");
        let mut unknown = v.clone();
        unknown.as_object_mut().unwrap().remove("running_since_ns");
        assert_eq!(recording_of(&unknown, 9), None, "an engine that does not say since when it runs: fails closed");
        assert_eq!(recording_of(&json!({"recording": false}), 9), None);
        let stopped = json!({"recording": false, "last": {"path": "/v/a.mp4", "origin_ns": 3, "since_ns": 5, "until_ns": 8, "media_s": 6.0}});
        assert_eq!(recording_of(&stopped, 9), Some(Look { until_ns: Some(8), media_s: 6.0, running: false, ..running }));
    }

    /// The `.vtt` read back to go on with is only a regular file of ours, never through a link, never a pipe (that
    /// would hold the worker), never a huge one.
    #[test]
    fn the_vtt_read_back_is_a_small_regular_file() {
        let dir = std::env::temp_dir().join(format!("kalango-cast-vtt-read-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let outside = dir.join("outside.vtt");
        std::fs::write(&outside, vtt_of(&[Cue { start: 0.0, end: 4.0, text: "de fora".into() }], Some("1-2"), &[])).unwrap();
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
        let _alone = tracks_alone();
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
            let l = Look {
                path: rec.clone(),
                origin_ns: o,
                since_ns: o,
                until_ns: None,
                media_s: at + 4.0,
                at_ns: start + 4 * S,
                air_since_ns: None,
                running: true,
            };
            let piece = speech();
            let (part, kept) = to_hear(&piece, Some(start), Some(l)).unwrap();
            process_piece(part, SAID_WORD, kept, "pt", |_| Ok((Some(t.to_string()), Duration::ZERO, None)), true).unwrap()
        };
        std::fs::remove_file(vtt_path(&rec)).ok();
        CUES.lock().unwrap().clear();
        let h = say("primeira", 4.0);
        assert_eq!(h.kept.map(|k| (k.path, k.at_s)), Some((rec.clone(), 4.0)), "the first piece is kept (no earlier look needed)");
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
        CUES.lock().unwrap().clear();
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
        let r = transcribe_in(&dir, Path::new("/bin/true"), &speech(), "pt").unwrap();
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
        assert!(long.chars().count() > 600);
        let t = text_of(&json!({"texto": long}).to_string()).unwrap();
        assert_eq!(t.chars().count(), 400, "{t}");
        assert!(long.starts_with(&t));
    }

    /// A caption is text, never markup: "&", "<" and ">" are escaped in the .vtt as WebVTT asks, and read back as said.
    #[test]
    fn a_caption_with_ampersands_and_angle_brackets_is_valid_webvtt() {
        let said = "P&D <3 e a>b; em HTML, &lt; é < e &amp; é &";
        let v = vtt_of(&[Cue { start: 0.0, end: 4.0, text: said.into() }], Some("1-2"), &[]);
        assert!(v.contains("\nP&amp;D &lt;3 e a&gt;b; em HTML, &amp;lt; é &lt; e &amp;amp; é &amp;\n"), "{v}");
        let body = v.split("\n\n").filter(|b| b.contains(" --> ")).collect::<String>();
        assert!(!body.contains('<') && !body.replace("&amp;", "").replace("&lt;", "").replace("&gt;", "").contains('&'), "{body}");
        let (_, cues) = read_vtt(&v).unwrap();
        assert_eq!(cues[0].text, said, "read back as said (going on after a restart never escapes twice)");
        assert_eq!(read_vtt(&vtt_of(&cues, Some("1-2"), &[])).unwrap().1, cues);
    }

    /// Once two pieces went round, the capture thread allocates nothing per piece: the worker gives each piece back
    /// to be filled again (a piece is 1,5 MB).
    #[test]
    fn a_piece_is_filled_again_never_allocated() {
        use cast_capture::audio::AudioSink;
        static NEVER: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
        let (tx, rx) = async_channel::bounded(WINDOWS_WAITING);
        let (back_tx, back) = std::sync::mpsc::sync_channel(WINDOWS_WAITING + 2);
        let mut s = sink(tx, back);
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
                    Ok(Window::Early(p, _)) => back_tx.try_send(p).unwrap(),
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
        // the worker busy for 40 s (the model is slow): once its queue is full (the windows that may wait, the buffer of
        // the last of them made the first time it waits), the pieces it cannot take are dropped, their buffer filled again
        let mut at = 100_000_000_000i64;
        let mut busy = |s: &mut PieceSink, n: usize| {
            for _ in 0..n {
                at += 20_000_000;
                s.samples(0, &chunk, 960, at);
            }
        };
        busy(&mut s, 200 * WINDOWS_WAITING);
        let before = crate::counting::allocations();
        busy(&mut s, 2000);
        assert_eq!(crate::counting::allocations() - before, 0, "allocations while the worker is busy");
        assert_eq!(rx.len(), WINDOWS_WAITING, "the pieces that may wait wait, the others were dropped");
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
        let mut s = sink(tx, back);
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
                        Window::Early(b, _) => (true, b),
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
        let mut busy = sink(tx2, std::sync::mpsc::sync_channel(1).1);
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

    /// The capture's sink reads the app's mute, the Studio gives the page its own microphone switch, and the page follows
    /// it (what it does then: [`the_captions_follow_the_studios_microphone`]).
    #[test]
    fn the_page_is_wired_to_the_studios_microphone() {
        assert!(std::ptr::eq(PieceSink::new(async_channel::bounded(1).0, std::sync::mpsc::sync_channel(1).1).ear, &EAR));
        assert!(include_str!("studio.rs").contains("crate::captions::page(&mic_switch)"));
        let code = include_str!("captions.rs").split("mod tests {").next().unwrap();
        assert!(code.split("pub fn page(mic: &gtk::Switch)").nth(1).unwrap().contains("    follow_mic(mic);\n"));
    }

    /// The captions hear the microphone only while the Studio's switch has it on: when the page is made (the app
    /// starting), at each change, and from the Audio page's M (the same switch).
    #[test]
    #[ignore = "needs a display"]
    fn the_captions_follow_the_studios_microphone() {
        use gtk::prelude::*;
        crate::gtk_thread::on_gtk(|| {
            let muted = || EAR.closed();
            let mic = gtk::Switch::new();
            let page = page(&mic);
            assert!(muted(), "off when the app starts");
            mic.set_active(true);
            assert!(!muted());
            let audio = crate::audio::page(
                gtk::Switch::new(),
                mic.clone(),
                gtk::CheckButton::new(),
                gtk::Label::new(None),
                // the Studio's Mute buttons, hidden: no recording takes the sound (M is the switch then)
                [gtk::ToggleButton::builder().visible(false).build(), gtk::ToggleButton::builder().visible(false).build()],
            );
            let mut todo: Vec<gtk::Widget> = vec![audio.upcast()];
            let mut m = None;
            while let (None, false) = (&m, todo.is_empty()) {
                let w = todo.remove(0);
                m = w.downcast_ref::<gtk::ToggleButton>().filter(|b| b.label().as_deref() == Some("M")).cloned();
                let mut c = w.first_child();
                while let Some(x) = c {
                    c = x.next_sibling();
                    todo.push(x);
                }
            }
            let m = m.expect("the microphone's M (the first strip's)");
            m.set_active(true);
            assert!(muted() && !mic.is_active(), "the Audio page's M");
            m.set_active(false);
            assert!(!muted());
            // the recording's mute too: heard again only once nobody mutes it
            set_muted(Mute::Recording, true);
            mic.set_active(false);
            set_muted(Mute::Recording, false);
            assert!(muted(), "off in the Studio");
            set_muted(Mute::Recording, true);
            mic.set_active(true);
            assert!(muted(), "muted in the recording");
            set_muted(Mute::Recording, false);
            assert!(!muted());
            drop(page);
        });
    }

    /// What may go out of what was said (the captions on the picture, the live's track): words of this very recording,
    /// said since it runs without a pause and since the live began — never in a pause (then resumed), before a pause but
    /// written after it, just before going live, in a recording without the microphone, or while the engine does not say.
    #[test]
    fn only_what_was_said_on_the_air_goes_out() {
        let rec = std::env::temp_dir().join(format!("kalango-cast-no-ar-{}.mp4", std::process::id()));
        std::fs::write(&rec, b"").unwrap();
        let status = |more: Value| {
            let mut v = json!({"recording": true, "paused": false, "path": rec, "origin_ns": S, "running_since_ns": S, "speech_since_ns": S, "duration_s": 60.0, "captures_mic": true});
            v.as_object_mut().unwrap().extend(more.as_object().unwrap().clone());
            v
        };
        // a piece of 4 s that began at `t` (s), heard when the recording looked so, its caption ready when it looks so
        let piece = vec![0.0f32; RATE * CHANNELS * PIECE_S];
        let goes = |t: u64, heard: &Value, ready: &Value, at: u64| {
            let (part, kept) = to_hear(&piece, Some(t * S), recording_of(heard, (t + 4) * S)).unwrap_or((&[], None));
            let air = kept.as_ref().and_then(|k| airable(recording_of(ready, at * S).as_ref(), k));
            let h = Heard { text: Some("palavras".into()), air, kept, ..Heard::default() };
            assert!(to_the_live(&h, false).is_none(), "not ticked");
            assert!(
                to_the_live(&Heard { early: true, ..Heard { air, kept: h.kept.clone(), text: h.text.clone(), ..Heard::default() } }, true).is_none()
            );
            to_the_live(&h, true).map(|s| (s.from_ns as f64 / 1e9, part.len() / RATE / CHANNELS))
        };
        let on = status(json!({}));
        assert_eq!(goes(10, &on, &on, 15), Some((10.0, 4)));
        // spoken in a pause (10 to 20 s), then resumed
        let paused = status(json!({"paused": true, "running_since_ns": 0, "stretch_since_ns": S, "paused_since_ns": 10 * S, "speech_since_ns": 0}));
        let resumed = status(json!({"running_since_ns": 20 * S, "speech_since_ns": 20 * S}));
        assert_eq!(goes(12, &paused, &paused, 17), None, "in the pause");
        assert_eq!(goes(12, &paused, &resumed, 21), None, "in the pause, ready after it");
        assert_eq!(goes(12, &resumed, &resumed, 21), None);
        assert_eq!(goes(18, &resumed, &resumed, 23), Some((20.0, 2)), "only its part since it resumed (what the model heard)");
        // said before the pause, transcribed after it
        assert_eq!(goes(5, &on, &paused, 11), None, "paused since");
        assert_eq!(goes(5, &on, &resumed, 21), None, "a late transcription");
        // just before going live (at 30 s)
        let live = status(json!({"speech_since_ns": 30 * S}));
        assert_eq!(goes(25, &on, &live, 31), None);
        assert_eq!(goes(28, &live, &live, 33), None, "across its start");
        assert_eq!(goes(30, &live, &live, 35), Some((30.0, 4)));
        // no microphone in it; an engine that does not say; another recording by now; stopped
        let no_mic = status(json!({"captures_mic": false, "speech_since_ns": 0}));
        assert_eq!(recording_of(&no_mic, 5), None);
        assert_eq!(goes(10, &no_mic, &no_mic, 15), None);
        assert_eq!(goes(10, &on, &status(json!({"speech_since_ns": null})), 15), None);
        assert_eq!(goes(10, &on, &status(json!({"origin_ns": 2 * S})), 15), None);
        assert_eq!(goes(10, &on, &json!({"recording": false}), 15), None);
        let _ = std::fs::remove_file(&rec);
    }

    /// Every place the app sends words to (the `.vtt`, a translation's, the Director, the live's track, a recording's captions
    /// picture) × everything that must silence them × when they come: on time; late (the recording went on meanwhile); with
    /// the worker so far behind that it hears the sound late; and with the scene's picture made anew after (a switch). Through
    /// the app's own pipeline: the microphone's sink, the cut to the recording, the piece, the translator, [`publish`].
    #[test]
    fn nothing_said_in_a_window_reaches_anyone() {
        use cast_capture::audio::AudioSink as _;
        use std::cell::{Cell, RefCell};
        use std::rc::Rc;
        const KEPT: &[&str] = &["vtt", "translation", "director"];
        const ALL: &[&str] = &["vtt", "translation", "director", "live", "picture"];
        static MUTE: Ear = Ear::new();
        let dir = std::env::temp_dir().join(format!("kalango-cast-janelas-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        // the recording started at 10 s; the words are said from 20 to 24 s, ready at 25 s (on time) or at 35 s (late)
        let on = |more: Value| {
            let mut v = json!({"recording": true, "paused": false, "captures_mic": true, "origin_ns": 10 * S, "running_since_ns": 10 * S, "speech_since_ns": 10 * S, "duration_s": 60.0});
            v.as_object_mut().unwrap().extend(more.as_object().unwrap().clone());
            v
        };
        let paused =
            |at: u64| on(json!({"paused": true, "stretch_since_ns": 10 * S, "paused_since_ns": at * S, "running_since_ns": 0, "speech_since_ns": 0}));
        let resumed = on(json!({"running_since_ns": 30 * S, "speech_since_ns": 30 * S}));
        let stopped = |at: u64| json!({"recording": false, "last": {"origin_ns": 10 * S, "since_ns": 10 * S, "until_ns": at * S, "media_s": 5.0}});
        let muted_at = |at: u64| on(json!({"mic_muted_since_ns": at * S, "speech_since_ns": 0}));
        let back = on(json!({"mic_back_ns": 30 * S, "speech_since_ns": 30 * S}));
        let stopped_muted = |at: u64| json!({"recording": false, "last": {"origin_ns": 10 * S, "since_ns": 10 * S, "until_ns": 25 * S, "media_s": 15.0, "mic_muted_since_ns": at * S}});
        // what not even the page may show
        const SILENT: [&str; 5] = ["muted", "muted by another program", "muted, and back right after", "muted from its start", "in a pause"];
        // (what happened, muted, the engine's word at 25 s and at 35 s, who gets the words: on time, late, heard late)
        type Case<'a> = (&'a str, bool, Value, Value, [&'a [&'a str]; 3]);
        let cases: Vec<Case> = vec![
            ("on the air", false, on(json!({})), on(json!({})), [ALL, ALL, ALL]),
            ("in a pause", false, paused(15), resumed.clone(), [&[], &[], &[]]),
            ("before a pause", false, paused(24), resumed, [KEPT, KEPT, &[]]),
            ("before the live", false, on(json!({"speech_since_ns": 24 * S})), on(json!({"speech_since_ns": 24 * S})), [KEPT, KEPT, KEPT]),
            (
                "before the recording",
                false,
                json!({"recording": false}),
                on(json!({"origin_ns": 30 * S, "running_since_ns": 30 * S, "speech_since_ns": 30 * S})),
                [&[], &[], &[]],
            ),
            ("after the stop", false, stopped(15), stopped(15), [&[], &[], &[]]),
            ("right before the stop", false, stopped(24), stopped(24), [KEPT, KEPT, KEPT]),
            ("muted", true, on(json!({})), on(json!({})), [&[], &[], &[]]),
            // muted by whoever, the app's ear not knowing (yet): the engine's word is enough
            (SILENT[1], false, muted_at(15), back.clone(), [&[], &[], &[]]),
            (SILENT[2], false, muted_at(15), on(json!({"mic_back_ns": 24 * S, "speech_since_ns": 24 * S})), [&[], &[], &[]]),
            (SILENT[3], false, muted_at(10), back.clone(), [&[], &[], &[]]),
            ("muted until the stop", false, stopped_muted(15), stopped_muted(15), [&[], &[], &[]]),
            ("before a mute", false, muted_at(24), back, [KEPT, KEPT, &[]]),
            (
                "with no microphone in it",
                false,
                on(json!({"captures_mic": false, "speech_since_ns": 0})),
                on(json!({"captures_mic": false})),
                [&[], &[], &[]],
            ),
            ("an engine that does not say", false, on(json!({"speech_since_ns": null})), on(json!({"speech_since_ns": null})), [KEPT, KEPT, KEPT]),
        ];
        let got: Rc<RefCell<Vec<&'static str>>> = Rc::default();
        let (told, sent) = (got.clone(), got.clone());
        on_line(move |_, _, _, _| told.borrow_mut().push("director"));
        set_live_sender(move |_, _, _| sent.borrow_mut().push("live"));
        let n = Cell::new(0);
        for (name, muted, at_25, at_35, expected) in &cases {
            for (mode, want) in ["on time", "late", "heard late"].into_iter().zip(expected) {
                n.set(n.get() + 1);
                let rec = dir.join(format!("g{}.mp4", n.get()));
                std::fs::write(&rec, b"").unwrap();
                let look = |v: &Value, at: u64| {
                    let mut v = v.clone();
                    v["path"] = json!(rec);
                    if v.get("last").is_some() {
                        v["last"]["path"] = json!(rec);
                    }
                    recording_of(&v, at * S)
                };
                let (hears_at, ready_at) = match mode {
                    "on time" => (look(at_25, 25), look(at_25, 25)),
                    "late" => (look(at_25, 25), look(at_35, 35)),
                    _ => (look(at_35, 35), look(at_35, 35)),
                };
                // the microphone
                MUTE.set_at(Mute::Recording, *muted, 0);
                let (tx, rx) = async_channel::bounded(2);
                let mut mic = sink(tx, std::sync::mpsc::sync_channel(1).1);
                mic.ear = &MUTE;
                for k in 0..200 {
                    mic.samples(0, &[0.2; 960 * 2], 960, (20 * S + k * 20_000_000) as i64);
                }
                let Ok(Window::Piece(piece, start)) = rx.try_recv() else { panic!("a piece") };
                // the worker
                let (part, kept) = to_hear(&piece, start, hears_at).unwrap_or((&[], None));
                let hearing = if part.iter().any(|x| *x != 0.0) { SURE } else { Hearing::default() };
                let model = |_: &[f32]| Ok((Some("a reunião ficou para a quinta-feira".to_string()), Duration::ZERO, None));
                let heard = process_piece(part, hearing, kept, "pt", model, true);
                crate::caption_layer::set_on(false);
                crate::caption_layer::set_on(true);
                crate::caption_layer::set_recording(true);
                got.borrow_mut().clear();
                if let Some(mut h) = heard {
                    h.air = h.kept.as_ref().and_then(|k| airable(ready_at.as_ref(), k));
                    if let Some(job) = to_translate(&h, vec!["en".into()], "pt") {
                        translate_job_with(job, true, |_, _| Ok((vec![("en".into(), "the meeting".into())], Duration::ZERO)));
                    }
                    publish(&h, true);
                }
                let mut to: Vec<&str> = got.borrow().clone();
                to.extend(vtt_path(&rec).exists().then_some("vtt"));
                to.extend(vtt_path_for(&rec, Some("en")).exists().then_some("translation"));
                // the picture of the scene on the air, and that of one switched to (made anew)
                for width in [640, 800] {
                    use crate::scenes::{CaptionStyle, Purpose};
                    let spec = crate::caption_layer::Spec {
                        purpose: Purpose::Record,
                        format: cast_core::Format::Landscape,
                        width,
                        height: 120,
                        size: 36,
                        style: CaptionStyle::Band,
                    };
                    let shows = cast_core::picture::load(&crate::caption_layer::picture(spec).unwrap()).unwrap();
                    to.extend((shows.words != cast_core::picture::Words::Captions(None)).then_some("picture"));
                }
                to.sort_unstable();
                let mut want: Vec<&str> = want.iter().flat_map(|w| std::iter::repeat_n(*w, if *w == "picture" { 2 } else { 1 })).collect();
                want.sort_unstable();
                assert_eq!(to, want, "said {name}, {mode}");
                if SILENT.contains(name) {
                    assert_eq!(crate::caption_layer::line_for(crate::scenes::CaptionStyle::Band), None, "shown on the page: said {name}, {mode}");
                }
            }
        }
        crate::caption_layer::set_on(false);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// An early look says when it began (its part of the piece before counted), and leaves that part out when there is a
    /// hole in the sound between them (it would be dated wrong).
    #[test]
    fn an_early_look_says_when_it_was_said() {
        use cast_capture::audio::AudioSink;
        static EACH: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(1);
        let (tx, rx) = async_channel::bounded(2);
        let (back_tx, back) = std::sync::mpsc::sync_channel(4);
        back_tx.send(Vec::new()).unwrap();
        let mut s = sink(tx, back);
        s.every = &EACH;
        let voice = vec![0.1f32; 960 * 2];
        let feed = |s: &mut PieceSink, from_ns: u64, seconds: u64| {
            let mut got = Vec::new();
            for b in 0..seconds * 50 {
                s.samples(0, &voice, 960, (from_ns + b * 20_000_000) as i64);
                while let Ok(w) = rx.try_recv() {
                    let b = match w {
                        Window::Early(b, at) => {
                            got.push((at.unwrap() / S, b.len() / RATE / CHANNELS));
                            b
                        }
                        Window::Piece(b, _) => b,
                    };
                    let _ = back_tx.try_send(b);
                }
            }
            got
        };
        assert_eq!(feed(&mut s, 10 * S, 5), vec![(10, 1), (10, 2), (10, 3), (11, 4)]);
        // the rest of that piece, then one after a hole of 20 s
        assert_eq!(feed(&mut s, 15 * S, 3), vec![(12, 4), (13, 4)]);
        assert_eq!(feed(&mut s, 38 * S, 1), vec![(38, 1)], "what came before the hole is left out");
    }

    /// Muted, what the microphone gives is silence in the piece, sample for sample (the pieces' times stay right), and
    /// so to the early looks; what was said before and after the mute stays; no speech while muted reaches anything.
    #[test]
    fn nothing_said_while_muted_reaches_the_captions() {
        use cast_capture::audio::AudioSink;
        static EACH: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(1);
        static QUIET: Ear = Ear::new();
        let (tx, rx) = async_channel::bounded(8);
        let (back_tx, back) = std::sync::mpsc::sync_channel(4);
        let mut s = sink(tx, back);
        (s.every, s.ear) = (&EACH, &QUIET);
        let voice = vec![0.5f32; 960 * 2];
        let second = |s: &mut PieceSink, k: u64| {
            for b in 0..50 {
                s.samples(0, &voice, 960, (5 * S + (k * 50 + b) * 20_000_000) as i64);
            }
        };
        // 1 s spoken, 2 s muted, then spoken to the end of the piece (and 1 s more)
        second(&mut s, 0);
        QUIET.set_at(Mute::Recording, true, 6 * S);
        second(&mut s, 1);
        // (unmuted, but what comes now was captured while muted: silence too)
        QUIET.set_at(Mute::Recording, false, 8 * S);
        second(&mut s, 2);
        second(&mut s, 3);
        second(&mut s, 4);
        let mut pieces = Vec::new();
        while let Ok(w) = rx.try_recv() {
            match w {
                Window::Piece(p, start) => pieces.push((p, start)),
                Window::Early(p, _) => {
                    assert!(p.iter().take(960 * 2).all(|x| *x == 0.5), "an early look holds what was said before");
                    let _ = back_tx.try_send(p);
                }
            }
        }
        assert_eq!(pieces.len(), 1);
        let (p, start) = &pieces[0];
        assert_eq!((p.len(), *start), (RATE * CHANNELS * PIECE_S, Some(5 * S)), "whole, at its time");
        let secs = |a: usize, b: usize| &p[a * RATE * CHANNELS..b * RATE * CHANNELS];
        assert!(secs(0, 1).iter().all(|x| *x == 0.5), "said before");
        assert!(secs(1, 3).iter().all(|x| *x == 0.0), "muted: silence");
        assert!(secs(3, 4).iter().all(|x| *x == 0.5), "said after");
        // muted all along: the gate hears nothing
        QUIET.set_at(Mute::Studio, true, 10 * S);
        for k in 5..9 {
            second(&mut s, k);
        }
        let Ok(Window::Piece(silent, _)) = rx.try_recv() else { panic!("a piece") };
        assert!(silent[RATE * CHANNELS..].iter().all(|x| *x == 0.0));
        assert!(!hears(&silent).is_speech());
    }

    #[test]
    fn the_sink_hands_over_whole_pieces() {
        use cast_capture::audio::AudioSink;
        static NEVER: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
        let (tx, rx) = async_channel::bounded(2);
        let mut s = sink(tx, std::sync::mpsc::sync_channel(1).1);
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
        let mut u = sink(async_channel::bounded(1).0, std::sync::mpsc::sync_channel(1).1);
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
        let (text, took, _) = transcribe_in(&dir, &bin, &pcm, "pt").unwrap();
        println!("texto: {text:?} em {took:?}");
        assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 0, "the piece of sound is deleted");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The band measures of each piece of a corpus (KALANGO_CAST_CORPUS) at its level, 0.5 dB up and down, under a high
    /// shelf at 2 kHz of +-1.5 and +-3 dB, and under a broad tilt (a shelf at 500 Hz) of +-3 dB: whether it is speech,
    /// the verdict, the rise and the tilt ([`band_rises`]) — for measuring how an equaliser moves them.
    #[test]
    #[ignore = "needs a corpus (KALANGO_CAST_CORPUS)"]
    fn bands_under_equalisers() {
        let dirs = std::env::var("KALANGO_CAST_CORPUS").expect("KALANGO_CAST_CORPUS");
        let mut files: Vec<PathBuf> = dirs
            .split(':')
            .flat_map(|d| std::fs::read_dir(d).unwrap().flatten().map(|e| e.path()))
            .filter(|p| p.extension().is_some_and(|e| e == "f32"))
            .collect();
        files.sort();
        let mut gate = Gate::new().unwrap();
        for p in &files {
            let raw = std::fs::read(p).unwrap();
            let pcm: Vec<f32> = raw.as_chunks::<4>().0.iter().map(|b| f32::from_le_bytes(*b)).collect();
            let scaled = |db: f32| pcm.iter().map(|v| v * 10f32.powf(db / 20.0)).collect::<Vec<f32>>();
            let mut line = String::new();
            for (tag, v) in [
                ("0", pcm.clone()),
                ("+0.5", scaled(0.5)),
                ("-0.5", scaled(-0.5)),
                ("hs+1.5", shelved(&pcm, 2000.0, 1.5)),
                ("hs-1.5", shelved(&pcm, 2000.0, -1.5)),
                ("hs+3", shelved(&pcm, 2000.0, 3.0)),
                ("hs-3", shelved(&pcm, 2000.0, -3.0)),
                ("tl+3", shelved(&pcm, 500.0, 3.0)),
                ("tl-3", shelved(&pcm, 500.0, -3.0)),
            ] {
                let h = gate.hear(&v);
                line.push_str(&format!(
                    "\t{tag}={}/{}/{:.2}/{:.2}",
                    u8::from(h.is_speech()),
                    u8::from(h.muffled),
                    gate.last_bands.1,
                    gate.last_bands.2
                ));
            }
            println!("VAR\t{}{line}", p.file_stem().unwrap().to_string_lossy());
        }
    }

    /// What the gate hears in each piece of a corpus (KALANGO_CAST_CORPUS, folders of raw float stereo 48 kHz pieces, ":"
    /// between them) without the voice model: the hearing, the gain and the two bands' rises ([`band_rises`]), one line
    /// a piece — for measuring.
    #[test]
    #[ignore = "needs a corpus (KALANGO_CAST_CORPUS)"]
    fn bands_of_a_corpus() {
        let dirs = std::env::var("KALANGO_CAST_CORPUS").expect("KALANGO_CAST_CORPUS");
        let mut files: Vec<PathBuf> = dirs
            .split(':')
            .flat_map(|d| std::fs::read_dir(d).unwrap().flatten().map(|e| e.path()))
            .filter(|p| p.extension().is_some_and(|e| e == "f32"))
            .collect();
        files.sort();
        let mut gate = Gate::new().unwrap();
        for p in &files {
            let raw = std::fs::read(p).unwrap();
            let pcm: Vec<f32> = raw.as_chunks::<4>().0.iter().map(|b| f32::from_le_bytes(*b)).collect();
            let heard = gate.hear(&pcm);
            let name = p.file_stem().unwrap().to_string_lossy();
            println!("BANDS\t{name}\t{heard:?}\tgain={}\tbands={}/{}/{}", gate.last_gain_db, gate.last_bands.0, gate.last_bands.1, gate.last_bands.2);
        }
    }

    /// Each piece (raw float stereo 48 kHz, `*.f32`) in the folders of KALANGO_CAST_CORPUS (separated by `:`) through
    /// what makes a caption: the gate ([`Gate`]) and, when it passes, the real voice model in each language of
    /// KALANGO_CAST_LANGS (`pt,en,es`; pt when unset). One line per piece and language: what the detector heard, the
    /// model's answer and whether it is a caption ([`looks_made_up`]).
    /// `KALANGO_CAST_CORPUS=… KALANGO_AGENTE=… cargo test -p kalango-cast-app corpus -- --ignored --nocapture`.
    /// With KALANGO_CAST_PROBE every answer of up to three cuts is printed (`answers=`), for
    /// [`recorded_answers_through_the_rule`].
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
        let (mut passed, mut captions, mut errors, mut second_calls, mut gate) = (0, 0, 0, 0, Gate::new().unwrap());
        for p in &files {
            let name = p.file_stem().unwrap().to_string_lossy().to_string();
            let raw = std::fs::read(p).unwrap();
            let pcm: Vec<f32> = raw.as_chunks::<4>().0.iter().map(|b| f32::from_le_bytes(*b)).collect();
            let heard = gate.hear(&pcm);
            if !heard.is_speech() {
                println!("{name}\tgate=false\t{heard:?}");
                continue;
            }
            passed += 1;
            for lang in langs.split(',') {
                // an error (a model cut for running on, a failure) is never a caption
                let (mut first, mut calls, mut sures, mut every) = (None, 0, Vec::new(), Vec::new());
                let r = caption_of(&pcm, heard, lang, |p| {
                    calls += 1;
                    let r = transcribe_in(&dir, &bin, p, lang);
                    sures.push(r.as_ref().ok().and_then(|(_, _, s)| *s));
                    every.push(json!(r.as_ref().ok().map(|(t, _, s)| json!({"t": t, "c": s.map(|s| s.mean), "cut": s.map(|s| s.cut)}))));
                    if first.is_none() {
                        first = Some(r.as_ref().ok().and_then(|(t, _, _)| t.clone()));
                    }
                    r
                });
                let (caption, took, error, second) = match r {
                    Ok((c, took, second)) => (c.is_some(), took, None, second),
                    Err(e) => (false, Duration::ZERO, Some(e), None),
                };
                let text = first.flatten();
                second_calls += usize::from(calls > 1);
                captions += usize::from(caption);
                errors += usize::from(error.is_some());
                let error = error.map(|e| format!("\terror={e}")).unwrap_or_default();
                let mut second = second.map(|t| format!("\tsecond={t:?}")).unwrap_or_default();
                // (KALANGO_CAST_PROBE: the answers on the later cuts also where none was asked, up to three in all, to see
                // what another rule would do with them)
                if text.is_some() && std::env::var_os("KALANGO_CAST_PROBE").is_some() {
                    let skip = (SECOND_CUT_MS as usize * RATE / 1000).min(pcm.len() / CHANNELS / 4) * CHANNELS;
                    while every.len() < 3 && skip > 0 {
                        let r = transcribe_in(&dir, &bin, &pcm[every.len() * skip..], lang);
                        let (t, s) = r.as_ref().ok().map(|(t, _, s)| (t.clone(), *s)).unwrap_or_default();
                        every.push(json!(r.as_ref().ok().map(|(t, _, s)| json!({"t": t, "c": s.map(|s| s.mean), "cut": s.map(|s| s.cut)}))));
                        if second.is_empty() {
                            sures.push(s);
                            second = format!("\tprobe={t:?}");
                        }
                    }
                }
                let sures = sures
                    .iter()
                    .map(|s| s.map(|s| format!("{:.4}/{:.4}/{}", s.mean, s.least.unwrap_or(-1.0), u8::from(s.cut))).unwrap_or_default())
                    .collect::<Vec<_>>()
                    .join(",");
                println!(
                    "{name}\tgate=true\t{heard:?}\t{lang}\t{:.1}s\t{text:?}\tcaption={caption}{error}{second}\tsure={sures}\tgain={}\tbands={}/{}/{}\tanswers={}",
                    took.as_secs_f64(),
                    gate.last_gain_db,
                    gate.last_bands.0,
                    gate.last_bands.1,
                    gate.last_bands.2,
                    Value::Array(every)
                );
            }
        }
        println!(
            "pieces: {}, through the gate: {passed}, captions: {captions}, errors (no caption): {errors}, second answers: {second_calls}",
            files.len()
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The rule as it is now over answers the real model gave before (the corpus test's `answers=` lines, with
    /// KALANGO_CAST_PROBE): each piece's hearing, language and answers on its cuts go through [`caption_of`] again,
    /// the answers handed back in the order it asks for them. One line per piece and language: its name, language,
    /// caption (`-`: none; `!`: it asked for an answer that was not recorded) and the language of its first answer
    /// ([`language_of`], `-`: not clear). KALANGO_CAST_REPLAY: the logs, separated
    /// by `:`, each with `=seconds` when its pieces are not 4 s (only a short piece's cut depends on it). Every rule can
    /// so be measured on every corpus the critics and the builder recorded, by the code itself.
    #[test]
    #[ignore = "needs recorded answers (KALANGO_CAST_REPLAY)"]
    fn recorded_answers_through_the_rule() {
        let logs = std::env::var("KALANGO_CAST_REPLAY").expect("KALANGO_CAST_REPLAY");
        let hearing = |s: &str| {
            let n = |k: &str| s.split(&format!("{k}: ")).nth(1).and_then(|r| r.split([',', ' ', '}']).next()).unwrap_or("0").to_string();
            Hearing {
                speech_ms: n("speech_ms").parse().unwrap(),
                sure_ms: n("sure_ms").parse().unwrap(),
                voice_ms: n("voice_ms").parse().unwrap(),
                boosted: n("boosted") == "true",
                muffled: false,
            }
        };
        for spec in logs.split(':') {
            let (path, secs) = spec.split_once('=').map_or((spec, 4.0), |(p, s)| (p, s.parse::<f64>().unwrap()));
            let piece = vec![0.0f32; (secs * RATE as f64) as usize * CHANNELS];
            let text = std::fs::read_to_string(path).unwrap();
            for line in text.lines().filter(|l| l.contains("\tgate=true\t") && l.contains("\tanswers=")) {
                let f: Vec<&str> = line.rsplit(" ... ").next().unwrap().split('\t').collect();
                let bands: Vec<f32> = line
                    .split("\tbands=")
                    .nth(1)
                    .and_then(|b| b.split('\t').next())
                    .map(|b| b.split('/').filter_map(|x| x.parse().ok()).collect())
                    .unwrap_or_default();
                let muffled = bands.len() == 3 && muffled(bands[1], bands[2]);
                let (name, heard, lang) = (f[0], Hearing { muffled, ..hearing(f[2]) }, f[3]);
                let answers: Vec<Value> = serde_json::from_str(line.split("\tanswers=").nth(1).unwrap()).unwrap();
                // the language its first answer is in, as the page's warning reads it
                let first_in = answers.first().and_then(|a| a["t"].as_str()).and_then(answer_language).unwrap_or("-");
                let mut next = answers.into_iter();
                let r = caption_of(&piece, heard, lang, |_| {
                    let a = next.next().ok_or_else(|| "not recorded".to_string())?;
                    if a.is_null() {
                        return Err("an error".to_string());
                    }
                    let sure = a["c"].as_f64().map(|m| Sure { mean: m as f32, least: None, cut: a["cut"].as_bool().unwrap_or(false) });
                    Ok((a["t"].as_str().map(str::to_string), Duration::ZERO, sure))
                });
                let caption = match r {
                    Ok((Some(t), _, _)) => t,
                    Ok((None, _, _)) => "-".to_string(),
                    Err(e) if e == "not recorded" => "!".to_string(),
                    Err(_) => "-".to_string(),
                };
                println!("{path}\t{name}\t{lang}\t{caption}\t{first_in}");
            }
        }
    }

    /// The engine's word on a muted microphone cuts the recording as a pause does: since the last mute ended, until the one it
    /// is in (the media time with it); after the stop too; an engine that does not say cuts nothing.
    #[test]
    fn a_mute_cuts_the_recording_as_a_pause_does() {
        let status = |more: Value| {
            let mut v = json!({"recording": true, "paused": false, "path": "/v/a.mp4", "origin_ns": 10 * S, "running_since_ns": 10 * S, "stretch_since_ns": 10 * S, "duration_s": 20.0});
            v.as_object_mut().unwrap().extend(more.as_object().unwrap().clone());
            recording_of(&v, 30 * S).unwrap()
        };
        let on = |more: Value| {
            let l = status(more);
            (l.since_ns / S, l.until_ns.map(|u| u / S), l.media_s)
        };
        assert_eq!(on(json!({})), (10, None, 20.0));
        assert_eq!(on(json!({"mic_muted_since_ns": 26 * S})), (10, Some(26), 16.0), "muted now");
        assert_eq!(on(json!({"mic_back_ns": 28 * S, "mic_muted_since_ns": 0})), (28, None, 20.0), "back");
        assert_eq!(on(json!({"mic_back_ns": 15 * S, "mic_muted_since_ns": 26 * S})), (15, Some(26), 16.0), "back, then muted again");
        assert_eq!(on(json!({"paused": true, "paused_since_ns": 25 * S, "mic_muted_since_ns": 27 * S})), (10, Some(25), 20.0), "muted in a pause");
        assert!(place(&status(json!({"mic_muted_since_ns": 9 * S})), Some(20 * S), 4 * S).is_none(), "muted before it started: none of it");
        let last = json!({"recording": false, "last": {"path": "/v/a.mp4", "origin_ns": 10 * S, "since_ns": 10 * S, "until_ns": 30 * S, "media_s": 20.0, "mic_muted_since_ns": 26 * S}});
        let l = recording_of(&last, 40 * S).unwrap();
        assert_eq!((l.until_ns, l.media_s, l.running), (Some(26 * S), 16.0, false), "muted until the stop");
    }

    /// The page's "on the video" controls on the real widgets: a style card with no captions layer turns burning in on
    /// with that style in every scene; the other cards, the edge and the sliders change every captions layer; "Burn into
    /// the video" off takes them all away; while recording nothing changes and the page says why.
    #[test]
    #[ignore = "needs a display: DISPLAY (the page is built)"]
    fn the_page_burns_the_captions_into_every_scene() {
        use crate::scenes::{full, CaptionStyle, Collection, SceneDef, SceneSource};
        use gtk::prelude::*;
        use std::cell::{Cell, RefCell};
        use std::rc::Rc;
        crate::gtk_thread::on_gtk(|| {
            let screen = || full(SceneSource::Monitor { connector: "DP-1".into() });
            let col = Rc::new(RefCell::new(Collection::starting_with(Some(SceneSource::Monitor { connector: "DP-1".into() }))));
            col.borrow_mut().scenes.push(SceneDef::new("Outra", vec![screen()]));
            let (recording, edits) = (Rc::new(Cell::new(false)), Rc::new(Cell::new(0)));
            {
                let (c1, c2, r1, r2, e) = (col.clone(), col.clone(), recording.clone(), recording.clone(), edits.clone());
                let why = || "gravando agora".to_string();
                set_scene_edit(SceneEdit {
                    read: Box::new(move || Some((c1.borrow().clone(), r1.get().then(why)))),
                    edit: Box::new(move |f: &mut dyn FnMut(&mut Collection) -> bool| {
                        if r2.get() {
                            return Err(why());
                        }
                        e.set(e.get() + 1);
                        Ok(f(&mut c2.borrow_mut()))
                    }),
                });
            }
            let page = page(&gtk::Switch::builder().active(true).build());
            fn find<T: IsA<gtk::Widget>>(w: &gtk::Widget, name: &str) -> Option<T> {
                if w.widget_name() == name {
                    if let Some(t) = w.downcast_ref::<T>() {
                        return Some(t.clone());
                    }
                }
                let mut c = w.first_child();
                while let Some(x) = c {
                    if let Some(t) = find(&x, name) {
                        return Some(t);
                    }
                    c = x.next_sibling();
                }
                None
            }
            let get = |name: &str| find::<gtk::Widget>(page.upcast_ref(), name).unwrap_or_else(|| panic!("{name}"));
            let button = |name: &str| get(name).downcast::<gtk::Button>().unwrap();
            let burn = get("cap-burn").downcast::<gtk::CheckButton>().unwrap();
            let (size, margin) = (get("cap-size").downcast::<gtk::Scale>().unwrap(), get("cap-margin").downcast::<gtk::Scale>().unwrap());
            let ctx = gtk::glib::MainContext::default();
            let spin = |ms: u64| {
                let t0 = Instant::now();
                while t0.elapsed() < Duration::from_millis(ms) {
                    ctx.iteration(false);
                    std::thread::sleep(Duration::from_millis(5));
                }
            };
            let layers = || {
                col.borrow()
                    .scenes
                    .iter()
                    .flat_map(|s| s.layers.iter())
                    .filter_map(|l| match l.source {
                        SceneSource::Captions { style, size } => Some((style, size, l.place)),
                        _ => None,
                    })
                    .collect::<Vec<_>>()
            };
            let on_card = |name: &str| button(name).child().is_some_and(|c| c.has_css_class("on"));
            // shown in a window: the page follows the scenes every second while it shows
            let win = gtk::Window::builder().default_width(1792).default_height(962).child(&page).build();
            win.present();
            spin(300);
            assert!(!burn.is_active() && layers().is_empty());
            assert!(!size.is_sensitive(), "no captions layer: nothing to size");
            // the outline card, with none: every scene gets it, outlined
            button("cap-style-outline").emit_clicked();
            let l = layers();
            assert_eq!(l.len(), 2, "{l:?}");
            assert!(l.iter().all(|(s, _, _)| *s == CaptionStyle::Outline));
            assert!(burn.is_active() && !burn.is_inconsistent() && size.is_sensitive());
            assert!(on_card("cap-style-outline") && !on_card("cap-style-band") && !on_card("cap-style-top"));
            // the band, then the top
            button("cap-style-band").emit_clicked();
            assert!(layers().iter().all(|(s, _, _)| *s == CaptionStyle::Band) && on_card("cap-style-band"));
            button("cap-style-top").emit_clicked();
            assert!(layers().iter().all(|(_, _, p)| p.y == crate::caption_layer::DEFAULT_MARGIN as i32), "{:?}", layers());
            assert!(on_card("cap-style-top") && !on_card("cap-style-band"), "one style at a time");
            // the sliders: once they rest
            size.set_value(60.0);
            margin.set_value(20.0);
            spin(400);
            assert!(layers().iter().all(|(_, s, p)| *s == 60 && p.y == 20), "{:?}", layers());
            // one scene without: shown as part of the scenes, and on again fills it
            col.borrow_mut().scenes.push(SceneDef::new("Nova", vec![screen()]));
            spin(1300);
            assert!(!burn.is_active() && burn.is_inconsistent());
            burn.set_active(true);
            let l = layers();
            assert_eq!(l.len(), 3);
            assert_eq!((l[2].0, l[2].1, l[2].2.y), (CaptionStyle::Top, 60, 20), "the new one with the page's look");
            // while recording: nothing changes, and the page says why
            recording.set(true);
            spin(1300);
            let before = edits.get();
            assert!(!burn.is_sensitive() && !size.is_sensitive() && !button("cap-style-outline").is_sensitive());
            let mut all = Vec::new();
            fn texts(w: &gtk::Widget, out: &mut Vec<String>) {
                if let Some(l) = w.downcast_ref::<gtk::Label>().filter(|l| l.is_visible()) {
                    out.push(l.text().to_string());
                }
                let mut c = w.first_child();
                while let Some(x) = c {
                    texts(&x, out);
                    c = x.next_sibling();
                }
            }
            texts(page.upcast_ref(), &mut all);
            assert!(all.iter().any(|t| t == "gravando agora"), "the reason is on the page");
            assert_eq!(edits.get(), before);
            // over: off takes every captions layer away, the other layers stay
            recording.set(false);
            spin(1300);
            burn.set_active(false);
            assert!(layers().is_empty());
            assert!(col.borrow().scenes.iter().all(|s| s.layers == vec![screen()]));
            assert!(!on_card("cap-style-band") && !on_card("cap-style-top"));
            win.destroy();
        });
    }
}
