//! The live captions burned into the video: a scene's captions layer is, for the engine, a picture per format (its
//! place there: the text wrapped to that width) that the app draws ([`crate::layer_images::write_captions`]) and keeps
//! up to date. When the Captions page hears a line, the pictures are drawn again into the same files and the engine is
//! told (`scene.picture`), which shows them from its next frame; the line goes away when its piece of speech is over
//! (a caption lasts as long as its piece, [`crate::captions::PIECE_S`]). Nothing is drawn or sent while nothing changes
//! (one update for each line heard, at most one every [`MIN_GAP`]).
//!
//! What a picture shows: nothing while the captions are off; the line heard while it lasts (in a recording's, only one
//! that may go out: said in the stretch on the air, see `cast_engine::speech`); else nothing in a
//! recording and a sample line in a preview (so the person sees where the captions go). A recording's pictures and a
//! preview's are different files: the sample is never in a recording.
//!
//! Word by word ([`CaptionStyle::WordByWord`]): the voice model writes a piece's text without word times, so each word
//! appears at its share of the speech the detector heard in the piece, by syllables, from the moment the line is heard
//! (an estimate, not the words' real times); a line that goes on from the one shown (an early look, then its piece)
//! goes on from the words already shown. A line lasts as long as its piece, or until a moment after its last word.
//!
//! The files are in the person's runtime folder (memory, owner-only), named after what they are for and this app's
//! process; files of an app that is gone are removed the first time.

use std::cell::RefCell;
use std::path::PathBuf;
use std::rc::Rc;
use std::time::{Duration, Instant};

use cast_core::clock::Spoken;
use cast_core::{tr, Format};
use gtk::glib;

use crate::scenes::{CaptionStyle, Purpose};

/// The fewest milliseconds between two updates of the pictures.
pub const MIN_GAP: Duration = Duration::from_millis(150);
/// Pictures kept (one per format, place, size and style, for a recording and a preview): the oldest go.
const MAX_PICTURES: usize = 12;

/// What one picture is drawn for: a recording or a preview, the format, the picture's size (the layer's place there),
/// the text's size and style.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct Spec {
    pub purpose: Purpose,
    pub format: Format,
    pub width: u32,
    pub height: u32,
    pub size: u32,
    pub style: CaptionStyle,
}

impl Spec {
    /// The picture's size and the text's: the layer's place, at most the format's canvas (a bigger place is drawn
    /// smaller and stretched there, the text with it).
    fn drawn(&self) -> (u32, u32, f64) {
        let (cw, ch) = crate::scenes::canvas_of(self.format);
        let k = (f64::from(cw) / f64::from(self.width.max(1))).min(f64::from(ch) / f64::from(self.height.max(1))).min(1.0);
        let w = ((f64::from(self.width) * k).round() as u32).max(1);
        let h = ((f64::from(self.height) * k).round() as u32).max(1);
        (w, h, f64::from(self.size) * k)
    }
}

/// After the last word of a line shown word by word, the line stays this long at least.
const LAST_WORD_STAYS: Duration = Duration::from_millis(1500);
/// The shortest a word is shown alone before the next one (fast speech: a few words come out together).
const MIN_WORD: Duration = Duration::from_millis(120);

/// What a picture shows.
#[derive(Clone, Debug, PartialEq, Eq)]
enum Shown {
    Nothing,
    Sample,
    /// A line, and when it was said: the picture's file says it too, and what may go out is told by it.
    Line(String, Spoken),
}

/// When what a preview shows was "said": never, for a recording (a preview's picture shows nothing in one).
const PREVIEWED: Spoken = Spoken { from_ns: 0, to_ns: 1 };

struct Picture {
    spec: Spec,
    path: PathBuf,
    /// What its file shows (None: not written yet).
    shown: Option<Shown>,
    used: u64,
}

/// Who tells the engine that pictures changed (the app: `scene.picture` with its secret).
type Notify = Rc<dyn Fn(Vec<PathBuf>)>;
/// Who puts a style on every captions layer of the scenes (or says why not now).
type Styler = Rc<dyn Fn(CaptionStyle) -> Result<(), String>>;

