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

use cast_core::{tr, Format, Place};
use gtk::glib;

use crate::scenes::{canvas_of, CaptionStyle, Collection, Purpose, SceneLayer, SceneSource, CAPTION_SIZE, CAPTION_SIZES, MAX_LAYERS};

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

/// What is shown goes at once (the microphone was muted: the last words heard leave the video).
pub fn clear() {
    let shown = BURNER.with(|b| {
        let mut b = b.borrow_mut();
        if let Some(t) = b.clear.take() {
            t.remove();
        }
        b.line.take().is_some()
    });
    if shown {
        changed();
    }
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

// ---- the captions layers of a profile's scenes, as the Captions page shows and changes them ----------------------

/// The margins the captions may keep from the edge they sit on, px of each format's canvas.
pub const MARGINS: std::ops::RangeInclusive<u32> = 0..=320;
/// The margin of a captions layer as the scene editor adds it (64 px above the canvas's bottom in every format).
pub const DEFAULT_MARGIN: u32 = 64;

/// How a collection's scenes burn the captions into the video: what the Captions page shows.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Burn {
    /// The scenes, and those with a captions layer.
    pub scenes: usize,
    pub with: usize,
    /// The look of the first captions layer (the page changes them all alike); the defaults when there is none.
    pub style: CaptionStyle,
    pub size: u32,
    /// At the top of the picture (else at the bottom), `margin` px from that edge (16:9 canvas).
    pub top: bool,
    pub margin: u32,
}

impl Burn {
    /// Every scene has its captions layer.
    pub fn all(&self) -> bool {
        self.scenes > 0 && self.with == self.scenes
    }
}

fn is_captions(l: &SceneLayer) -> bool {
    matches!(l.source, SceneSource::Captions { .. })
}

/// Which edge `p` sits on (the nearer one: its middle above the canvas's middle is the top) and its distance from it.
fn edge_of(p: Place, canvas_h: u32) -> (bool, u32) {
    let (y, h, ch) = (i64::from(p.y), i64::from(p.height), i64::from(canvas_h));
    let top = 2 * y + h < ch;
    let margin = if top { y } else { ch - y - h };
    (top, margin.clamp(0, i64::from(u32::MAX)) as u32)
}

/// The captions as the collection burns them.
pub fn burn_of(c: &Collection) -> Burn {
    let with = c.scenes.iter().filter(|s| s.layers.iter().any(is_captions)).count();
    let first = c.scenes.iter().flat_map(|s| s.layers.iter()).find(|l| is_captions(l));
    let (style, size) = match first.map(|l| &l.source) {
        Some(SceneSource::Captions { style, size }) => (*style, *size),
        _ => (CaptionStyle::Band, CAPTION_SIZE),
    };
    let (top, margin) = first.map(|l| edge_of(l.place, crate::scenes::CANVAS.1)).unwrap_or((false, DEFAULT_MARGIN));
    Burn { scenes: c.scenes.len(), with, style, size, top, margin }
}

/// Puts `l` on the top or the bottom edge, `margin` px from it, in every format (keeping it on the canvas).
fn put_on_edge(l: &mut SceneLayer, top: bool, margin: u32) {
    for f in Format::ALL {
        let (_, ch) = canvas_of(f);
        let p = l.place_mut(f);
        p.height = p.height.clamp(1, ch);
        let room = ch - p.height;
        let m = margin.min(room);
        p.y = if top { m } else { room - m } as i32;
    }
}

/// Changes every captions layer of `c` with `f`; whether one changed.
fn each_layer(c: &mut Collection, mut f: impl FnMut(&mut SceneLayer)) -> bool {
    let mut changed = false;
    for l in c.scenes.iter_mut().flat_map(|s| s.layers.iter_mut()).filter(|l| is_captions(l)) {
        let before = l.clone();
        f(l);
        crate::scenes::sanitize(l);
        changed |= *l != before;
    }
    changed
}

