//! The live captions burned into the video: a scene's captions layer is, for the engine, a picture per format (its
//! place there: the text wrapped to that width) that the app draws ([`crate::layer_images::write_captions`]) and keeps
//! up to date. When the Captions page hears a line, the pictures are drawn again into the same files and the engine is
//! told (`scene.picture`), which shows them from its next frame; the line goes away when its piece of speech is over
//! (a caption lasts as long as its piece, [`crate::captions::PIECE_S`]). Nothing is drawn or sent while nothing changes
//! (one update for each line heard, at most one every [`MIN_GAP`]).
//!
//! What a picture shows: nothing while the captions are off; the line heard while it lasts; else nothing in a
//! recording and a sample line in a preview (so the person sees where the captions go). A recording's pictures and a
//! preview's are different files: the sample is never in a recording.
//!
//! The files are in the person's runtime folder (memory, owner-only), named after what they are for and this app's
//! process; files of an app that is gone are removed the first time.

use std::cell::RefCell;
use std::path::PathBuf;
use std::rc::Rc;
use std::time::{Duration, Instant};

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

/// What a picture shows.
#[derive(Clone, Debug, PartialEq, Eq)]
enum Shown {
    Nothing,
    Sample,
    Line(String),
}

struct Picture {
    spec: Spec,
    path: PathBuf,
    /// What its file shows (None: not written yet).
    shown: Option<Shown>,
    used: u64,
}

/// Who tells the engine that pictures changed (the app: `scene.picture` with its secret).
type Notify = Rc<dyn Fn(Vec<PathBuf>)>;

#[derive(Default)]
struct Burner {
    /// The captions are on (the Captions page listens).
    on: bool,
    /// The line heard, while it lasts.
    line: Option<String>,
    clear: Option<glib::SourceId>,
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

/// What a picture for `purpose` shows now.
fn shown_for(b: &Burner, purpose: Purpose) -> Shown {
    match (&b.line, purpose) {
        _ if !b.on => Shown::Nothing,
        (Some(t), _) => Shown::Line(t.clone()),
        (None, Purpose::Preview) => Shown::Sample,
        (None, Purpose::Record) => Shown::Nothing,
    }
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
    let text = match shown {
        Shown::Nothing => None,
        Shown::Sample => Some(tr("…the captions appear here, over the picture.")),
        Shown::Line(t) => Some(t.as_str()),
    };
    crate::layer_images::write_captions(path, text, w, h, size, spec.style)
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
        let want = shown_for(&b, spec.purpose);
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

/// A line was heard: shown now, for as long as its piece of speech lasted.
pub fn heard(text: &str) {
    let text = text.trim();
    if text.is_empty() {
        return;
    }
    BURNER.with(|b| {
        let mut b = b.borrow_mut();
        if !b.on {
            return;
        }
        b.line = Some(text.to_string());
        if let Some(t) = b.clear.take() {
            t.remove();
        }
        b.clear = Some(glib::timeout_add_local_once(Duration::from_secs(crate::captions::PIECE_S as u64), || {
            BURNER.with(|b| {
                let mut b = b.borrow_mut();
                // (this timer is done: forgotten, not removed)
                b.clear.take();
                b.line = None;
            });
            changed();
        }));
    });
    changed();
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

/// Draws again the pictures of what runs (a recording's, or a preview's) whose text changed, and tells the engine.
fn flush() {
    let (paths, notify) = BURNER.with(|b| {
        let mut b = b.borrow_mut();
        b.last_flush = Some(Instant::now());
        let purpose = if b.recording { Purpose::Record } else { Purpose::Preview };
        let want = shown_for(&b, purpose);
        let mut paths = Vec::new();
        for p in b.pictures.iter_mut().filter(|p| p.spec.purpose == purpose && p.shown.is_some()) {
            if p.shown.as_ref() == Some(&want) {
                continue;
            }
            match draw(&p.spec, &p.path, &want) {
                Ok(()) => {
                    p.shown = Some(want.clone());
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
        b[12 + (((h - 4) * w + w / 2) * 4 + 3) as usize]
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
        let line = |k: usize| Shown::Line(format!("e o borrow checker garante isso em tempo de compilação, frase {k}"));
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