#[derive(Default)]
struct Burner {
    /// The captions are on (the Captions page listens).
    on: bool,
    /// The line heard, while it lasts.
    line: Option<String>,
    /// When it was said, if it may go out to others (on a recording's picture); None: only the page shows it.
    air: Option<Spoken>,
    clear: Option<glib::SourceId>,
    /// Word by word: how many of the line's words show, when the line was heard and when each word after them comes
    /// (from then), and the timer of the next one.
    words: usize,
    since: Option<Instant>,
    word_times: Vec<Duration>,
    reveal: Option<glib::SourceId>,
    /// The style the Captions page shows as picked (its preview, the live's captions track at the top or not), what puts
    /// it on the scenes' captions layers (the app: the scene editor), and who wants to know it changed.
    style: CaptionStyle,
    styler: Option<Styler>,
    style_watchers: Vec<Rc<dyn Fn()>>,
    /// Who wants to know that what the captions show changed (the Captions page's picture).
    shown_watchers: Vec<Rc<dyn Fn()>>,
    /// A recording is starting or running (its pictures are the ones kept up to date).
    recording: bool,
    pictures: Vec<Picture>,
    tick: u64,
    notify: Option<Notify>,
    /// Who wants to know that the captions were turned on or off (the editor says why a captions layer is empty).
    watchers: Vec<Rc<dyn Fn()>>,
    flush: Option<glib::SourceId>,
    last_flush: Option<Instant>,
    swept: bool,
}

thread_local! {
    static BURNER: RefCell<Burner> = RefCell::new(Burner::default());
}

/// What a picture for `purpose` in `style` shows now (word by word: the words shown so far).
fn shown_for(b: &Burner, purpose: Purpose, style: CaptionStyle) -> Shown {
    match (&b.line, purpose) {
        _ if !b.on => Shown::Nothing,
        (Some(t), _) => {
            let said = match (purpose, b.air) {
                (Purpose::Preview, _) => PREVIEWED,
                (Purpose::Record, Some(air)) => air,
                // what may not go out is never in a recording
                (Purpose::Record, None) => return Shown::Nothing,
            };
            match (style, b.words) {
                (CaptionStyle::WordByWord, 0) => Shown::Nothing,
                (CaptionStyle::WordByWord, n) => Shown::Line(t.split_whitespace().take(n).collect::<Vec<_>>().join(" "), said),
                _ => Shown::Line(t.clone(), said),
            }
        }
        (None, Purpose::Preview) => Shown::Sample,
        (None, Purpose::Record) => Shown::Nothing,
    }
}

/// The words of `t` as compared (lower case, letters and digits).
fn plain_words(t: &str) -> Vec<String> {
    t.split_whitespace().map(|w| w.chars().filter(|c| c.is_alphanumeric()).flat_map(char::to_lowercase).collect()).collect()
}

/// How many of `new`'s first words were shown already: the longest end of the words `shown` that `new` starts with (an
/// early look, then its piece, or the next look a second later, say what was said again and go on).
fn shown_already(shown: &[String], new: &[String]) -> usize {
    (1..=shown.len().min(new.len())).rev().find(|m| shown[shown.len() - m..] == new[..*m]).unwrap_or(0)
}

/// When each word of `words` after the first `from` comes, from the moment the line is heard: its share of `speech`
/// by syllables (a word of digits counts as one), each at least [`MIN_WORD`] after the one before.
fn word_times(words: &[&str], from: usize, speech: Duration) -> Vec<Duration> {
    let weight = |w: &str| crate::captions::syllables(w).max(1);
    let total: u32 = words[from.min(words.len())..].iter().map(|w| weight(w)).sum();
    let mut out = Vec::with_capacity(words.len().saturating_sub(from));
    let mut done = 0u32;
    let mut last = Duration::ZERO;
    for (k, w) in words.iter().enumerate().skip(from) {
        // the first word comes at once; each next one when the ones before it have been said
        let at = if k == from { Duration::ZERO } else { (speech * done / total.max(1)).max(last + MIN_WORD) };
        out.push(at);
        last = at;
        done += weight(w);
    }
    out
}