/// Burns the captions into every scene (`on`: a captions layer on top of the scenes without one, with the look of
/// `look`) or into none (`!on`: every captions layer goes). Whether it changed, and the scenes left without one because
/// they are full ([`MAX_LAYERS`]).
pub fn set_burn(c: &mut Collection, on: bool, look: Burn) -> (bool, usize) {
    let (mut changed, mut full) = (false, 0);
    for s in &mut c.scenes {
        let has = s.layers.iter().any(is_captions);
        if on && !has {
            if s.layers.len() >= MAX_LAYERS {
                full += 1;
                continue;
            }
            // where the scene editor puts it, then the page's look
            let (place, places) = crate::scenes::caption_places();
            let size = look.size.clamp(*CAPTION_SIZES.start(), *CAPTION_SIZES.end());
            let mut l = SceneLayer { place, places, ..crate::scenes::full(SceneSource::Captions { style: look.style, size: CAPTION_SIZE }) };
            resize(&mut l, size);
            put_on_edge(&mut l, look.top, look.margin);
            crate::scenes::sanitize(&mut l);
            s.layers.push(l);
            crate::groups::normalize(s);
            changed = true;
        } else if !on && has {
            s.layers.retain(|l| !is_captions(l));
            crate::groups::normalize(s);
            changed = true;
        }
    }
    (changed, full)
}

/// Every captions layer drawn in `style`.
pub fn set_style(c: &mut Collection, style: CaptionStyle) -> bool {
    each_layer(c, |l| {
        if let SceneSource::Captions { style: s, .. } = &mut l.source {
            *s = style;
        }
    })
}

/// Every captions layer at the top (or the bottom), its margin kept.
pub fn set_top(c: &mut Collection, top: bool) -> bool {
    each_layer(c, |l| {
        let (_, margin) = edge_of(l.place, crate::scenes::CANVAS.1);
        put_on_edge(l, top, margin);
    })
}

/// Every captions layer `margin` px from its edge.
pub fn set_margin(c: &mut Collection, margin: u32) -> bool {
    let margin = margin.clamp(*MARGINS.start(), *MARGINS.end());
    each_layer(c, |l| {
        let (top, _) = edge_of(l.place, crate::scenes::CANVAS.1);
        put_on_edge(l, top, margin);
    })
}

/// `l`'s text `size` px; its place grows or shrinks with it in every format (as many lines fit as before), the edge it
/// sits on and its margin kept.
fn resize(l: &mut SceneLayer, size: u32) {
    let SceneSource::Captions { size: old, .. } = &mut l.source else { return };
    let from = (*old).max(1);
    *old = size;
    if from == size {
        return;
    }
    for f in Format::ALL {
        let (_, ch) = canvas_of(f);
        let p = l.place_mut(f);
        let (top, margin) = edge_of(*p, ch);
        p.height = ((u64::from(p.height) * u64::from(size) / u64::from(from)) as u32).clamp(1, ch);
        let room = ch - p.height;
        let m = margin.min(room);
        p.y = if top { m } else { room - m } as i32;
    }
}