/// Where the pictures are kept: the runtime folder (memory), else the app's data folder; tests keep theirs apart.
fn dir() -> PathBuf {
    if cfg!(test) {
        // (each test thread its own: the pictures are a thread's, and a test that cleans up must not take another's)
        let thread = format!("{:?}", std::thread::current().id()).replace(|c: char| !c.is_ascii_alphanumeric(), "");
        return std::env::temp_dir().join(format!("kalango-cast-legendas-{}-{thread}", std::process::id()));
    }
    match std::env::var_os("XDG_RUNTIME_DIR").filter(|d| !d.is_empty()) {
        Some(d) => PathBuf::from(d).join("kalango-cast").join("legendas"),
        None => gtk::glib::user_data_dir().join("kalango").join("cast").join("legendas"),
    }
}

fn path_for(spec: &Spec) -> PathBuf {
    use std::hash::{Hash, Hasher};
    let mut h = std::collections::hash_map::DefaultHasher::new();
    spec.hash(&mut h);
    dir().join(format!("legenda-{}-{:016x}.kci", std::process::id(), h.finish()))
}

/// Removes the pictures of apps that are gone (their process no longer runs).
fn sweep() {
    let Ok(entries) = std::fs::read_dir(dir()) else { return };
    for e in entries.flatten() {
        let name = e.file_name().to_string_lossy().into_owned();
        let pid = name.strip_prefix("legenda-").and_then(|r| r.split('-').next()).and_then(|p| p.parse::<u32>().ok());
        if pid.is_some_and(|p| p != std::process::id() && !std::path::Path::new(&format!("/proc/{p}")).exists()) {
            let _ = std::fs::remove_file(e.path());
        }
    }
}

fn draw(spec: &Spec, path: &std::path::Path, shown: &Shown) -> Result<(), String> {
    let (w, h, size) = spec.drawn();
    let words = match shown {
        Shown::Nothing => None,
        Shown::Sample => Some((tr("…the captions appear here, over the picture."), PREVIEWED)),
        Shown::Line(t, said) => Some((t.as_str(), *said)),
    };
    crate::layer_images::write_captions(path, words, w, h, size, spec.style)
}

/// The engine's picture for `spec`, showing what it shows now (drawn when that changed): what a scene's captions
/// layer is sent as. Kept up to date from now on.
pub fn picture(spec: Spec) -> Result<PathBuf, String> {
    BURNER.with(|b| {
        let mut b = b.borrow_mut();
        if !b.swept {
            b.swept = true;
            sweep();
        }
        b.tick += 1;
        let tick = b.tick;
        let want = shown_for(&b, spec.purpose, spec.style);
        let k = match b.pictures.iter().position(|p| p.spec == spec) {
            Some(k) => k,
            None => {
                if b.pictures.len() >= MAX_PICTURES {
                    if let Some(old) = b.pictures.iter().enumerate().min_by_key(|(_, p)| p.used).map(|(i, _)| i) {
                        let p = b.pictures.remove(old);
                        let _ = std::fs::remove_file(p.path);
                    }
                }
                b.pictures.push(Picture { spec, path: path_for(&spec), shown: None, used: 0 });
                b.pictures.len() - 1
            }
        };
        let p = &mut b.pictures[k];
        p.used = tick;
        if p.shown.as_ref() != Some(&want) {
            draw(&p.spec, &p.path, &want)?;
            p.shown = Some(want);
        }
        Ok(p.path.clone())
    })
}

/// The app's way to tell the engine (see [`Notify`]).
pub fn set_notify(f: impl Fn(Vec<PathBuf>) + 'static) {
    BURNER.with(|b| b.borrow_mut().notify = Some(Rc::new(f)));
}

/// `f` runs when the captions are turned on or off.
pub fn on_state(f: impl Fn() + 'static) {
    BURNER.with(|b| b.borrow_mut().watchers.push(Rc::new(f)));
}

/// Whether the captions are on.
pub fn is_on() -> bool {
    BURNER.with(|b| b.borrow().on)
}

/// The captions were turned on or off (the Captions page).
pub fn set_on(on: bool) {
    let watchers = BURNER.with(|b| {
        let mut b = b.borrow_mut();
        if b.on == on {
            return Vec::new();
        }
        b.on = on;
        if !on {
            b.line = None;
            if let Some(t) = b.clear.take() {
                t.remove();
            }
        }
        b.watchers.clone()
    });
    for w in watchers {
        w();
    }
    changed();
}

/// A recording is starting or running (true), or none is (false): its pictures are the ones kept up to date.
pub fn set_recording(recording: bool) {
    let changed_now = BURNER.with(|b| std::mem::replace(&mut b.borrow_mut().recording, recording) != recording);
    if changed_now {
        changed();
    }
}

/// A line was heard, in a piece in which the detector heard `speech` of a voice: shown now, for as long as its piece
/// of speech lasted (word by word: each word at its share of `speech`, the line until a moment after its last word). On a
/// recording's picture only with `air`: when it was said, because it may go out.
pub fn heard(text: &str, speech: Duration, air: Option<Spoken>) {
    let text = text.trim();
    if text.is_empty() {
        return;
    }
    BURNER.with(|b| {
        let mut b = b.borrow_mut();
        if !b.on {
            return;
        }
        let shown: Vec<String> = b.line.as_deref().map(|l| plain_words(l).into_iter().take(b.words).collect()).unwrap_or_default();
        let words: Vec<&str> = text.split_whitespace().collect();
        let already = shown_already(&shown, &plain_words(text));
        b.word_times = word_times(&words, already, speech);
        b.words = already;
        b.since = Some(Instant::now());
        b.line = Some(text.to_string());
        b.air = air;
        if let Some(t) = b.reveal.take() {
            t.remove();
        }
        if let Some(t) = b.clear.take() {
            t.remove();
        }
        let last = b.word_times.last().copied().unwrap_or_default();
        let lasts = Duration::from_secs(crate::captions::PIECE_S as u64).max(last + LAST_WORD_STAYS);
        b.clear = Some(glib::timeout_add_local_once(lasts, || {
            BURNER.with(|b| {
                let mut b = b.borrow_mut();
                // (this timer is done: forgotten, not removed)
                b.clear.take();
                if let Some(t) = b.reveal.take() {
                    t.remove();
                }
                b.line = None;
                b.air = None;
                b.words = 0;
            });
            changed();
        }));
    });
    reveal();
    changed();
}

/// Word by word: shows the words whose time has come, and waits for the next one.
fn reveal() {
    let next = BURNER.with(|b| {
        let mut b = b.borrow_mut();
        let since = b.since?;
        let elapsed = since.elapsed();
        let (from, total) = (b.line.as_deref().map_or(0, |l| l.split_whitespace().count()).saturating_sub(b.word_times.len()), b.word_times.len());
        let due = b.word_times.iter().filter(|t| **t <= elapsed).count();
        b.words = from + due;
        (due < total).then(|| b.word_times[due] - elapsed)
    });
    if let Some(wait) = next {
        let id = glib::timeout_add_local_once(wait, || {
            BURNER.with(|b| b.borrow_mut().reveal.take());
            reveal();
            changed();
        });
        BURNER.with(|b| b.borrow_mut().reveal = Some(id));
    }
}

/// The line heard as captions in `style` show it now (word by word: the words said so far), None when nothing: the
/// page's, whether or not it may go out.
pub fn line_for(style: CaptionStyle) -> Option<String> {
    BURNER.with(|b| match shown_for(&b.borrow(), Purpose::Preview, style) {
        Shown::Line(t, _) => Some(t),
        _ => None,
    })
}

/// `f` runs when what the captions show changed (a line, a word, the line gone, the captions on or off).
pub fn on_shown(f: impl Fn() + 'static) {
    BURNER.with(|b| b.borrow_mut().shown_watchers.push(Rc::new(f)));
}

/// The style the Captions page shows as picked.
pub fn style() -> CaptionStyle {
    BURNER.with(|b| b.borrow().style)
}

/// What puts a style on every captions layer of the scenes (the app: the scene editor), or says why it cannot now.
pub fn set_styler(f: impl Fn(CaptionStyle) -> Result<(), String> + 'static) {
    BURNER.with(|b| b.borrow_mut().styler = Some(Rc::new(f)));
}

/// `f` runs when the style shown as picked changes.
pub fn on_style(f: impl Fn() + 'static) {
    BURNER.with(|b| b.borrow_mut().style_watchers.push(Rc::new(f)));
}