/// Every captions layer's text `size` px (in [`CAPTION_SIZES`]).
pub fn set_size(c: &mut Collection, size: u32) -> bool {
    let size = size.clamp(*CAPTION_SIZES.start(), *CAPTION_SIZES.end());
    each_layer(c, |l| resize(l, size))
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

    fn screen() -> SceneLayer {
        crate::scenes::full(SceneSource::Monitor { connector: "DP-1".into() })
    }

    fn two_scenes() -> Collection {
        let mut c = Collection::starting_with(Some(SceneSource::Monitor { connector: "DP-1".into() }));
        c.scenes.push(crate::scenes::SceneDef::new("Outra", vec![screen()]));
        c
    }

    fn captions(c: &Collection) -> Vec<&SceneLayer> {
        c.scenes.iter().flat_map(|s| s.layers.iter()).filter(|l| is_captions(l)).collect()
    }

    /// The Captions page's "Burn into the video": on, every scene gets the layer the scene editor adds (on top, the band
    /// 64 px above the bottom in every format), with the page's look; off, every captions layer goes; a full scene is
    /// left out and counted.
    #[test]
    fn burning_in_adds_and_removes_the_captions_layer_of_every_scene() {
        let mut c = two_scenes();
        let off = burn_of(&c);
        assert_eq!((off.scenes, off.with, off.all()), (2, 0, false));
        assert_eq!((off.style, off.size, off.top, off.margin), (CaptionStyle::Band, CAPTION_SIZE, false, DEFAULT_MARGIN));
        assert_eq!(set_burn(&mut c, true, off), (true, 0));
        let b = burn_of(&c);
        assert!(b.all(), "{b:?}");
        let (place, places) = crate::scenes::caption_places();
        for s in &c.scenes {
            let l = s.layers.last().unwrap();
            assert!(is_captions(l), "on top of the stack");
            assert_eq!((l.place, l.places), (place, places), "where the scene editor puts it");
        }
        assert_eq!(set_burn(&mut c, true, b), (false, 0), "twice: nothing more");
        // one scene full: left out, said
        c.scenes.push(crate::scenes::SceneDef::new("Cheia", (0..MAX_LAYERS).map(|_| screen()).collect()));
        assert_eq!(set_burn(&mut c, true, b), (false, 1));
        assert_eq!((burn_of(&c).with, burn_of(&c).scenes), (2, 3));
        assert_eq!(set_burn(&mut c, false, b), (true, 0));
        assert!(captions(&c).is_empty());
        assert_eq!(c.scenes[0].layers, vec![screen()], "the other layers stay");
        // on again with the page's look: outlined, at the top, 100 px from it, larger
        let look = Burn { style: CaptionStyle::Outline, size: 72, top: true, margin: 100, ..b };
        set_burn(&mut c, true, look);
        let l = captions(&c)[0];
        assert_eq!(l.source, SceneSource::Captions { style: CaptionStyle::Outline, size: 72 });
        assert_eq!((l.place.y, l.place.height), (100, 360), "twice the text, twice the band");
        let after = burn_of(&c);
        assert_eq!((after.style, after.size, after.top, after.margin), (CaptionStyle::Outline, 72, true, 100));
    }

    /// The look: style, edge, margin and size change every captions layer, in every format; the margin and the size stay
    /// on the canvas.
    #[test]
    fn the_look_changes_every_captions_layer_in_every_format() {
        let mut c = two_scenes();
        let look = burn_of(&c);
        set_burn(&mut c, true, look);
        assert!(set_style(&mut c, CaptionStyle::Outline));
        assert!(!set_style(&mut c, CaptionStyle::Outline), "the same: nothing changes");
        assert!(captions(&c).iter().all(|l| matches!(l.source, SceneSource::Captions { style: CaptionStyle::Outline, .. })));
        assert!(set_top(&mut c, true));
        for l in captions(&c) {
            for f in Format::ALL {
                assert_eq!(l.place_in(f).y, DEFAULT_MARGIN as i32, "{f:?}: at the top, the margin kept");
            }
        }
        assert!(burn_of(&c).top);
        assert!(set_margin(&mut c, 10));
        assert_eq!(captions(&c)[1].place_in(Format::Vertical).y, 10);
        assert!(set_top(&mut c, false));
        for l in captions(&c) {
            for f in Format::ALL {
                let (_, ch) = canvas_of(f);
                let p = l.place_in(f);
                assert_eq!(p.y + p.height as i32, ch as i32 - 10, "{f:?}: at the bottom, 10 px above it");
            }
        }
        assert_eq!((burn_of(&c).top, burn_of(&c).margin), (false, 10));
        // a margin past the range, or past the room: the layer stays whole on the canvas
        set_margin(&mut c, 5000);
        assert_eq!(burn_of(&c).margin, *MARGINS.end());
        // the size: the text and the band with it, the bottom edge kept
        let h = captions(&c)[0].place.height;
        assert!(set_size(&mut c, CAPTION_SIZE * 2));
        let l = captions(&c)[0];
        assert_eq!((l.place.height, burn_of(&c).size), (h * 2, CAPTION_SIZE * 2));
        assert_eq!(edge_of(l.place, crate::scenes::CANVAS.1), (false, *MARGINS.end()));
        set_size(&mut c, 10_000);
        assert_eq!(burn_of(&c).size, *CAPTION_SIZES.end());
        for l in captions(&c) {
            for f in Format::ALL {
                let (_, ch) = canvas_of(f);
                let p = l.place_in(f);
                assert!(p.y >= 0 && p.y as u32 + p.height <= ch, "{f:?}: on the canvas {p:?}");
            }
        }
        // nothing to change without a captions layer
        let look = burn_of(&c);
        set_burn(&mut c, false, look);
        assert!(!set_style(&mut c, CaptionStyle::Band) && !set_top(&mut c, true) && !set_size(&mut c, 40) && !set_margin(&mut c, 3));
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