/// The style the scenes' captions layers have (the app says it when it starts and when the editor changes one): the one
/// the Captions page shows as picked.
pub fn show_style(style: CaptionStyle) {
    let watchers = BURNER.with(|b| {
        let mut b = b.borrow_mut();
        if b.style == style {
            return Vec::new();
        }
        b.style = style;
        b.style_watchers.clone()
    });
    for w in watchers {
        w();
    }
}

/// The Captions page picked `style`: put on every captions layer of the scenes (when they may change now), and shown
/// as picked. Why it could not be, when it could not.
pub fn pick_style(style: CaptionStyle) -> Result<(), String> {
    let styler = BURNER.with(|b| b.borrow().styler.clone());
    if let Some(f) = styler {
        f(style)?;
    }
    show_style(style);
    Ok(())
}

/// What the pictures show changed: they are drawn again soon (at once, unless the last update was less than
/// [`MIN_GAP`] ago).
fn changed() {
    BURNER.with(|b| {
        let mut b = b.borrow_mut();
        if b.flush.is_some() {
            return;
        }
        let wait = b.last_flush.map_or(Duration::ZERO, |t| MIN_GAP.saturating_sub(t.elapsed()));
        b.flush = Some(glib::timeout_add_local_once(wait, || {
            BURNER.with(|b| b.borrow_mut().flush.take());
            flush();
        }));
    });
}

/// Draws again the pictures of what runs (a recording's, or a preview's) whose text changed, and tells the engine (and
/// who watches what the captions show).
fn flush() {
    let watchers = BURNER.with(|b| b.borrow().shown_watchers.clone());
    for w in watchers {
        w();
    }
    let (paths, notify) = BURNER.with(|b| {
        let mut b = b.borrow_mut();
        b.last_flush = Some(Instant::now());
        let purpose = if b.recording { Purpose::Record } else { Purpose::Preview };
        let wants: Vec<Shown> = b.pictures.iter().map(|p| shown_for(&b, purpose, p.spec.style)).collect();
        let mut paths = Vec::new();
        for (p, want) in b.pictures.iter_mut().zip(wants).filter(|(p, _)| p.spec.purpose == purpose && p.shown.is_some()) {
            if p.shown.as_ref() == Some(&want) {
                continue;
            }
            match draw(&p.spec, &p.path, &want) {
                Ok(()) => {
                    p.shown = Some(want);
                    paths.push(p.path.clone());
                }
                Err(e) => eprintln!("{}: {e}", tr("Live captions")),
            }
        }
        (paths, b.notify.clone())
    });
    if let (false, Some(n)) = (paths.is_empty(), notify) {
        n(paths);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn spec(purpose: Purpose) -> Spec {
        Spec { purpose, format: Format::Landscape, width: 800, height: 120, size: 36, style: CaptionStyle::Band }
    }

    /// The band's alpha at the middle of the picture's bottom.
    fn band(path: &std::path::Path) -> u8 {
        let b = std::fs::read(path).unwrap();
        let (w, h) = (u32::from_le_bytes(b[4..8].try_into().unwrap()), u32::from_le_bytes(b[8..12].try_into().unwrap()));
        b[cast_core::picture::CAPTIONS_HEADER_LEN + (((h - 4) * w + w / 2) * 4 + 3) as usize]
    }

    #[test]
    fn a_picture_shows_the_line_heard_a_sample_in_a_preview_and_nothing_when_off() {
        let rec = picture(spec(Purpose::Record)).unwrap();
        let prev = picture(spec(Purpose::Preview)).unwrap();
        assert_ne!(rec, prev, "a recording's pictures are not a preview's");
        assert_eq!((band(&rec), band(&prev)), (0, 0), "off: nothing");
        BURNER.with(|b| b.borrow_mut().on = true);
        // asked again (the scene resolved again): drawn anew only because what it shows changed
        let prev = picture(spec(Purpose::Preview)).unwrap();
        assert_eq!(band(&prev), 255, "on, nobody speaks: the sample, in the preview");
        assert_eq!(band(&picture(spec(Purpose::Record)).unwrap()), 0, "never in a recording");
        BURNER.with(|b| b.borrow_mut().line = Some("e o borrow checker garante isso".into()));
        assert_eq!(band(&picture(spec(Purpose::Record)).unwrap()), 0, "a line that may not go out (said in a pause): never in a recording");
        BURNER.with(|b| b.borrow_mut().air = Some(Spoken { from_ns: 1, to_ns: 2 }));
        assert_eq!(band(&picture(spec(Purpose::Record)).unwrap()), 255, "the line heard, in the recording");
        // nothing is drawn while nothing changes
        let t = std::fs::metadata(&rec).unwrap().modified().unwrap();
        std::thread::sleep(Duration::from_millis(20));
        picture(spec(Purpose::Record)).unwrap();
        assert_eq!(std::fs::metadata(&rec).unwrap().modified().unwrap(), t);
        // a bigger place than the canvas: drawn at most the canvas, the text with it
        let big = Spec { width: 3840, height: 400, ..spec(Purpose::Record) };
        assert_eq!(big.drawn(), (1920, 200, 18.0));
        let _ = std::fs::remove_dir_all(dir());
    }

    /// Word by word: each word at its share of the speech by syllables (never two closer than [`MIN_WORD`]), and a line
    /// that says again what was shown goes on from there (an early look then its piece, or the next look).
    #[test]
    fn words_come_at_their_share_of_the_speech_and_go_on_from_what_was_shown() {
        let words = ["e", "o", "borrow", "checker", "garante"];
        let speech = Duration::from_millis(2000);
        let t = word_times(&words, 0, speech);
        let s = |w: &str| crate::captions::syllables(w).max(1);
        let total: u32 = words.iter().map(|w| s(w)).sum();
        assert_eq!(t[0], Duration::ZERO, "the first word at once");
        assert_eq!(t[3], speech * (s("e") + s("o") + s("borrow")) / total, "\"checker\" when the words before it were said");
        assert!(t.windows(2).all(|w| w[1] >= w[0] + MIN_WORD) && t[4] < speech, "{t:?}");
        // no speech known: one after the other, quickly
        assert_eq!(word_times(&words, 0, Duration::ZERO)[4], MIN_WORD * 4);
        // from the third word on: the rest of the speech for the rest of the words
        assert_eq!(word_times(&words, 2, speech).len(), 3);
        let p = |t: &str| plain_words(t);
        assert_eq!(shown_already(&p("e o borrow"), &p("E o borrow checker garante isso.")), 3, "the piece after its early look");
        assert_eq!(shown_already(&p("e o borrow checker garante isso"), &p("checker garante isso em tempo")), 3, "the next look");
        assert_eq!(shown_already(&p("bom dia"), &p("outra coisa")), 0);
    }

    /// Heard, a line's words come out one after the other as time goes by, all of them by the end of the speech; a line that
    /// goes on from it keeps the ones shown.
    #[test]
    #[ignore = "needs a display (the app's main loop)"]
    fn the_words_of_a_line_come_out_as_time_goes_by() {
        crate::gtk_thread::on_gtk(|| {
            let ctx = glib::MainContext::default();
            BURNER.with(|b| b.borrow_mut().on = true);
            let shown = || line_for(CaptionStyle::WordByWord).map_or(0, |l| l.split(' ').count());
            let run = |ms: u64| {
                let end = Instant::now() + Duration::from_millis(ms);
                while Instant::now() < end {
                    while ctx.iteration(false) {}
                    std::thread::sleep(Duration::from_millis(5));
                }
            };
            heard("a casa da rua de cima", Duration::from_millis(1500), None);
            assert_eq!(shown(), 1, "the first at once");
            run(700);
            let half = shown();
            assert!((2..6).contains(&half), "some of them half way: {half}");
            heard("a casa da rua de cima caiu ontem", Duration::from_millis(1500), None);
            assert!(shown() > half, "it goes on from the words shown");
            run(2000);
            assert_eq!(line_for(CaptionStyle::WordByWord).as_deref(), Some("a casa da rua de cima caiu ontem"));
            set_on(false);
        });
    }

    #[test]
    fn a_word_by_word_picture_shows_the_words_said_so_far() {
        let said = Spoken { from_ns: 1, to_ns: 2 };
        let air = Some(said);
        let mut b = Burner { on: true, line: Some("e o borrow checker".into()), air, words: 2, ..Burner::default() };
        assert_eq!(shown_for(&b, Purpose::Record, CaptionStyle::WordByWord), Shown::Line("e o".into(), said));
        assert_eq!(shown_for(&b, Purpose::Record, CaptionStyle::Band), Shown::Line("e o borrow checker".into(), said), "the other styles: all of it");
        b.words = 0;
        assert_eq!(shown_for(&b, Purpose::Record, CaptionStyle::WordByWord), Shown::Nothing);
        b.on = false;
        assert_eq!(shown_for(&b, Purpose::Preview, CaptionStyle::Top), Shown::Nothing);
    }

    /// A recording's picture says in its file when its words were said; with words that may not go out it shows none, while
    /// the page still shows the line; the same words said again, later, say so. A preview's never pass for a recording's.
    #[test]
    fn a_recordings_picture_says_when_its_words_were_said() {
        use cast_core::picture::Words;
        let path = picture(spec(Purpose::Record)).unwrap();
        let words = |p: &std::path::Path| cast_core::picture::load(p).unwrap().words;
        assert_eq!(words(&path), Words::Captions(None));
        let at = |from_ns| Some(Spoken { from_ns, to_ns: from_ns + 1 });
        let say = |line: &str, air| {
            BURNER.with(|b| {
                let mut b = b.borrow_mut();
                (b.on, b.recording, b.line, b.air) = (true, true, Some(line.into()), air);
            });
            flush();
            words(&path)
        };
        assert_eq!(say("sim", at(7)), Words::Captions(at(7)));
        assert_eq!(say("sim", at(20)), Words::Captions(at(20)), "said again");
        assert_eq!(say("dito na pausa", None), Words::Captions(None));
        assert_eq!(line_for(CaptionStyle::Band).as_deref(), Some("dito na pausa"), "the page's own");
        assert_eq!(words(&picture(spec(Purpose::Preview)).unwrap()), Words::Captions(Some(PREVIEWED)));
        let _ = std::fs::remove_dir_all(dir());
    }

    /// The page's pick goes to every captions layer through the app's styler, or says why not (scenes on the air).
    #[test]
    fn a_style_picked_goes_to_the_layers_or_says_why_not() {
        let got = Rc::new(RefCell::new(Vec::new()));
        let seen = Rc::new(std::cell::Cell::new(0));
        {
            let got = got.clone();
            set_styler(move |s| {
                if s == CaptionStyle::Top {
                    return Err("recording".into());
                }
                got.borrow_mut().push(s);
                Ok(())
            });
            let seen = seen.clone();
            on_style(move || seen.set(seen.get() + 1));
        }
        assert_eq!(pick_style(CaptionStyle::WordByWord), Ok(()));
        assert_eq!(style(), CaptionStyle::WordByWord);
        assert_eq!(pick_style(CaptionStyle::Top), Err("recording".into()));
        assert_eq!(style(), CaptionStyle::WordByWord, "not picked when it could not be put on the layers");
        assert_eq!((got.borrow().clone(), seen.get()), (vec![CaptionStyle::WordByWord], 1));
    }

    /// What one line heard costs the app: the three formats' pictures (the default places) drawn and written.
    /// `cargo test --release -p kalango-cast-app -- --ignored --nocapture caption_cost`
    #[test]
    #[ignore = "a measure, not a check"]
    fn caption_cost() {
        let (place, places) = crate::scenes::caption_places();
        let sizes = [place, places.vertical.unwrap(), places.square.unwrap()];
        let specs: Vec<Spec> = Format::ALL
            .into_iter()
            .zip(sizes)
            .map(|(format, r)| Spec { format, width: r.width, height: r.height, ..spec(Purpose::Record) })
            .collect();
        let line = |k: usize| Shown::Line(format!("e o borrow checker garante isso em tempo de compilação, frase {k}"), PREVIEWED);
        let mut times = Vec::new();
        for k in 0..30 {
            let t = Instant::now();
            for s in &specs {
                draw(s, &path_for(s), &line(k)).unwrap();
            }
            times.push(t.elapsed().as_secs_f64() * 1000.0);
        }
        times.sort_by(f64::total_cmp);
        let bytes: u64 = specs.iter().map(|s| std::fs::metadata(path_for(s)).unwrap().len()).sum();
        eprintln!("a line in 3 formats: median {:.2} ms, worst {:.2} ms, {} KiB written", times[15], times[29], bytes / 1024);
        let _ = std::fs::remove_dir_all(dir());
    }
}
