//! Project files for other editors ("Outros editores (arquivo de projeto)" in "Pós-gravação"): a recording with its
//! markers, and its ISO sound files, as a timeline another editor opens. OpenTimelineIO (`.otio`), Final Cut Pro X XML
//! (`.fcpxml` 1.9, which DaVinci Resolve imports too) and Final Cut Pro 7 XML (`xmeml` 4, what Premiere Pro imports as
//! "Final Cut Pro XML"). The media is pointed at where it is (`file://` URLs): never copied, never re-encoded.
//!
//! What goes in: the recording's picture; its sound, each track in a file of its own on a track of its own (an editor
//! takes one sound per file, or plays them all): the mix copied from the recording, and each source from its ISO file
//! when there is one for each, else copied from the recording too (the very packets: never re-encoded,
//! [`cast_mux::extract`]); its markers on the frame grid. What plays when the project opens is what the recording
//! plays, every sound once: the mix; its sources are there, turned off (they are in it), for editing. A recording from
//! before the mix plays each source, but the sound of a program or of a media file beside the computer's (a program's is
//! in it already, and that file does not say which is which). Each source of a scene recorded alone (its video ISO file,
//! `<name> · ISO tela DP-1.mp4`) is on a picture track of its own above the recording's, turned off: the recording's
//! picture is what shows. The engine keeps no record of scene switches (no file beside the recording says when a scene
//! changed), so a recording is one clip.
//!
//! The generators are pure (a [`Project`] in, text out); [`gather`] reads the files and copies the sound tracks (off
//! the GTK thread).

use std::ffi::OsString;
use std::io::{self, Write};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use cast_core::markers::Marker;
use cast_core::{tr, trf};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

/// The rates a project can have: a recording's measured rate is snapped to the nearest.
pub const RATES: [u32; 5] = [24, 25, 30, 50, 60];
/// The engine's default rate: taken when a picture's frames say nothing of the rate it was captured at.
const FALLBACK_RATE: u32 = 60;
/// The picture size of a project with no picture (a sound file alone): an editor's sequence needs one.
const FALLBACK_SIZE: (u32, u32) = (1920, 1080);
/// The sound's sample rate (the engine records Opus at 48 kHz).
const SAMPLE_RATE: u32 = 48_000;

/// The kinds of project file, one per button of the page.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Kind {
    /// FCPXML with markers (what DaVinci Resolve reads as timeline markers).
    Resolve,
    /// Final Cut Pro 7 XML (`xmeml`): Premiere Pro's "Final Cut Pro XML" import.
    Premiere,
    /// FCPXML with chapter markers (Final Cut Pro writes them as the exported file's chapters).
    FinalCut,
    /// OpenTimelineIO.
    Otio,
}

impl Kind {
    /// In the order of the page's buttons.
    pub const ALL: [Kind; 4] = [Kind::Resolve, Kind::Premiere, Kind::FinalCut, Kind::Otio];

    /// What its button says: the editor, or the format for OTIO.
    pub fn label(self) -> &'static str {
        match self {
            Kind::Resolve => "DaVinci Resolve",
            Kind::Premiere => "Premiere Pro",
            Kind::FinalCut => "Final Cut Pro",
            Kind::Otio => ".otio",
        }
    }

    pub fn extension(self) -> &'static str {
        match self {
            Kind::Resolve | Kind::FinalCut => "fcpxml",
            Kind::Premiere => "xml",
            Kind::Otio => "otio",
        }
    }

    /// Its file's name for a recording named `stem`: `<stem> (DaVinci Resolve).fcpxml`, `<stem> (Premiere Pro).xml`,
    /// `<stem>.otio` (each editor's file can sit beside the others).
    pub fn file_name(self, stem: &str) -> String {
        match self {
            Kind::Otio => format!("{stem}.otio"),
            k => format!("{stem} ({}).{}", k.label(), k.extension()),
        }
    }

    /// What its button's tooltip says: the format, where the editor imports it, what goes in.
    pub fn about(self) -> &'static str {
        match self {
            Kind::Resolve => tr("FCPXML for DaVinci Resolve (File › Import › Timeline): the recording, its sound and its markers."),
            Kind::Premiere => tr("Final Cut Pro 7 XML for Premiere Pro (File › Import): the recording, its sound and its markers."),
            Kind::FinalCut => tr("FCPXML for Final Cut Pro (File › Import › XML): the recording, its sound and its markers as chapters."),
            Kind::Otio => tr("OpenTimelineIO, for the editors that read it: the recording, its sound and its markers."),
        }
    }

    /// Where the editor opens it, said once it is saved.
    pub fn how_to_open(self) -> &'static str {
        match self {
            Kind::Resolve => tr("In DaVinci Resolve: File › Import › Timeline."),
            Kind::Premiere => tr("In Premiere Pro: File › Import."),
            Kind::FinalCut => tr("In Final Cut Pro: File › Import › XML."),
            Kind::Otio => tr("Open it in an editor that reads OpenTimelineIO."),
        }
    }

    pub fn render(self, p: &Project) -> String {
        match self {
            Kind::Resolve => fcpxml(p, false),
            Kind::FinalCut => fcpxml(p, true),
            Kind::Premiere => xmeml(p),
            Kind::Otio => otio(p),
        }
    }
}

/// A sound track of a file.
#[derive(Clone, Debug, PartialEq)]
pub struct Sound {
    /// Its name in the file ("Microfone").
    pub name: String,
    pub channels: u16,
}

/// A file of the project and what it holds.
#[derive(Clone, Debug, PartialEq)]
pub struct Media {
    /// Absolute.
    pub path: PathBuf,
    /// The picture's size, when the file has a picture.
    pub video: Option<(u32, u32)>,
    /// Its sound tracks, in the file's order (an editor's track index is the place here, from 1).
    pub sounds: Vec<Sound>,
    /// Its first sound track is the mix of the others, the one a player plays (the file says so: the only one of its
    /// sound tracks enabled); the others are its sources apart, for editing. A recording since the mix was made; not one
    /// from before, nor a file with one sound.
    pub mix: bool,
    /// Whole frames of the project's rate that it plays (never more than it holds).
    pub frames: u64,
}

impl Media {
    /// Its name in an editor: the file's name without `.mp4`.
    pub fn name(&self) -> String {
        self.path.file_stem().map(|n| n.to_string_lossy().to_string()).unwrap_or_default()
    }

    fn file_name(&self) -> String {
        self.path.file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_default()
    }

    fn channels(&self) -> u16 {
        self.sounds.iter().map(|s| s.channels).max().unwrap_or(2).max(1)
    }

    /// Its sources: every sound track but the mix.
    pub fn sources(&self) -> &[Sound] {
        &self.sounds[usize::from(self.mix).min(self.sounds.len())..]
    }
}

/// One sound of a project, or one source's picture: a file holding that alone (an editor's track).
#[derive(Clone, Debug, PartialEq)]
pub struct Track {
    /// Its name in the recording ("Mistura", "Microfone", "tela DP-1").
    pub name: String,
    pub media: Media,
    /// Played (shown) when the project opens (see the module's text: every sound once, the recording's picture); off,
    /// it is there for editing.
    pub on: bool,
}

/// A recording as a project: what the generators take.
#[derive(Clone, Debug, PartialEq)]
pub struct Project {
    pub name: String,
    /// Frames per second (one of [`RATES`]).
    pub fps: u32,
    /// The recording: its picture is the project's, its length the project's (its sound is in `sounds`, apart).
    pub main: Media,
    /// The sound, each in a file of its own: the mix first, then each source, in the recording's order.
    pub sounds: Vec<Track>,
    /// Each source of the scene recorded alone (its video ISO file, its picture only), off: by name.
    pub pictures: Vec<Track>,
    /// The markers: frame (inside `main`) and label, in time order.
    pub markers: Vec<(u64, String)>,
}

impl Project {
    /// The frames of `m` that the project plays: never past the picture's end (a sound may last a little longer).
    fn played(&self, m: &Media) -> u64 {
        if self.main.video.is_some() {
            m.frames.min(self.main.frames)
        } else {
            m.frames
        }
    }

    /// The files of the project, each once: the recording first (when its picture is there, or nothing else is), then
    /// each sound's, then each source's picture.
    fn files(&self) -> Vec<&Media> {
        let mut files = Vec::new();
        if self.main.video.is_some() || self.sounds.is_empty() {
            files.push(&self.main);
        }
        for t in self.sounds.iter().chain(&self.pictures) {
            if !files.iter().any(|m| m.path == t.media.path) {
                files.push(&t.media);
            }
        }
        files
    }
}

/// The nominal rate of a picture whose most common frame interval is `usual_ms` and that has `samples` frames over
/// `duration_s`. A screen capture's rate varies (a frame comes when the screen changes, none while it stands still), so
/// its average is lower than the rate it was captured at (round 1 of the lab: 25,1 frames a second on average for a
/// 30 Hz source whose first frame stayed 0,8 s): the usual interval is taken, the average only when there is none.
/// Either is snapped to the nearest of [`RATES`]; below 20 frames a second (a mostly still screen) neither says the
/// rate it was captured at, and the engine's default is taken.
pub fn nominal_fps(usual_ms: Option<u32>, samples: u64, duration_s: f64) -> u32 {
    let rate = match usual_ms.filter(|ms| *ms > 0) {
        Some(ms) => 1000.0 / ms as f64,
        None if duration_s > 0.0 => samples as f64 / duration_s,
        None => 0.0,
    };
    if !rate.is_finite() || rate < 20.0 {
        return FALLBACK_RATE;
    }
    RATES.into_iter().min_by(|a, b| (*a as f64 - rate).abs().total_cmp(&(*b as f64 - rate).abs())).unwrap_or(FALLBACK_RATE)
}

/// Whole frames of `fps` in `seconds`, rounded down so that a clip never asks for more than its file holds (with a
/// thousandth of a frame of slack for the float's error: 899.9995 frames are 900).
pub fn frames_in(seconds: f64, fps: u32) -> u64 {
    if !seconds.is_finite() || seconds <= 0.0 {
        return 0;
    }
    (seconds * fps as f64 + 1e-3).floor() as u64
}

/// Markers on the frame grid: each on its nearest frame, kept inside the clip (one made after its last frame, as the
/// recording stopped, goes on the last frame), named by its label or, without one, by its time; in time order.
pub fn place_markers(markers: &[Marker], fps: u32, frames: u64) -> Vec<(u64, String)> {
    let mut out: Vec<(u64, String)> = markers
        .iter()
        .filter(|m| m.at_s.is_finite() && m.at_s >= 0.0)
        .map(|m| {
            let frame = ((m.at_s * fps as f64).round() as u64).min(frames.saturating_sub(1));
            let label = m.label.trim();
            (frame, if label.is_empty() { cast_core::markers::clock(m.at_s) } else { label.to_string() })
        })
        .collect();
    out.sort_by_key(|(f, _)| *f);
    out
}

/// The recording a file belongs to: for `<name> · 9x16.mp4`, `<name> · 1x1.mp4` and `<name> · ISO <sound>.mp4`, the
/// `<name>.mp4` beside it, when it is there.
pub fn main_recording(path: &Path) -> Option<PathBuf> {
    let stem = path.file_stem()?.to_str()?;
    let base = cast_core::Format::ALL
        .iter()
        .find_map(|f| stem.strip_suffix(&format!(" · {}", f.file_tag())))
        .or_else(|| stem.rfind(" · ISO ").map(|i| &stem[..i]))?;
    let main = path.with_file_name(format!("{base}.mp4"));
    main.is_file().then_some(main)
}

fn shown(p: &Path) -> String {
    cast_core::text::escape_unsafe(&p.display().to_string())
}

/// What a file holds, in frames of `fps`: the picture's length when it has one (the clip is the picture), the longest
/// sound's otherwise.
fn media_of(path: &Path, i: &cast_mux::inspect::Inspection, fps: u32) -> Media {
    let video = i.video().filter(|v| v.samples > 0);
    let end_s = match video {
        Some(v) => v.end_s(),
        None => i.audio().map(|t| t.end_s()).fold(0.0, f64::max),
    };
    Media {
        path: std::path::absolute(path).unwrap_or_else(|_| path.to_path_buf()),
        // a size the file does not say (0): the common one, so that the sequence has one
        video: video.map(|v| if v.width > 0 && v.height > 0 { (v.width, v.height) } else { FALLBACK_SIZE }),
        sounds: i.audio().map(|t| Sound { name: t.name.clone(), channels: t.channels }).collect(),
        mix: i.mix().is_some(),
        frames: frames_in(end_s, fps),
    }
}

/// The file sound track `k` (from 0) of the recording at `path`, named `name`, is copied to, beside it:
/// `<name> · faixa 2 microfone.mp4` (renamed and removed with it).
pub fn track_file(path: &Path, k: usize, name: &str) -> PathBuf {
    let stem = path.file_stem().map(|n| n.to_string_lossy().to_string()).unwrap_or_default();
    let name: String = name.to_lowercase().chars().map(|c| if c == '/' || c.is_control() { '_' } else { c }).collect();
    path.with_file_name(format!("{stem} · {} {} {name}.mp4", tr("track"), k + 1))
}

/// Sound track `k` of the recording at `path` (read as `info`) in a file of its own at `to`: the one there when it is
/// that copy already (a file of ours, not a link, with that one sound, as many packets, to the same end), else copied
/// anew, written whole beside it and renamed over it. It has the recording's time (a list of recordings, newest first,
/// shows it with its recording, not above it).
fn copied(path: &Path, info: &cast_mux::inspect::Inspection, k: usize, to: &Path, fps: u32) -> Result<Media, String> {
    let Some(t) = info.audio().nth(k) else { return Err(trf("{file} has no such sound track.", &[("file", shown(path))])) };
    let same = |i: &cast_mux::inspect::Inspection| {
        let mut sounds = i.audio();
        i.is_ours()
            && i.video().is_none()
            && sounds.next().is_some_and(|a| (a.samples, a.end_ticks, a.name.as_str()) == (t.samples, t.end_ticks, t.name.as_str()))
            && sounds.next().is_none()
    };
    if std::fs::symlink_metadata(to).is_ok_and(|m| m.is_file()) {
        if let Some(i) = cast_mux::inspect::inspect_file(to).ok().filter(same) {
            return Ok(media_of(to, &i, fps));
        }
    }
    let failed =
        |why: String| trf("Could not copy the sound {name} of {file}: {why}", &[("name", t.name.clone()), ("file", shown(path)), ("why", why)]);
    let name = to.file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_default();
    let tmp = to.with_file_name(format!(".{name}.{}.{}.tmp", std::process::id(), TMP.fetch_add(1, Ordering::Relaxed)));
    let done = cast_mux::extract::copy_sound(path, k, &tmp).and_then(|_| std::fs::rename(&tmp, to));
    if let Err(e) = done {
        let _ = std::fs::remove_file(&tmp);
        return Err(failed(e.to_string()));
    }
    if let Ok(when) = std::fs::metadata(path).and_then(|m| m.modified()) {
        let _ = std::fs::OpenOptions::new().write(true).custom_flags(libc::O_NOFOLLOW).open(to).and_then(|f| f.set_modified(when));
    }
    let i = cast_mux::inspect::inspect_file(to).map_err(|e| failed(e.to_string()))?;
    Ok(media_of(to, &i, fps))
}

/// Whether a sound track named `name` is the computer's sound (by the name the recorder gives it, in this language or
/// in English).
fn is_computer(name: &str) -> bool {
    [tr("Desktop"), "Desktop", tr("Computer sound"), "Computer sound"].contains(&name)
}

/// Whether a sound track named `name` is a program's or a media file's (the recorder names both alike).
fn is_sound_of(name: &str) -> bool {
    let prefix = |lang: &str| lang.split("{app}").next().unwrap_or_default().to_string();
    [prefix(tr("Sound of {app}")), prefix("Sound of {app}")].iter().any(|p| !p.is_empty() && name.starts_with(p.as_str()))
}

/// Reads a recording (and the files beside it) as a project: its picture, markers and sound, each sound track in a file
/// of its own ([`Track`]): the mix copied from it ([`track_file`]), each source from its ISO file (`<name> · ISO
/// <sound>.mp4`, the recorder's names) when there is one for each, else copied from it too; and each source of the scene
/// recorded alone ([`pictures_beside`]). A file of one sound (an ISO file) is that sound; a source's picture alone (a
/// video ISO file) is its recording's project. A format's file (`<name> · 9x16.mp4`) or an ISO file without markers of
/// its own takes its recording's.
pub fn gather(path: &Path) -> Result<Project, String> {
    let read =
        |p: &Path| cast_mux::inspect::inspect_file(p).map_err(|e| trf("Could not read {file}: {why}", &[("file", shown(p)), ("why", e.to_string())]));
    let info = read(path)?;
    if !info.is_ours() || info.tracks.iter().all(|t| t.samples == 0) {
        return Err(trf("{file} has no picture or sound recorded by Kalango Cast: there is nothing to put in a project.", &[("file", shown(path))]));
    }
    // a source's picture alone: the recording it is part of (with it, and every other source, beside its picture)
    if info.video().is_some() && info.audio().next().is_none() && path.file_stem().is_some_and(|s| s.to_string_lossy().contains(" · ISO ")) {
        if let Some(owner) = main_recording(path) {
            return gather(&owner);
        }
    }
    let fps = info.video().filter(|v| v.samples > 0).map_or(FALLBACK_RATE, |v| nominal_fps(v.usual_frame_ms(), v.samples, v.duration_s()));
    let main = media_of(path, &info, fps);
    if main.frames == 0 {
        return Err(trf("{file} is shorter than a frame: there is nothing to put in a project.", &[("file", shown(path))]));
    }
    let owner = main_recording(path);
    let stem = path.file_stem().map(|n| n.to_string_lossy().to_string()).unwrap_or_default();
    let is_iso = owner.is_some() && stem.contains(" · ISO ");
    let alone = main.video.is_none() && main.sounds.len() == 1;
    let iso = if is_iso || alone || main.sources().is_empty() {
        Vec::new()
    } else {
        // the recorder names them after the recording (the format's own recording, for a format's file)
        let base = owner.as_deref().and_then(Path::file_stem).map_or(stem.clone(), |s| s.to_string_lossy().to_string());
        let found: Vec<Media> = main
            .sources()
            .iter()
            .filter_map(|s| {
                let p = path.with_file_name(format!("{base} · ISO {}.mp4", s.name.to_lowercase()));
                let i = cast_mux::inspect::inspect_file(&p).ok()?;
                (i.is_ours() && i.video().is_none() && i.audio().any(|t| t.samples > 0)).then(|| media_of(&p, &i, fps))
            })
            .filter(|m| m.frames > 0)
            .collect();
        if found.len() == main.sources().len() {
            found
        } else {
            Vec::new()
        }
    };
    // what plays: the mix alone; before the mix, each source but a program's or a media file's beside the computer's
    let computer = main.sounds.iter().any(|s| is_computer(&s.name));
    let mut sounds = Vec::new();
    for (k, s) in main.sounds.iter().enumerate() {
        let mix = main.mix && k == 0;
        let on = if main.mix { mix } else { !(computer && is_sound_of(&s.name)) };
        // (the mix is the first; the ISO files are the sources')
        let media = if alone {
            main.clone()
        } else if let Some(m) = k.checked_sub(usize::from(main.mix)).and_then(|j| iso.get(j)) {
            m.clone()
        } else {
            copied(path, &info, k, &track_file(path, k, &s.name), fps)?
        };
        sounds.push(Track { name: s.name.clone(), media, on });
    }
    let mut marks = cast_core::markers::read(path);
    if marks.is_empty() {
        if let Some(o) = &owner {
            marks = cast_core::markers::read(o);
        }
    }
    // the sources alone, beside the recording (a format's file's recording's), with a picture to show them over
    let pictures = if main.video.is_some() && !is_iso {
        let base = owner.as_deref().unwrap_or(path);
        pictures_beside(base, fps).into_iter().map(|(name, media)| Track { name, media, on: false }).collect()
    } else {
        Vec::new()
    };
    Ok(Project { name: main.name(), fps, markers: place_markers(&marks, fps, main.frames), main, sounds, pictures })
}

/// The sources of the scene recorded alone beside `recording` (`<name> · ISO <source>.mp4`: a file of ours with a picture
/// and no sound; an ISO sound file has no picture), by name (the part after "ISO "), in the order of their names.
pub fn pictures_beside(recording: &Path, fps: u32) -> Vec<(String, Media)> {
    let Some(stem) = recording.file_stem().map(|s| s.to_string_lossy().to_string()) else { return Vec::new() };
    let Some(dir) = recording.parent() else { return Vec::new() };
    let prefix = format!("{stem} · ISO ");
    let Ok(entries) = std::fs::read_dir(if dir.as_os_str().is_empty() { Path::new(".") } else { dir }) else { return Vec::new() };
    let mut out: Vec<(String, Media)> = entries
        .flatten()
        .filter_map(|e| {
            let file = e.file_name().to_string_lossy().to_string();
            let name = file.strip_prefix(&prefix)?.strip_suffix(".mp4")?.to_string();
            // (a regular file, never through a link)
            if !e.file_type().ok()?.is_file() {
                return None;
            }
            let p = recording.with_file_name(&file);
            let i = cast_mux::inspect::inspect_file(&p).ok()?;
            let picture = i.is_ours() && i.audio().next().is_none() && i.video().is_some_and(|v| v.samples > 0);
            picture.then(|| (name, media_of(&p, &i, fps))).filter(|(_, m)| m.frames > 0)
        })
        .collect();
    out.sort_by(|a, b| a.0.cmp(&b.0));
    out
}

/// A `file://` URL of an absolute path: every byte but the unreserved ones and `/` percent-encoded (a space, `·`, `ç`,
/// `#`, `%`, `?` and bytes that are not UTF-8 alike). With `localhost`, `file://localhost/…` (as Final Cut Pro 7 XML
/// writes them).
pub fn file_url(path: &Path, localhost: bool) -> String {
    let abs = std::path::absolute(path).unwrap_or_else(|_| path.to_path_buf());
    let mut out = String::from(if localhost { "file://localhost" } else { "file://" });
    for &b in abs.as_os_str().as_bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'.' | b'_' | b'~' | b'/') {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

/// Text for XML (an attribute's value or an element's text): the five special characters as entities, the white space
/// an attribute would fold as character references, and what XML 1.0 cannot carry at all (the other control
/// characters, U+FFFE, U+FFFF) as U+FFFD.
pub fn xml_text(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        match c {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&apos;"),
            '\t' => out.push_str("&#9;"),
            '\n' => out.push_str("&#10;"),
            '\r' => out.push_str("&#13;"),
            c if (c as u32) < 0x20 || c == '\u{fffe}' || c == '\u{ffff}' => out.push('\u{fffd}'),
            c => out.push(c),
        }
    }
    out
}

/// An indented XML document, written as it goes.
struct Xml {
    out: String,
    depth: usize,
}

impl Xml {
    fn new(doctype: &str) -> Xml {
        Xml { out: format!("<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n<!DOCTYPE {doctype}>\n"), depth: 0 }
    }

    fn tag(&mut self, name: &str, attrs: &[(&str, &str)], close: &str) {
        self.out.extend(std::iter::repeat_n("    ", self.depth));
        self.out.push('<');
        self.out.push_str(name);
        for (k, v) in attrs {
            self.out.push_str(&format!(" {k}=\"{}\"", xml_text(v)));
        }
        self.out.push_str(close);
        self.out.push('\n');
    }

    fn start(&mut self, name: &str, attrs: &[(&str, &str)]) {
        self.tag(name, attrs, ">");
        self.depth += 1;
    }

    fn empty(&mut self, name: &str, attrs: &[(&str, &str)]) {
        self.tag(name, attrs, "/>");
    }

    fn end(&mut self, name: &str) {
        self.depth -= 1;
        self.out.extend(std::iter::repeat_n("    ", self.depth));
        self.out.push_str(&format!("</{name}>\n"));
    }

    fn leaf(&mut self, name: &str, text: &str) {
        self.out.extend(std::iter::repeat_n("    ", self.depth));
        self.out.push_str(&format!("<{name}>{}</{name}>\n", xml_text(text)));
    }
}

/// A time of FCPXML on the frame grid: `frames/fps s` ("0s" for none).
fn fcp_time(frames: u64, fps: u32) -> String {
    if frames == 0 {
        "0s".into()
    } else {
        format!("{frames}/{fps}s")
    }
}

/// Final Cut Pro X XML 1.9 (the first with `media-rep`; Final Cut Pro 10.4.7 and later, DaVinci Resolve 17 and later
/// import it): one event with one project whose primary storyline is the recording's picture (its own sound left out),
/// each sound a clip connected below it, from its own file, the ones not played turned off (`enabled="0"`, there for
/// editing), each source's picture a clip connected above it, turned off; the markers on the recording's clip
/// (`chapter-marker` with `chapters`, `marker` otherwise). Without a picture, the first sound is the storyline.
pub fn fcpxml(p: &Project, chapters: bool) -> String {
    let t = |f: u64| fcp_time(f, p.fps);
    let (w, h) = p.main.video.unwrap_or(FALLBACK_SIZE);
    let mut x = Xml::new("fcpxml");
    x.start("fcpxml", &[("version", "1.9")]);
    x.start("resources", &[]);
    let format = |x: &mut Xml, id: &str, (w, h): (u32, u32)| {
        x.empty(
            "format",
            &[("id", id), ("frameDuration", &t(1)), ("width", &w.to_string()), ("height", &h.to_string()), ("colorSpace", "1-1-1 (Rec. 709)")],
        );
    };
    format(&mut x, "r1", (w, h));
    // (a picture of another size than the recording's has a format of its own: a source alone beside a 9:16 file)
    let format_id = |m: &Media| match m.video {
        Some((mw, mh)) if (mw, mh) != (w, h) => format!("rf{mw}x{mh}"),
        _ => "r1".to_string(),
    };
    let mut sizes: Vec<(u32, u32)> = Vec::new();
    for size in p.pictures.iter().filter_map(|t| t.media.video).filter(|s| *s != (w, h)) {
        if !sizes.contains(&size) {
            sizes.push(size);
            format(&mut x, &format!("rf{}x{}", size.0, size.1), size);
        }
    }
    let files = p.files();
    let id_of = |m: &Media| format!("r{}", files.iter().position(|f| f.path == m.path).unwrap_or(0) + 2);
    for m in &files {
        let (id, name, duration, fmt) = (id_of(m), m.name(), t(m.frames), format_id(m));
        let (sources, channels) = (m.sounds.len().to_string(), m.channels().to_string());
        let mut a: Vec<(&str, &str)> = vec![("id", &id), ("name", &name), ("start", "0s"), ("duration", &duration)];
        if m.video.is_some() {
            a.extend([("hasVideo", "1"), ("format", fmt.as_str()), ("videoSources", "1")]);
        }
        if !m.sounds.is_empty() {
            a.extend([("hasAudio", "1"), ("audioSources", sources.as_str()), ("audioChannels", channels.as_str()), ("audioRate", "48000")]);
        }
        x.start("asset", &a);
        x.empty("media-rep", &[("kind", "original-media"), ("src", &file_url(&m.path, false))]);
        x.end("asset");
    }
    x.end("resources");
    x.start("library", &[]);
    x.start("event", &[("name", "Kalango Cast")]);
    x.start("project", &[("name", &p.name)]);
    let layout = if files.iter().any(|m| m.channels() >= 2) { "stereo" } else { "mono" };
    x.start(
        "sequence",
        &[("format", "r1"), ("duration", &t(p.main.frames)), ("tcStart", "0s"), ("tcFormat", "NDF"), ("audioLayout", layout), ("audioRate", "48k")],
    );
    x.start("spine", &[]);
    // the storyline: the picture (its sound left out: each sound is a clip below), or the first sound without one
    let video = p.main.video.is_some();
    let (lead, lead_name, lead_on, below) = match p.sounds.split_first() {
        Some((first, rest)) if !video => (&first.media, first.name.clone(), first.on, rest),
        _ => (&p.main, p.main.name(), true, &p.sounds[..]),
    };
    let (lead_id, lead_duration) = (id_of(lead), t(p.played(lead)));
    let mut clip: Vec<(&str, &str)> =
        vec![("ref", &lead_id), ("offset", "0s"), ("name", &lead_name), ("start", "0s"), ("duration", &lead_duration), ("tcFormat", "NDF")];
    if video {
        clip.push(("format", "r1"));
        if !p.sounds.is_empty() {
            clip.push(("srcEnable", "video"));
        }
    }
    if !lead_on {
        clip.push(("enabled", "0"));
    }
    x.start("asset-clip", &clip);
    // connected clips first, then the markers (the order of the DTD)
    for (k, s) in below.iter().enumerate() {
        let (id, lane, duration) = (id_of(&s.media), format!("-{}", k + 1), t(p.played(&s.media)));
        let mut a: Vec<(&str, &str)> = vec![
            ("ref", &id),
            ("lane", &lane),
            ("offset", "0s"),
            ("name", &s.name),
            ("start", "0s"),
            ("duration", &duration),
            ("audioRole", "dialogue"),
        ];
        if !s.on {
            a.push(("enabled", "0"));
        }
        x.empty("asset-clip", &a);
    }
    // each source's picture above it, at the recording's start
    for (k, s) in p.pictures.iter().enumerate() {
        let (id, lane, duration, fmt) = (id_of(&s.media), (k + 1).to_string(), t(p.played(&s.media)), format_id(&s.media));
        let mut a: Vec<(&str, &str)> = vec![
            ("ref", &id),
            ("lane", &lane),
            ("offset", "0s"),
            ("name", &s.name),
            ("start", "0s"),
            ("duration", &duration),
            ("format", &fmt),
            ("tcFormat", "NDF"),
        ];
        if !s.on {
            a.push(("enabled", "0"));
        }
        x.empty("asset-clip", &a);
    }
    for (frame, label) in &p.markers {
        if chapters {
            x.empty("chapter-marker", &[("start", &t(*frame)), ("duration", &t(1)), ("value", label), ("posterOffset", "0s")]);
        } else {
            x.empty("marker", &[("start", &t(*frame)), ("duration", &t(1)), ("value", label)]);
        }
    }
    x.end("asset-clip");
    x.end("spine");
    x.end("sequence");
    x.end("project");
    x.end("event");
    x.end("library");
    x.end("fcpxml");
    x.out
}

fn xmeml_rate(x: &mut Xml, fps: u32) {
    x.start("rate", &[]);
    x.leaf("timebase", &fps.to_string());
    x.leaf("ntsc", "FALSE");
    x.end("rate");
}

fn xmeml_timecode(x: &mut Xml, fps: u32) {
    x.start("timecode", &[]);
    xmeml_rate(x, fps);
    x.leaf("string", "00:00:00:00");
    x.leaf("frame", "0");
    x.leaf("displayformat", "NDF");
    x.end("timecode");
}

fn xmeml_picture(x: &mut Xml, fps: u32, (w, h): (u32, u32)) {
    x.start("samplecharacteristics", &[]);
    xmeml_rate(x, fps);
    x.leaf("width", &w.to_string());
    x.leaf("height", &h.to_string());
    x.leaf("anamorphic", "FALSE");
    x.leaf("pixelaspectratio", "square");
    x.leaf("fielddominance", "none");
    x.end("samplecharacteristics");
}

fn xmeml_sound_format(x: &mut Xml) {
    x.start("samplecharacteristics", &[]);
    x.leaf("depth", "16");
    x.leaf("samplerate", &SAMPLE_RATE.to_string());
    x.end("samplecharacteristics");
}

/// A clip item of the sequence.
struct Item<'a> {
    id: String,
    /// Its name in the editor.
    name: String,
    media: &'a Media,
    file_id: String,
    master_id: String,
    /// The sound track of the file it plays (from 1), or `None` for the picture.
    sound: Option<usize>,
    /// Its track in the sequence (from 1, among the picture's or the sound's tracks).
    track: usize,
    /// Played (the sources beside the mix are there, turned off).
    on: bool,
}

/// Final Cut Pro 7 XML (`xmeml` version 4), which Premiere Pro imports: one sequence, the picture on V1, each source's
/// picture alone on a track above it, turned off, each sound on a track of its own from its own file, the ones not
/// played turned off (the mix plays; its sources, the same sounds, are there for editing), the markers on the
/// recording's clip.
pub fn xmeml(p: &Project) -> String {
    let fps = p.fps;
    let size = p.main.video.unwrap_or(FALLBACK_SIZE);
    let files = p.files();
    let file_of = |m: &Media| files.iter().position(|f| f.path == m.path).unwrap_or(0) + 1;
    let mut items: Vec<Item> = Vec::new();
    if p.main.video.is_some() {
        let f = file_of(&p.main);
        items.push(Item {
            id: "clipitem-1".into(),
            name: p.main.name(),
            media: &p.main,
            file_id: format!("file-{f}"),
            master_id: format!("masterclip-{f}"),
            sound: None,
            track: 1,
            on: true,
        });
    }
    for (k, s) in p.sounds.iter().enumerate() {
        let f = file_of(&s.media);
        // (a file of one sound: its first)
        let source = if s.media.sounds.len() == 1 { 1 } else { k + 1 };
        items.push(Item {
            id: format!("clipitem-{}", items.len() + 1),
            name: s.name.clone(),
            media: &s.media,
            file_id: format!("file-{f}"),
            master_id: format!("masterclip-{f}"),
            sound: Some(source),
            track: k + 1,
            on: s.on,
        });
    }
    // each source's picture on a track above the recording's
    let first = 1 + usize::from(p.main.video.is_some());
    for (k, t) in p.pictures.iter().enumerate() {
        let f = file_of(&t.media);
        items.push(Item {
            id: format!("clipitem-{}", items.len() + 1),
            name: t.name.clone(),
            media: &t.media,
            file_id: format!("file-{f}"),
            master_id: format!("masterclip-{f}"),
            sound: None,
            track: first + k,
            on: t.on,
        });
    }
    // the markers go on the picture's clip, or on the first sound's when there is no picture
    let marked = items.first().map(|i| i.id.clone());
    let mut defined: Vec<String> = Vec::new();

    let mut x = Xml::new("xmeml");
    x.start("xmeml", &[("version", "4")]);
    x.start("sequence", &[("id", "sequence-1")]);
    x.leaf("name", &p.name);
    x.leaf("duration", &p.main.frames.to_string());
    xmeml_rate(&mut x, fps);
    xmeml_timecode(&mut x, fps);
    x.leaf("in", "-1");
    x.leaf("out", "-1");
    x.start("media", &[]);
    let write_item = |x: &mut Xml, it: &Item, defined: &mut Vec<String>| {
        let m = it.media;
        let (frames, played) = (m.frames.to_string(), p.played(m).to_string());
        x.start("clipitem", &[("id", &it.id)]);
        x.leaf("masterclipid", &it.master_id);
        x.leaf("name", &it.name);
        x.leaf("enabled", if it.on { "TRUE" } else { "FALSE" });
        x.leaf("duration", &frames);
        xmeml_rate(x, fps);
        x.leaf("start", "0");
        x.leaf("end", &played);
        x.leaf("in", "0");
        x.leaf("out", &played);
        if defined.contains(&it.file_id) {
            x.empty("file", &[("id", &it.file_id)]);
        } else {
            defined.push(it.file_id.clone());
            x.start("file", &[("id", &it.file_id)]);
            x.leaf("name", &m.file_name());
            x.leaf("pathurl", &file_url(&m.path, true));
            xmeml_rate(x, fps);
            x.leaf("duration", &frames);
            xmeml_timecode(x, fps);
            x.start("media", &[]);
            if let Some(v) = m.video {
                x.start("video", &[]);
                xmeml_picture(x, fps, v);
                x.end("video");
            }
            for s in &m.sounds {
                x.start("audio", &[]);
                xmeml_sound_format(x);
                x.leaf("channelcount", &s.channels.max(1).to_string());
                x.end("audio");
            }
            x.end("media");
            x.end("file");
        }
        if let Some(track) = it.sound {
            x.start("sourcetrack", &[]);
            x.leaf("mediatype", "audio");
            x.leaf("trackindex", &track.to_string());
            x.end("sourcetrack");
        }
        // the clips of one file play together (moved and cut together in the editor)
        let linked: Vec<&Item> = items.iter().filter(|o| o.file_id == it.file_id).collect();
        if linked.len() > 1 {
            for o in linked {
                x.start("link", &[]);
                x.leaf("linkclipref", &o.id);
                x.leaf("mediatype", if o.sound.is_some() { "audio" } else { "video" });
                x.leaf("trackindex", &o.track.to_string());
                x.leaf("clipindex", "1");
                x.end("link");
            }
        }
        if marked.as_deref() == Some(it.id.as_str()) {
            for (frame, label) in &p.markers {
                x.start("marker", &[]);
                x.leaf("comment", "");
                x.leaf("name", label);
                x.leaf("in", &frame.to_string());
                x.leaf("out", "-1");
                x.end("marker");
            }
        }
        x.end("clipitem");
    };
    let end_track = |x: &mut Xml| {
        x.leaf("enabled", "TRUE");
        x.leaf("locked", "FALSE");
        x.end("track");
    };
    x.start("video", &[]);
    x.start("format", &[]);
    xmeml_picture(&mut x, fps, size);
    x.end("format");
    for it in items.iter().filter(|i| i.sound.is_none()) {
        x.start("track", &[]);
        write_item(&mut x, it, &mut defined);
        end_track(&mut x);
    }
    x.end("video");
    x.start("audio", &[]);
    x.leaf("numOutputChannels", "2");
    x.start("format", &[]);
    xmeml_sound_format(&mut x);
    x.end("format");
    for it in items.iter().filter(|i| i.sound.is_some()) {
        x.start("track", &[]);
        write_item(&mut x, it, &mut defined);
        end_track(&mut x);
    }
    x.end("audio");
    x.end("media");
    x.end("sequence");
    x.end("xmeml");
    x.out
}

/// OpenTimelineIO (the JSON of `.otio`: `Timeline.1`, `Stack.1`, `Track.1`, `Clip.2`, `ExternalReference.1`,
/// `Marker.2`): the picture on a video track, each source's picture alone on a video track above it, turned off, each
/// sound on an audio track of its own from its own file, the ones not played turned off (the track's `enabled`: the mix
/// plays; its sources, the same sounds, are there for editing), the markers on the recording's clip (on the first
/// sound's without a picture).
pub fn otio(p: &Project) -> String {
    let rate = p.fps as f64;
    let rt = |v: u64| json!({ "OTIO_SCHEMA": "RationalTime.1", "rate": rate, "value": v as f64 });
    let range = |start: u64, duration: u64| json!({ "OTIO_SCHEMA": "TimeRange.1", "start_time": rt(start), "duration": rt(duration) });
    let markers = |on: bool| -> Vec<Value> {
        if !on {
            return Vec::new();
        }
        p.markers
            .iter()
            .map(|(f, label)| {
                json!({
                    "OTIO_SCHEMA": "Marker.2",
                    "metadata": {},
                    "name": label,
                    "color": "PURPLE",
                    "marked_range": range(*f, 1),
                    "comment": "",
                })
            })
            .collect()
    };
    let clip = |m: &Media, name: String, markers: Vec<Value>| {
        json!({
            "OTIO_SCHEMA": "Clip.2",
            "metadata": {},
            "name": name,
            "source_range": range(0, p.played(m)),
            "effects": [],
            "markers": markers,
            "enabled": true,
            "media_references": {
                "DEFAULT_MEDIA": {
                    "OTIO_SCHEMA": "ExternalReference.1",
                    "metadata": {},
                    "name": m.file_name(),
                    "available_range": range(0, m.frames),
                    "available_image_bounds": null,
                    "target_url": file_url(&m.path, false),
                }
            },
            "active_media_reference_key": "DEFAULT_MEDIA",
        })
    };
    let track = |name: String, kind: &str, on: bool, children: Vec<Value>| {
        json!({
            "OTIO_SCHEMA": "Track.1",
            "metadata": {},
            "name": name,
            "source_range": null,
            "effects": [],
            "markers": [],
            "enabled": on,
            "children": children,
            "kind": kind,
        })
    };
    let mut tracks = Vec::new();
    let has_video = p.main.video.is_some();
    if has_video {
        tracks.push(track("V1".into(), "Video", true, vec![clip(&p.main, p.main.name(), markers(true))]));
    }
    for (k, t) in p.pictures.iter().enumerate() {
        tracks.push(track(
            format!("V{} · {}", k + 1 + usize::from(has_video), t.name),
            "Video",
            t.on,
            vec![clip(&t.media, t.name.clone(), Vec::new())],
        ));
    }
    for (k, s) in p.sounds.iter().enumerate() {
        let first = !has_video && k == 0;
        tracks.push(track(format!("A{} · {}", k + 1, s.name), "Audio", s.on, vec![clip(&s.media, s.name.clone(), markers(first))]));
    }
    let timeline = json!({
        "OTIO_SCHEMA": "Timeline.1",
        "metadata": { "kalango_cast": { "fps": p.fps } },
        "name": p.name,
        "global_start_time": rt(0),
        "tracks": {
            "OTIO_SCHEMA": "Stack.1",
            "metadata": {},
            "name": "tracks",
            "source_range": null,
            "effects": [],
            "markers": [],
            "enabled": true,
            "children": tracks,
        },
    });
    let mut out = serde_json::to_string_pretty(&timeline).unwrap_or_default();
    out.push('\n');
    out
}

/// Tells the temporary files of one process apart.
static TMP: AtomicU64 = AtomicU64::new(0);

/// Writes a project file at `path`, the name the person chose (it replaces a file there, which the save dialog asked
/// about): written whole beside it and renamed over it, private like the recording it points at, never through a link.
pub fn save(path: &Path, text: &str) -> io::Result<()> {
    let name = path.file_name().ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "no file name"))?;
    let mut tmp_name = OsString::from(".");
    tmp_name.push(name);
    tmp_name.push(format!(".{}-{}.tmp", std::process::id(), TMP.fetch_add(1, Ordering::Relaxed)));
    let tmp = path.with_file_name(tmp_name);
    let mut f = std::fs::OpenOptions::new().write(true).create_new(true).mode(0o600).custom_flags(libc::O_NOFOLLOW).open(&tmp)?;
    if let Err(e) = f.write_all(text.as_bytes()).and_then(|_| f.sync_all()) {
        drop(f);
        let _ = std::fs::remove_file(&tmp);
        return Err(e);
    }
    std::fs::rename(&tmp, path).inspect_err(|_| {
        let _ = std::fs::remove_file(&tmp);
    })
}

/// Writes a project file next to the recording under its kind's name ([`Kind::file_name`]), or `<name> (2)`, `(3)`…
/// when that name is taken: an automatic export never replaces a file. Where it went.
pub fn write_beside(recording: &Path, kind: Kind, text: &str) -> io::Result<PathBuf> {
    let stem = recording.file_stem().map(|n| n.to_string_lossy().to_string()).unwrap_or_default();
    for n in 1..100 {
        let name = if n == 1 { kind.file_name(&stem) } else { kind.file_name(&format!("{stem} ({n})")) };
        let target = recording.with_file_name(name);
        match std::fs::OpenOptions::new().write(true).create_new(true).mode(0o600).custom_flags(libc::O_NOFOLLOW).open(&target) {
            Ok(mut f) => {
                if let Err(e) = f.write_all(text.as_bytes()).and_then(|_| f.sync_all()) {
                    drop(f);
                    let _ = std::fs::remove_file(&target);
                    return Err(e);
                }
                return Ok(target);
            }
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(e),
        }
    }
    Err(io::Error::new(io::ErrorKind::AlreadyExists, tr("Every name for the project file is taken in this folder.")))
}

/// "Automático ao terminar": the project files written next to a recording of this app when it ends.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Auto {
    #[serde(default)]
    pub on: bool,
    /// Which files, in the order of [`Kind::ALL`].
    #[serde(default)]
    pub kinds: Vec<Kind>,
    /// And the project opened in FilmCraft (when it is installed: it opens these files from its command line).
    #[serde(default)]
    pub open_in_filmcraft: bool,
}

/// Where it is kept: `$XDG_CONFIG_HOME/kalango/cast/pos-gravacao.json`, a private file.
pub fn auto_path() -> PathBuf {
    gtk::glib::user_config_dir().join("kalango").join("cast").join("pos-gravacao.json")
}

/// What was kept (off, with nothing chosen, when the file is missing, not a file of ours or not readable).
pub fn load_auto(path: &Path) -> Auto {
    let Ok(meta) = std::fs::symlink_metadata(path) else { return Auto::default() };
    if !meta.is_file() || meta.len() > 4 << 10 {
        return Auto::default();
    }
    let auto = std::fs::read_to_string(path).ok().and_then(|t| serde_json::from_str::<Auto>(&t).ok()).unwrap_or_default();
    Auto { kinds: Kind::ALL.into_iter().filter(|k| auto.kinds.contains(k)).collect(), ..auto }
}

/// Keeps it: a private file in a private folder, written whole beside it and renamed over it ([`save`]).
pub fn save_auto(path: &Path, auto: &Auto) -> io::Result<()> {
    use std::os::unix::fs::PermissionsExt;
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
        let _ = std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700));
    }
    save(path, &serde_json::to_string_pretty(auto).map_err(io::Error::other)?)
}

/// How many settings were asked to be kept, and the number of the last one written: the writes run off the GTK thread,
/// one at a time, and an older one never lands over a newer one (a switch flicked on and off quickly ends off).
static AUTO_ASKED: AtomicU64 = AtomicU64::new(0);
static AUTO_KEPT: std::sync::Mutex<u64> = std::sync::Mutex::new(0);

/// Keeps `auto` at `path` off the GTK thread; the receiver says how it went.
pub fn keep_auto(path: PathBuf, auto: Auto) -> async_channel::Receiver<Result<(), String>> {
    let n = AUTO_ASKED.fetch_add(1, Ordering::SeqCst) + 1;
    let (tx, rx) = async_channel::bounded(1);
    std::thread::spawn(move || {
        let mut kept = AUTO_KEPT.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        let r = if *kept > n { Ok(()) } else { save_auto(&path, &auto).map(|()| *kept = n).map_err(|e| e.to_string()) };
        drop(kept);
        let _ = tx.send_blocking(r);
    });
    rx
}

/// What the last automatic export said, for the page (it may not be open when a recording ends).
static LAST_AUTO: std::sync::Mutex<Option<String>> = std::sync::Mutex::new(None);

pub fn last_auto() -> Option<String> {
    LAST_AUTO.lock().unwrap_or_else(std::sync::PoisonError::into_inner).clone()
}

/// What an automatic export did: what to say, and the project file to open in FilmCraft (the OTIO one when it was
/// written, FilmCraft's most direct format, else the first).
#[derive(Debug, PartialEq)]
pub struct AutoDone {
    pub said: String,
    pub open: Option<PathBuf>,
}

/// The automatic export of one recording that ended: each chosen project file written next to it, never over a file
/// ([`write_beside`]). `None` when it is off.
pub fn run_auto(auto: &Auto, recording: &Path) -> Option<AutoDone> {
    if !auto.on || auto.kinds.is_empty() {
        return None;
    }
    let file = recording.file_name().map(|n| cast_core::text::escape_unsafe(&n.to_string_lossy())).unwrap_or_default();
    let project = match gather(recording) {
        Ok(p) => p,
        Err(why) => return Some(AutoDone { said: why, open: None }),
    };
    let mut written: Vec<(Kind, PathBuf)> = Vec::new();
    for k in &auto.kinds {
        match write_beside(recording, *k, &k.render(&project)) {
            Ok(p) => written.push((*k, p)),
            Err(e) => {
                let said = trf("Could not write the project file next to {file}: {why}", &[("file", file), ("why", e.to_string())]);
                return Some(AutoDone { said, open: None });
            }
        }
    }
    let names: Vec<String> =
        written.iter().map(|(_, p)| p.file_name().map(|n| cast_core::text::escape_unsafe(&n.to_string_lossy())).unwrap_or_default()).collect();
    let open = auto.open_in_filmcraft.then(|| written.iter().find(|(k, _)| *k == Kind::Otio).or(written.first()).map(|(_, p)| p.clone())).flatten();
    Some(AutoDone { said: trf("Written next to {file} when it ended: {files}.", &[("file", file), ("files", names.join(", "))]), open })
}

/// A recording of this app ended and its file is finished on disk: with "Automático ao terminar" on, its project files
/// are written next to it, off the GTK thread, and opened in FilmCraft if asked (and it is installed). What happened is
/// kept for the page and said on the standard error.
pub fn recording_saved(recording: PathBuf) {
    let _ = std::thread::Builder::new().name("cast-project".into()).spawn(move || {
        let done = run_auto(&load_auto(&auto_path()), &recording);
        if let Some(d) = &done {
            *LAST_AUTO.lock().unwrap_or_else(std::sync::PoisonError::into_inner) = Some(d.said.clone());
        }
        // the page shows the recording, and what was written beside it
        gtk::glib::idle_add_once(crate::after_recording::recording_saved);
        let Some(done) = done else { return };
        eprintln!("{}", cast_core::text::humane(&done.said));
        if let Some(file) = done.open.filter(|_| crate::after_recording::installed("filmcraft")) {
            // the person's own program; this thread waits for it (no zombie left when it closes)
            if let Ok(mut c) = cast_core::fork::spawn(std::process::Command::new("filmcraft").arg(file)) {
                let _ = c.wait();
            }
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::{HashMap, HashSet};

    /// A path with what names really have: pt-BR accents, the recorder's " · ", the XML and URL special characters.
    const DIR: &str = "/home/pessoa/Vídeos/Aulas & <provas> #1";
    const STEM: &str = "Gravação · aula \"1\" 100% ç?";

    fn media(path: &str, video: bool, sounds: &[&str], frames: u64) -> Media {
        Media {
            path: PathBuf::from(path),
            video: video.then_some((1366, 768)),
            sounds: sounds.iter().map(|s| Sound { name: s.to_string(), channels: 2 }).collect(),
            mix: false,
            frames,
        }
    }

    /// Labels that break naive writers: quotes, the five XML characters, a new line, a control character, an emoji.
    fn labels(n: usize) -> Vec<String> {
        let odd = ["Intro", "\"aspas\" & <tags> 'x'", "linha\nnova\tcom tab", "sino\u{7}", "emoji 🎬", "Capítulo · ação"];
        (0..n).map(|k| if k < odd.len() { odd[k].to_string() } else { format!("Marcador {k}") }).collect()
    }

    /// A recording of `frames` at 30 fps from before the mix, with two sounds, each in a file of its own (its ISO file
    /// with `iso`, a little longer than the picture; a copy otherwise), both played, `n` markers spread over it.
    fn project(n: usize, iso: bool, video: bool, frames: u64) -> Project {
        let main_path = format!("{DIR}/{STEM}.mp4");
        let names = ["Área de trabalho", "Microfone"];
        let main = media(&main_path, video, &names, frames);
        let sounds = names
            .iter()
            .enumerate()
            .map(|(k, s)| {
                let (path, frames) = match iso {
                    true => (format!("{DIR}/{STEM} · ISO {}.mp4", s.to_lowercase()), frames + 3),
                    false => (track_file(Path::new(&main_path), k, s).to_string_lossy().to_string(), frames),
                };
                Track { name: s.to_string(), media: media(&path, false, &[s], frames), on: true }
            })
            .collect();
        let markers = labels(n).into_iter().enumerate().map(|(k, l)| ((k as u64 * 7) % frames, l)).collect::<Vec<_>>();
        let mut markers = markers;
        markers.sort_by_key(|(f, _)| *f);
        Project { name: STEM.into(), fps: 30, main, sounds, markers, pictures: Vec::new() }
    }

    /// The same, a scene's recording with each of its sources alone in a file of its own (a little longer than the
    /// picture; one of another size), off.
    fn with_pictures(mut p: Project) -> Project {
        let frames = p.main.frames;
        p.pictures = ["câmera 1", "tela DP-1 & <2>"]
            .iter()
            .enumerate()
            .map(|(k, n)| {
                let mut m = media(&format!("{DIR}/{STEM} · ISO {n}.mp4"), true, &[], frames + 2);
                if k == 0 {
                    m.video = Some((1280, 720));
                }
                Track { name: n.to_string(), media: m, on: false }
            })
            .collect();
        p
    }

    /// The same, recorded since the mix: its first sound the mix of the others (copied, played), the others off.
    fn project_with_mix(n: usize, iso: bool, video: bool, frames: u64) -> Project {
        let mut p = project(n, iso, video, frames);
        p.main.sounds.insert(0, Sound { name: "Mistura".into(), channels: 2 });
        p.main.mix = true;
        p.sounds.iter_mut().for_each(|t| t.on = false);
        let mix = track_file(&p.main.path, 0, "Mistura");
        p.sounds.insert(0, Track { name: "Mistura".into(), media: media(&mix.to_string_lossy(), false, &["Mistura"], frames), on: true });
        p
    }

    /// A file of one sound alone (an ISO file chosen in the list): that sound, from that very file, played.
    fn sound_alone(n: usize, frames: u64) -> Project {
        let mut p = project(n, false, false, frames);
        p.main.sounds.truncate(1);
        p.sounds = vec![Track { name: p.main.sounds[0].name.clone(), media: p.main.clone(), on: true }];
        p
    }

    /// The names of the sounds an editor plays when it opens `text` (a file of `kind`): every clip of sound not turned
    /// off, by its name (each sound's file holds that sound alone; the recording's own sound plays with its picture
    /// unless it is left out).
    fn plays(kind: Kind, text: &str) -> Vec<String> {
        match kind {
            Kind::Resolve | Kind::FinalCut => {
                let doc = parse(text);
                let spine = doc.descendants().find(|n| n.has_tag_name("spine")).unwrap();
                let lead = spine.children().find(|n| n.is_element()).unwrap();
                let on = |n: roxmltree::Node| n.attribute("enabled") != Some("0");
                let mut out = Vec::new();
                let lead_sound = !lead.has_attribute("format") && on(lead);
                if lead_sound || (lead.has_attribute("format") && lead.attribute("srcEnable") != Some("video")) {
                    out.push(attr(lead, "name").to_string());
                }
                out.extend(lead.children().filter(|n| n.has_tag_name("asset-clip") && on(*n)).map(|n| attr(n, "name").to_string()));
                out
            }
            Kind::Premiere => {
                let doc = parse(text);
                let audio = doc.descendants().find(|n| n.has_tag_name("audio") && n.children().any(|c| c.has_tag_name("track"))).unwrap();
                audio
                    .descendants()
                    .filter(|n| n.has_tag_name("clipitem") && text_of(*n, "enabled") == "TRUE")
                    .map(|n| text_of(n, "name").to_string())
                    .collect()
            }
            Kind::Otio => {
                let v: Value = serde_json::from_str(text).unwrap();
                v["tracks"]["children"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .filter(|t| t["kind"] == "Audio" && t["enabled"] == true)
                    .flat_map(|t| {
                        t["children"].as_array().unwrap().iter().filter(|c| c["enabled"] == true).map(|c| c["name"].as_str().unwrap().to_string())
                    })
                    .collect()
            }
        }
    }

    /// The names of the pictures an editor shows when it opens `text` (a file of `kind`): every clip of a picture not
    /// turned off.
    fn shows(kind: Kind, text: &str) -> Vec<String> {
        match kind {
            Kind::Resolve | Kind::FinalCut => {
                let doc = parse(text);
                let spine = doc.descendants().find(|n| n.has_tag_name("spine")).unwrap();
                let lead = spine.children().find(|n| n.is_element()).unwrap();
                let on = |n: &roxmltree::Node| n.attribute("enabled") != Some("0") && n.has_attribute("format");
                std::iter::once(lead)
                    .chain(lead.children().filter(|n| n.has_tag_name("asset-clip")))
                    .filter(on)
                    .map(|n| attr(n, "name").to_string())
                    .collect()
            }
            Kind::Premiere => {
                let doc = parse(text);
                // (no picture track: nothing shows)
                let Some(video) = doc.descendants().find(|n| n.has_tag_name("video") && n.children().any(|c| c.has_tag_name("track"))) else {
                    return Vec::new();
                };
                video
                    .descendants()
                    .filter(|n| n.has_tag_name("clipitem") && text_of(*n, "enabled") == "TRUE")
                    .map(|n| text_of(n, "name").to_string())
                    .collect()
            }
            Kind::Otio => {
                let v: Value = serde_json::from_str(text).unwrap();
                v["tracks"]["children"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .filter(|t| t["kind"] == "Video" && t["enabled"] == true)
                    .flat_map(|t| {
                        t["children"].as_array().unwrap().iter().filter(|c| c["enabled"] == true).map(|c| c["name"].as_str().unwrap().to_string())
                    })
                    .collect()
            }
        }
    }

    fn text_of<'a>(n: roxmltree::Node<'a, '_>, k: &str) -> &'a str {
        text(n, k)
    }

    /// What a label reads as once an XML parser has read it back (what XML cannot carry became U+FFFD).
    fn as_xml_reads(s: &str) -> String {
        s.chars().map(|c| if (c as u32) < 0x20 && !matches!(c, '\t' | '\n' | '\r') { '\u{fffd}' } else { c }).collect()
    }

    /// The path a `file://` URL names, its percent-encoding undone (bytes: a path need not be UTF-8).
    fn url_path(url: &str, prefix: &str) -> Vec<u8> {
        let rest = url.strip_prefix(prefix).unwrap_or_else(|| panic!("{url} does not start with {prefix}"));
        assert!(rest.starts_with('/'), "{url}: an absolute path");
        let b = rest.as_bytes();
        let mut out = Vec::new();
        let mut i = 0;
        while i < b.len() {
            assert!(b[i].is_ascii_alphanumeric() || b"-._~/%".contains(&b[i]), "{url}: {} must be encoded", b[i] as char);
            if b[i] == b'%' {
                out.push(u8::from_str_radix(std::str::from_utf8(&b[i + 1..i + 3]).unwrap(), 16).unwrap());
                i += 3;
            } else {
                out.push(b[i]);
                i += 1;
            }
        }
        out
    }

    fn parse(xml: &str) -> roxmltree::Document<'_> {
        let opt = roxmltree::ParsingOptions { allow_dtd: true, ..Default::default() };
        roxmltree::Document::parse_with_options(xml, opt).unwrap_or_else(|e| panic!("not well-formed: {e}"))
    }

    /// An FCPXML time ("N/Ds", "0s") in frames of `fps`, asserting it is on the frame grid.
    fn grid(t: &str, fps: u32) -> u64 {
        if t == "0s" {
            return 0;
        }
        let (n, d) = t.strip_suffix('s').and_then(|t| t.split_once('/')).unwrap_or_else(|| panic!("{t}: not a rational time"));
        let (n, d): (u64, u64) = (n.parse().unwrap(), d.parse().unwrap());
        assert!(d > 0 && (n * fps as u64).is_multiple_of(d), "{t} is not on the {fps} fps grid");
        n * fps as u64 / d
    }

    fn attr<'a>(n: roxmltree::Node<'a, '_>, k: &str) -> &'a str {
        n.attribute(k).unwrap_or_else(|| panic!("<{}> has no {k}", n.tag_name().name()))
    }

    fn child<'a, 'i>(n: roxmltree::Node<'a, 'i>, k: &str) -> roxmltree::Node<'a, 'i> {
        n.children().find(|c| c.has_tag_name(k)).unwrap_or_else(|| panic!("<{}> has no <{k}>", n.tag_name().name()))
    }

    fn text<'a>(n: roxmltree::Node<'a, '_>, k: &str) -> &'a str {
        child(n, k).text().unwrap_or("")
    }

    /// The FCPXML's structure, its references and its times, against the project it was made of.
    fn check_fcpxml(xml: &str, p: &Project, chapters: bool) {
        let doc = parse(xml);
        let root = doc.root_element();
        assert_eq!((root.tag_name().name(), attr(root, "version")), ("fcpxml", "1.9"));
        let ids: Vec<&str> = doc.descendants().filter_map(|n| n.attribute("id")).collect();
        assert_eq!(ids.len(), ids.iter().collect::<HashSet<_>>().len(), "ids are unique: {ids:?}");
        for n in doc.descendants() {
            for k in ["ref", "format"] {
                if let Some(r) = n.attribute(k) {
                    assert!(ids.contains(&r), "{k}=\"{r}\" names no resource");
                }
            }
        }
        let resources = child(root, "resources");
        let format = child(resources, "format");
        assert_eq!(grid(attr(format, "frameDuration"), p.fps), 1);
        let (w, h) = p.main.video.unwrap_or(FALLBACK_SIZE);
        assert_eq!((attr(format, "width"), attr(format, "height")), (w.to_string().as_str(), h.to_string().as_str()));
        let assets: Vec<_> = resources.children().filter(|n| n.has_tag_name("asset")).collect();
        let files = p.files();
        assert_eq!(assets.len(), files.len());
        let asset_of = |id: &str| -> &Media {
            let a = assets.iter().position(|a| attr(*a, "id") == id).unwrap_or_else(|| panic!("{id}: no asset"));
            files[a]
        };
        for (a, m) in assets.iter().zip(&files) {
            assert_eq!(url_path(attr(child(*a, "media-rep"), "src"), "file://"), m.path.as_os_str().as_bytes());
            assert_eq!(attr(child(*a, "media-rep"), "kind"), "original-media");
            assert_eq!(grid(attr(*a, "duration"), p.fps), m.frames);
            assert_eq!(a.attribute("hasVideo") == Some("1"), m.video.is_some());
            assert_eq!(a.attribute("hasAudio") == Some("1"), !m.sounds.is_empty());
            assert_eq!(attr(*a, "name"), m.name());
        }
        let library = child(root, "library");
        let sequence = child(child(child(library, "event"), "project"), "sequence");
        assert_eq!(attr(child(child(library, "event"), "project"), "name"), p.name);
        assert_eq!(grid(attr(sequence, "duration"), p.fps), p.main.frames);
        let spine = child(sequence, "spine");
        let clips: Vec<_> = spine.children().filter(|n| n.is_element()).collect();
        assert_eq!(clips.len(), 1, "one clip: the engine records no scene switches");
        let clip = clips[0];
        let video = p.main.video.is_some();
        // the storyline: the picture, or the first sound without one; the sounds below it
        let (lead, below) = if video || p.sounds.is_empty() { (&p.main, &p.sounds[..]) } else { (&p.sounds[0].media, &p.sounds[1..]) };
        assert_eq!((clip.tag_name().name(), attr(clip, "offset")), ("asset-clip", "0s"));
        assert_eq!(asset_of(attr(clip, "ref")).path, lead.path);
        assert_eq!(grid(attr(clip, "duration"), p.fps), p.played(lead));
        assert_eq!(grid(attr(clip, "start"), p.fps), 0);
        assert_eq!(clip.attribute("srcEnable") == Some("video"), video && !p.sounds.is_empty(), "the recording's own sound left out");
        let inside: Vec<_> = clip.children().filter(|n| n.is_element()).collect();
        let first_marker = inside.iter().position(|n| n.tag_name().name().ends_with("marker")).unwrap_or(inside.len());
        assert!(inside[first_marker..].iter().all(|n| n.tag_name().name().ends_with("marker")), "connected clips before markers");
        // the sounds below it, then each source's picture above it
        let (connected, above) = inside[..first_marker].split_at(below.len());
        assert_eq!(above.len(), p.pictures.len());
        for (k, (c, s)) in above.iter().zip(&p.pictures).enumerate() {
            assert_eq!((c.tag_name().name(), attr(*c, "lane")), ("asset-clip", (k + 1).to_string().as_str()));
            let m = asset_of(attr(*c, "ref"));
            assert_eq!((&m.path, attr(*c, "name")), (&s.media.path, s.name.as_str()), "its own file");
            assert_eq!((grid(attr(*c, "offset"), p.fps), grid(attr(*c, "duration"), p.fps)), (0, p.played(&s.media)));
            let format = doc.descendants().find(|n| n.has_tag_name("format") && n.attribute("id") == c.attribute("format")).unwrap();
            let size = s.media.video.unwrap();
            assert_eq!((attr(format, "width"), attr(format, "height")), (size.0.to_string().as_str(), size.1.to_string().as_str()), "its own size");
            assert_eq!(c.attribute("enabled"), Some("0"), "{}: off, the recording's picture shows", s.name);
        }
        assert_eq!(connected.len(), below.len());
        for (k, (c, s)) in connected.iter().zip(below).enumerate() {
            assert_eq!(c.tag_name().name(), "asset-clip");
            assert_eq!(attr(*c, "lane"), format!("-{}", k + 1));
            assert_eq!(asset_of(attr(*c, "ref")).path, s.media.path, "its own file");
            assert_eq!(attr(*c, "name"), s.name);
            assert_eq!(grid(attr(*c, "offset"), p.fps), 0, "aligned with the recording's start");
            assert_eq!(grid(attr(*c, "duration"), p.fps), p.played(&s.media));
            assert_eq!(c.attribute("enabled") == Some("0"), !s.on, "{}: on as it plays", s.name);
        }
        let marks = &inside[first_marker..];
        assert_eq!(marks.len(), p.markers.len());
        for (n, (frame, label)) in marks.iter().zip(&p.markers) {
            assert_eq!(n.tag_name().name(), if chapters { "chapter-marker" } else { "marker" });
            assert_eq!(grid(attr(*n, "start"), p.fps), *frame);
            assert!(*frame < p.main.frames, "a marker inside the clip");
            assert_eq!(grid(attr(*n, "duration"), p.fps), 1);
            assert_eq!(attr(*n, "value"), as_xml_reads(label), "the label as it was (attribute white space kept)");
        }
    }

    /// The xmeml's structure, its references and its frame counts, against the project it was made of.
    fn check_xmeml(xml: &str, p: &Project) {
        let doc = parse(xml);
        let root = doc.root_element();
        assert_eq!((root.tag_name().name(), attr(root, "version")), ("xmeml", "4"));
        let seq = child(root, "sequence");
        assert_eq!(text(seq, "name"), p.name);
        assert_eq!(text(seq, "duration"), p.main.frames.to_string());
        for rate in doc.descendants().filter(|n| n.has_tag_name("rate")) {
            assert_eq!((text(rate, "timebase"), text(rate, "ntsc")), (p.fps.to_string().as_str(), "FALSE"));
        }
        let items: Vec<_> = doc.descendants().filter(|n| n.has_tag_name("clipitem")).collect();
        let ids: Vec<&str> = items.iter().map(|n| attr(*n, "id")).collect();
        assert_eq!(ids.len(), ids.iter().collect::<HashSet<_>>().len(), "clip ids unique");
        // a file is described once, at its first use, and only named afterwards
        let mut described: HashMap<&str, roxmltree::Node> = HashMap::new();
        for it in &items {
            let f = child(*it, "file");
            let id = attr(f, "id");
            let full = f.children().any(|c| c.has_tag_name("pathurl"));
            assert_eq!(full, !described.contains_key(id), "file {id}: described at its first use only");
            if full {
                described.insert(id, f);
            }
            for link in it.children().filter(|n| n.has_tag_name("link")) {
                assert!(ids.contains(&text(link, "linkclipref")), "a link to a clip that is there");
            }
            let [start, end, inp, out] = ["start", "end", "in", "out"].map(|k| text(*it, k).parse::<u64>().unwrap());
            let duration: u64 = text(*it, "duration").parse().unwrap();
            assert!(end - start == out - inp && out <= duration && start == 0, "{start} {end} {inp} {out} {duration}");
        }
        let files = p.files();
        // the recording's picture and each sound's file
        assert_eq!(described.len(), files.len());
        for f in described.values() {
            let path = url_path(text(*f, "pathurl"), "file://localhost");
            let m = files.iter().find(|m| m.path.as_os_str().as_bytes() == path).expect("the file of one of the project's media");
            assert_eq!(text(*f, "duration"), m.frames.to_string());
            assert_eq!(text(*f, "name"), m.file_name());
            let media = child(*f, "media");
            assert_eq!(media.children().filter(|n| n.has_tag_name("audio")).count(), m.sounds.len());
            assert_eq!(media.children().any(|n| n.has_tag_name("video")), m.video.is_some());
        }
        let seq_media = child(seq, "media");
        let video_tracks: Vec<_> = child(seq_media, "video").children().filter(|n| n.has_tag_name("track")).collect();
        assert_eq!(video_tracks.len(), usize::from(p.main.video.is_some()) + p.pictures.len());
        // above the recording's picture, each source's alone from its own file, off
        for (t, s) in video_tracks.iter().skip(usize::from(p.main.video.is_some())).zip(&p.pictures) {
            let it = t.children().find(|n| n.has_tag_name("clipitem")).unwrap();
            assert_eq!((text(it, "name"), text(it, "enabled")), (s.name.as_str(), "FALSE"));
            let id = attr(child(it, "file"), "id");
            assert_eq!(url_path(text(described[id], "pathurl"), "file://localhost"), s.media.path.as_os_str().as_bytes());
        }
        let audio = child(seq_media, "audio");
        let audio_items: Vec<_> = audio.descendants().filter(|n| n.has_tag_name("clipitem")).collect();
        let sources: Vec<String> = audio_items.iter().map(|n| text(child(*n, "sourcetrack"), "trackindex").to_string()).collect();
        assert_eq!(sources, vec!["1".to_string(); p.sounds.len()], "each sound's file, its one sound");
        let paths: Vec<Vec<u8>> = audio_items
            .iter()
            .map(|n| {
                let id = attr(child(*n, "file"), "id");
                url_path(text(described[id], "pathurl"), "file://localhost")
            })
            .collect();
        let want: Vec<Vec<u8>> = p.sounds.iter().map(|s| s.media.path.as_os_str().as_bytes().to_vec()).collect();
        assert_eq!(paths, want, "each sound from its own file");
        // what plays: the mix alone, or each source of a recording from before the mix
        let on: Vec<bool> = audio_items.iter().map(|n| text(*n, "enabled") == "TRUE").collect();
        assert_eq!(on, p.sounds.iter().map(|s| s.on).collect::<Vec<_>>(), "never a sound twice");
        let pictures: Vec<&str> = p.pictures.iter().map(|t| t.name.as_str()).collect();
        assert!(
            items.iter().filter(|n| !audio_items.contains(n) && !pictures.contains(&text(**n, "name"))).all(|n| text(*n, "enabled") == "TRUE"),
            "the picture plays"
        );
        let marked: Vec<_> = items.iter().filter(|n| n.children().any(|c| c.has_tag_name("marker"))).collect();
        assert!(marked.len() <= 1);
        let marks: Vec<_> = marked.iter().flat_map(|n| n.children().filter(|c| c.has_tag_name("marker"))).collect();
        assert_eq!(marks.len(), p.markers.len());
        for (n, (frame, label)) in marks.iter().zip(&p.markers) {
            assert_eq!(text(*n, "in"), frame.to_string());
            assert_eq!(text(*n, "out"), "-1");
            assert_eq!(text(*n, "name"), as_xml_reads(label));
        }
    }

    /// Every OTIO object: its schema is one OTIO knows, with the fields it has.
    fn check_otio_object(v: &Value, fps: u32, schemas: &mut Vec<String>) {
        match v {
            Value::Object(o) => {
                if let Some(s) = o.get("OTIO_SCHEMA").and_then(Value::as_str) {
                    schemas.push(s.to_string());
                    let fields: &[&str] = match s {
                        "Timeline.1" => &["metadata", "name", "global_start_time", "tracks"],
                        "Stack.1" | "Track.1" => &["metadata", "name", "source_range", "effects", "markers", "enabled", "children"],
                        "Clip.2" => {
                            &["metadata", "name", "source_range", "effects", "markers", "enabled", "media_references", "active_media_reference_key"]
                        }
                        "ExternalReference.1" => &["metadata", "name", "available_range", "target_url"],
                        "Marker.2" => &["metadata", "name", "color", "marked_range", "comment"],
                        "RationalTime.1" => &["rate", "value"],
                        "TimeRange.1" => &["start_time", "duration"],
                        other => panic!("{other}: not a schema of ours"),
                    };
                    for f in fields {
                        assert!(o.contains_key(*f), "{s} without {f}");
                    }
                    if s == "RationalTime.1" {
                        assert_eq!(o["rate"].as_f64(), Some(fps as f64), "every time at the project's rate");
                        let value = o["value"].as_f64().unwrap();
                        assert!(value >= 0.0 && value.fract() == 0.0, "on the frame grid: {value}");
                    }
                    if s == "Track.1" {
                        assert!(matches!(o["kind"].as_str(), Some("Video" | "Audio")));
                    }
                }
                o.values().for_each(|v| check_otio_object(v, fps, schemas));
            }
            Value::Array(a) => a.iter().for_each(|v| check_otio_object(v, fps, schemas)),
            _ => {}
        }
    }

    fn frames_of(range: &Value) -> (u64, u64) {
        (range["start_time"]["value"].as_f64().unwrap() as u64, range["duration"]["value"].as_f64().unwrap() as u64)
    }

    /// The OTIO's schemas, times, media and markers, against the project it was made of.
    fn check_otio(text: &str, p: &Project) {
        let v: Value = serde_json::from_str(text).unwrap();
        let mut schemas = Vec::new();
        check_otio_object(&v, p.fps, &mut schemas);
        assert_eq!(v["OTIO_SCHEMA"], "Timeline.1");
        assert_eq!(v["name"], p.name.as_str());
        assert_eq!(v["tracks"]["OTIO_SCHEMA"], "Stack.1");
        let tracks = v["tracks"]["children"].as_array().unwrap();
        let kinds: Vec<&str> = tracks.iter().map(|t| t["kind"].as_str().unwrap()).collect();
        let mut want = vec!["Video"; usize::from(p.main.video.is_some()) + p.pictures.len()];
        want.extend(vec!["Audio"; p.sounds.len()]);
        assert_eq!(kinds, want);
        let alone: Vec<&Value> = tracks.iter().filter(|t| t["kind"] == "Video").skip(usize::from(p.main.video.is_some())).collect();
        for (k, (t, s)) in alone.iter().zip(&p.pictures).enumerate() {
            assert_eq!(t["name"], format!("V{} · {}", k + 2, s.name).as_str());
            assert_eq!(t["enabled"], false, "{}: off, the recording's picture shows", s.name);
        }
        let audio: Vec<&Value> = tracks.iter().filter(|t| t["kind"] == "Audio").collect();
        let names: Vec<&str> = audio.iter().map(|t| t["name"].as_str().unwrap()).collect();
        let sounds: Vec<String> = p.sounds.iter().enumerate().map(|(k, s)| format!("A{} · {}", k + 1, s.name)).collect();
        assert_eq!(names, sounds, "each sound on a track of its own, named after it");
        let on: Vec<bool> = audio.iter().map(|t| t["enabled"] == true).collect();
        assert_eq!(on, p.sounds.iter().map(|s| s.on).collect::<Vec<_>>(), "never a sound twice");
        let clips: Vec<&Value> = tracks.iter().flat_map(|t| t["children"].as_array().unwrap()).collect();
        assert!(clips.iter().all(|c| c["OTIO_SCHEMA"] == "Clip.2"));
        let medias: Vec<&Media> =
            p.main.video.iter().map(|_| &p.main).chain(p.pictures.iter().map(|s| &s.media)).chain(p.sounds.iter().map(|s| &s.media)).collect();
        assert_eq!(clips.len(), medias.len());
        for (c, m) in clips.iter().zip(medias) {
            let key = c["active_media_reference_key"].as_str().unwrap();
            let r = &c["media_references"][key];
            assert_eq!(r["OTIO_SCHEMA"], "ExternalReference.1");
            assert_eq!(url_path(r["target_url"].as_str().unwrap(), "file://"), m.path.as_os_str().as_bytes());
            assert_eq!(frames_of(&c["source_range"]), (0, p.played(m)));
            assert_eq!(frames_of(&r["available_range"]), (0, m.frames));
        }
        let marked: Vec<&&Value> = clips.iter().filter(|c| !c["markers"].as_array().unwrap().is_empty()).collect();
        assert!(marked.len() <= 1, "the markers once, on the recording's clip");
        let marks: Vec<&Value> = marked.iter().flat_map(|c| c["markers"].as_array().unwrap()).collect();
        assert_eq!(marks.len(), p.markers.len());
        for (m, (frame, label)) in marks.iter().zip(&p.markers) {
            assert_eq!(m["OTIO_SCHEMA"], "Marker.2");
            assert_eq!(frames_of(&m["marked_range"]), (*frame, 1));
            assert_eq!(m["name"], label.as_str());
        }
        assert_eq!(schemas.iter().filter(|s| *s == "Marker.2").count(), p.markers.len());
    }

    fn check_all(p: &Project) {
        check_fcpxml(&fcpxml(p, false), p, false);
        check_fcpxml(&fcpxml(p, true), p, true);
        check_xmeml(&xmeml(p), p);
        check_otio(&otio(p), p);
        // every editor plays what the project says, each sound once
        let want: Vec<String> = p.sounds.iter().filter(|s| s.on).map(|s| s.name.clone()).collect();
        // and shows the recording's picture alone (each source's picture is in it)
        let picture: Vec<String> = p.main.video.iter().map(|_| p.main.name()).collect();
        for k in Kind::ALL {
            assert_eq!(plays(k, &k.render(p)), want, "{k:?}: what plays as it opens");
            assert_eq!(shows(k, &k.render(p)), picture, "{k:?}: what shows as it opens");
        }
    }

    /// Every kind of file, for recordings with and without ISO files, picture, markers: well-formed, every reference
    /// resolving, every time on the frame grid and inside its clip, the names and labels as they were.
    #[test]
    fn every_project_file_reads_back_as_the_recording() {
        for iso in [false, true] {
            for n in [0, 1, 6, 40] {
                check_all(&project(n, iso, true, 9000));
                check_all(&project_with_mix(n, iso, true, 9000));
                // a scene's, with each source alone
                check_all(&with_pictures(project_with_mix(n, iso, true, 9000)));
            }
        }
        check_all(&with_pictures(project(1, false, true, 1)));
        check_all(&project_with_mix(2, false, false, 300));
        check_all(&project(2, true, false, 300));
        // a sound file alone (an ISO file chosen in the list): no picture, the markers on its sound
        check_all(&sound_alone(3, 300));
        // one frame
        check_all(&project(1, false, true, 1));
    }

    /// The case the editors meet most: marks every few seconds of a two-hour class, and the largest the engine keeps.
    #[test]
    fn long_recordings_and_many_markers() {
        // 48 hours at 60 fps: the times stay exact integers (frames), well inside what each format carries
        let mut p = project(cast_core::markers::MAX_MARKERS, true, true, 48 * 3600 * 60);
        p.fps = 60;
        p.markers = (0..cast_core::markers::MAX_MARKERS as u64).map(|k| (k * 10_368, format!("m{k}"))).collect();
        let t = std::time::Instant::now();
        check_all(&p);
        let x = fcpxml(&p, false);
        assert!(x.contains(&format!("duration=\"{}/60s\"", 48 * 3600 * 60)));
        let o = otio(&p);
        assert!(o.contains("10357632.0"), "the last marker's frame, exactly");
        // writing 10 000 markers (beyond the engine's limit) stays far under a frame of the UI's time budget per kB
        p.markers = (0..10_000u64).map(|k| (k * 1000, format!("m{k}"))).collect();
        let t2 = std::time::Instant::now();
        for k in Kind::ALL {
            assert!(!k.render(&p).is_empty());
        }
        eprintln!("1000 markers checked in {:?}; 4 files with 10 000 markers written in {:?}", t.elapsed(), t2.elapsed());
        assert!(t2.elapsed() < std::time::Duration::from_secs(2));
    }

    #[test]
    fn the_rate_is_the_nearest_common_one() {
        // the usual frame interval, as the reader rounds it (24 fps: 41,7 ms), whatever the average
        for (ms, fps) in [(33, 30), (34, 30), (35, 30), (16, 60), (17, 60), (20, 50), (40, 25), (41, 24), (42, 24)] {
            assert_eq!(nominal_fps(Some(ms), 148, 5.889), fps, "{ms} ms");
        }
        // the lab's recording: 148 frames in 5,889 s (25,1 a second) of a 30 Hz source, the first frame held 0,8 s
        assert_eq!(nominal_fps(Some(33), 148, 5.889), 30);
        assert_eq!(nominal_fps(None, 148, 5.889), 25, "the average alone would say 25");
        // no interval counted: the average, snapped (a screen capture's drifts: 29,4 and 58,7 are 30 and 60)
        assert_eq!(nominal_fps(None, 1800, 60.0), 30);
        assert_eq!(nominal_fps(None, 1764, 60.0), 30);
        assert_eq!(nominal_fps(None, 3522, 60.0), 60);
        assert_eq!(nominal_fps(None, 24 * 60, 60.0), 24);
        assert_eq!(nominal_fps(None, 25 * 60, 60.0), 25);
        assert_eq!(nominal_fps(None, 50 * 60, 60.0), 50);
        // above every rate: the highest; a mostly still screen or nothing at all: the engine's default
        assert_eq!(nominal_fps(Some(1), 0, 0.0), 60);
        assert_eq!(nominal_fps(None, 200 * 60, 60.0), 60);
        assert_eq!(nominal_fps(Some(2000), 30, 60.0), FALLBACK_RATE);
        assert_eq!(nominal_fps(None, 30, 60.0), FALLBACK_RATE);
        assert_eq!(nominal_fps(Some(0), 0, 0.0), FALLBACK_RATE);
        assert_eq!(nominal_fps(None, 10, 0.0), FALLBACK_RATE);
        assert_eq!(nominal_fps(None, 10, f64::NAN), FALLBACK_RATE);
    }

    #[test]
    fn markers_land_on_the_frame_grid_inside_the_clip() {
        assert_eq!(frames_in(3.0, 30), 90);
        assert_eq!(frames_in(2.99999999, 30), 90, "a float's error is not a frame less");
        assert_eq!(frames_in(3.03, 30), 90, "never more than the file holds");
        assert_eq!(frames_in(-1.0, 30), 0);
        assert_eq!(frames_in(f64::INFINITY, 30), 0);
        let m = |at_s: f64, label: &str| Marker { at_s, label: label.into() };
        let placed = place_markers(&[m(1.0, "b"), m(0.0, ""), m(0.049, "round down"), m(0.051, "round up"), m(99.0, "after the end")], 30, 90);
        assert_eq!(
            placed,
            [(0, "00:00:00".to_string()), (1, "round down".into()), (2, "round up".into()), (30, "b".into()), (89, "after the end".into())]
        );
        assert!(place_markers(&[m(f64::NAN, "x"), m(-1.0, "y")], 30, 90).is_empty());
        assert_eq!(place_markers(&[m(5.0, "x")], 30, 0), [(0, "x".to_string())]);
    }

    #[test]
    fn urls_and_xml_text_carry_any_name() {
        use std::os::unix::ffi::OsStringExt;
        let p = PathBuf::from(OsString::from_vec(b"/v/Grava\xc3\xa7\xc3\xa3o \xc2\xb7 ISO microfone #1?%&\xff.mp4".to_vec()));
        assert_eq!(file_url(&p, false), "file:///v/Grava%C3%A7%C3%A3o%20%C2%B7%20ISO%20microfone%20%231%3F%25%26%FF.mp4");
        assert_eq!(url_path(&file_url(&p, true), "file://localhost"), p.as_os_str().as_bytes());
        assert_eq!(xml_text("a&b<c>\"d\"'e'\n\t\u{1}\u{fffe}é"), "a&amp;b&lt;c&gt;&quot;d&quot;&apos;e&apos;&#10;&#9;\u{fffd}\u{fffd}é");
        // a file whose name is not UTF-8 still makes a well-formed project pointing at it
        let mut pr = project(2, false, true, 100);
        pr.main.path = p.clone();
        pr.name = pr.main.name();
        check_all(&pr);
    }

    /// Every file passes xmllint's well-formedness check (libxml2, another parser than the tests'), when it is here.
    #[test]
    fn xmllint_reads_every_xml_file() {
        let Some(lint) = std::env::var_os("PATH").and_then(|p| std::env::split_paths(&p).map(|d| d.join("xmllint")).find(|f| f.is_file())) else {
            eprintln!("skipped: xmllint is not installed (libxml2-utils); the tests' own parser checked the files");
            return;
        };
        let d = cast_core::testing::path("export-xmllint");
        std::fs::create_dir_all(&d).unwrap();
        for (k, p) in [project(6, true, true, 9000), project(0, false, true, 30), project(3, false, false, 90)].iter().enumerate() {
            for kind in [Kind::Resolve, Kind::FinalCut, Kind::Premiere] {
                let f = d.join(format!("{k}-{}", kind.file_name(STEM)));
                std::fs::write(&f, kind.render(p)).unwrap();
                let out = std::process::Command::new(&lint).arg("--noout").arg(&f).output().unwrap();
                assert!(out.status.success() && out.stderr.is_empty(), "{}: {}", f.display(), String::from_utf8_lossy(&out.stderr));
            }
        }
    }

    // a recording as the engine writes it (cast-mux's writer), with its sounds and their ISO files
    const PARAMS: &[u8] =
        &[0, 0, 0, 1, 0x67, 0x64, 0x00, 0x28, 0xac, 0xd9, 0x40, 0x78, 0x02, 0x27, 0xe5, 0x84, 0, 0, 0, 1, 0x68, 0xeb, 0xe3, 0xcb, 0x22, 0xc0];

    fn record(path: &Path, video: Option<u32>, sounds: &[&str], secs: u64) {
        let config = cast_mux::Config {
            video: video.map(|_| cast_mux::VideoTrack {
                codec: cast_core::VideoCodec::H264,
                width: 1280,
                height: 720,
                config: cast_mux::avc::avcc(PARAMS).unwrap(),
            }),
            audio: sounds
                .iter()
                .map(|s| cast_mux::AudioTrack { channels: 2, pre_skip: 312, input_sample_rate: 48_000, name: s.to_string() })
                .collect(),
            fragment_ns: 1_000_000_000,
            sync: false,
        };
        let mut w = cast_mux::Writer::create(path, &config, false).unwrap();
        let mut sample = Vec::new();
        let (mut audio_at, end) = (0u64, secs * 1_000_000_000);
        let mut sound_until = |w: &mut cast_mux::Writer, until: u64| {
            while audio_at < until {
                for a in 0..sounds.len() {
                    w.write_audio(a, &[0xfc, 0xff, 0xfe, 1], audio_at, 960).unwrap();
                }
                audio_at += 20_000_000;
            }
        };
        let fps = video.unwrap_or(1) as u64;
        for i in 0..video.map_or(0, |_| secs * fps) {
            let pts = i * 1_000_000_000 / fps;
            let key = i % fps == 0;
            cast_mux::avc::annexb_to_sample(cast_core::VideoCodec::H264, &[0, 0, 0, 1, if key { 0x65 } else { 0x41 }, 1, 2, 3], &mut sample);
            w.write_video(&sample, pts, key).unwrap();
            sound_until(&mut w, pts + 1);
        }
        sound_until(&mut w, end);
        // (a file with nothing in it may be refused at the end: the tests of it look at what is left)
        let finished = w.finish();
        assert!(secs == 0 || finished.is_ok());
    }

    fn folder(name: &str) -> PathBuf {
        let d = cast_core::testing::path(&format!("export-{name}"));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    fn mark(path: &Path, at: &[(f64, &str)]) {
        use std::os::unix::fs::MetadataExt;
        let ino = std::fs::metadata(path).unwrap().ino();
        cast_core::markers::write(path, ino, &at.iter().map(|(t, l)| Marker { at_s: *t, label: l.to_string() }).collect::<Vec<_>>()).unwrap();
    }

    /// What a file holds, by sound track: its name and how many packets, to which end.
    fn sound_tracks(path: &Path) -> Vec<(String, u64, u64)> {
        let i = cast_mux::inspect::inspect_file(path).unwrap();
        i.audio().map(|t| (t.name.clone(), t.samples, t.end_ticks)).collect()
    }

    /// A real recording, read as the page reads it: picture, rate, sounds, markers on the grid. Each sound track is in a
    /// file of its own: the mix copied beside it (the same packets, to the same end), each source from its ISO file when
    /// there is one for each, else copied too; the mix plays, the sources are there turned off; a copy already there is
    /// taken as it is, a wrong one made anew.
    #[test]
    fn a_recording_and_its_iso_files_are_gathered() {
        let d = folder("gather");
        let sounds = ["Mistura", "Área de trabalho", "Microfone"];
        let main = d.join("Gravação · ISO-like.mp4");
        record(&main, Some(30), &sounds, 3);
        mark(&main, &[(1.0, "Intro"), (2.5, "Demo & <código>"), (9.0, "after the end")]);
        let p = gather(&main).unwrap();
        assert_eq!((p.fps, p.main.frames, p.main.video), (30, 90, Some((1280, 720))));
        let named: Vec<(&str, u16)> = p.main.sounds.iter().map(|s| (s.name.as_str(), s.channels)).collect();
        assert_eq!(named, [("Mistura", 2), ("Área de trabalho", 2), ("Microfone", 2)]);
        assert!(p.main.mix, "the first sound is the one played: the mix");
        assert_eq!(p.markers, [(30, "Intro".to_string()), (75, "Demo & <código>".into()), (89, "after the end".into())]);
        let whole = sound_tracks(&main);
        for (k, s) in p.sounds.iter().enumerate() {
            assert_eq!(s.media.path, track_file(&main, k, sounds[k]), "copied beside it");
            assert_eq!(sound_tracks(&s.media.path), [whole[k].clone()], "{}: that sound alone, every packet", s.name);
            assert!(s.media.video.is_none() && s.media.frames >= 89);
        }
        assert_eq!(
            p.sounds.iter().map(|s| (s.name.as_str(), s.on)).collect::<Vec<_>>(),
            [("Mistura", true), ("Área de trabalho", false), ("Microfone", false)]
        );
        check_all(&p);
        // with the recording's time: listed with it, right after it
        let modified = |p: &Path| std::fs::metadata(p).unwrap().modified().unwrap();
        assert!(p.sounds.iter().all(|s| modified(&s.media.path) == modified(&main)));
        let mut listed: Vec<PathBuf> = crate::after_recording::list(&d).into_iter().map(|r| r.path).take(4).collect();
        listed.sort();
        let mut family: Vec<PathBuf> = p.sounds.iter().map(|s| s.media.path.clone()).chain([main.clone()]).collect();
        family.sort();
        assert_eq!(listed, family, "listed together, the newest");
        // read again: the copies are taken as they are; one that is not that copy is made anew
        use std::os::unix::fs::MetadataExt;
        let ino = |p: &Path| std::fs::metadata(p).unwrap().ino();
        let before: Vec<u64> = p.sounds.iter().map(|s| ino(&s.media.path)).collect();
        std::fs::write(&p.sounds[2].media.path, b"not the copy").unwrap();
        let again = gather(&main).unwrap();
        assert_eq!(again, p);
        let after: Vec<u64> = again.sounds.iter().map(|s| ino(&s.media.path)).collect();
        assert_eq!((after[0], after[1]), (before[0], before[1]), "taken as they are");
        assert_eq!(sound_tracks(&again.sounds[2].media.path), [whole[2].clone()], "made anew");
        let left: Vec<_> = std::fs::read_dir(&d).unwrap().flatten().filter(|e| e.file_name().to_string_lossy().ends_with(".tmp")).collect();
        assert!(left.is_empty(), "no temporary file left");

        // one ISO file of two (the mix has none): the recording's own sources, copied (all of them), not half from ISO files
        let iso = |s: &str| d.join(format!("Gravação · ISO-like · ISO {}.mp4", s.to_lowercase()));
        record(&iso("Microfone"), None, &["Microfone"], 3);
        assert!(gather(&main).unwrap().sounds.iter().all(|s| !s.media.path.to_string_lossy().contains(" · ISO microfone")));
        record(&iso("Área de trabalho"), None, &["Área de trabalho"], 3);
        let p = gather(&main).unwrap();
        let files: Vec<PathBuf> = p.sounds.iter().map(|s| s.media.path.clone()).collect();
        assert_eq!(files, [track_file(&main, 0, "Mistura"), iso("Área de trabalho"), iso("Microfone")], "the mix copied, the sources' ISO files");
        assert_eq!(p.sounds.iter().map(|s| s.on).collect::<Vec<_>>(), [true, false, false]);
        check_all(&p);

        // an ISO file chosen in the list: its sound alone, from that file, with its recording's markers
        let p = gather(&iso("Microfone")).unwrap();
        assert!(p.main.video.is_none());
        assert_eq!(p.sounds.iter().map(|s| (s.media.path.clone(), s.on)).collect::<Vec<_>>(), [(iso("Microfone"), true)]);
        assert_eq!(p.fps, FALLBACK_RATE);
        assert_eq!(p.markers.len(), 3);
        check_all(&p);

        // a format's file: its picture, its own mix copied, its recording's ISO files and markers
        let vertical = d.join("Gravação · ISO-like · 9x16.mp4");
        record(&vertical, Some(60), &sounds, 2);
        let p = gather(&vertical).unwrap();
        assert_eq!((p.fps, p.main.frames, p.sounds.len()), (60, 120, 3));
        assert_eq!(p.sounds[0].media.path, track_file(&vertical, 0, "Mistura"));
        assert_eq!(p.sounds[2].media.path, iso("Microfone"));
        assert_eq!(p.markers.iter().map(|(f, _)| *f).collect::<Vec<_>>(), [60, 119, 119], "on its own grid, inside its own clip");
        check_all(&p);

        // a scene's: each source alone beside it (its picture, no sound) is there, off, over the recording's picture (a
        // sound's ISO file is no source's picture); a source's file chosen in the list is its recording's project
        let alone = |s: &str| d.join(format!("Gravação · ISO-like · ISO {s}.mp4"));
        record(&alone("tela DP-1"), Some(30), &[], 3);
        record(&alone("câmera 1"), Some(30), &[], 3);
        let p = gather(&main).unwrap();
        let pictures: Vec<(&str, PathBuf, bool)> = p.pictures.iter().map(|t| (t.name.as_str(), t.media.path.clone(), t.on)).collect();
        assert_eq!(pictures, [("câmera 1", alone("câmera 1"), false), ("tela DP-1", alone("tela DP-1"), false)]);
        assert!(p.pictures.iter().all(|t| t.media.video == Some((1280, 720)) && t.media.sounds.is_empty() && t.media.frames == 90));
        check_all(&p);
        assert_eq!(gather(&alone("tela DP-1")).unwrap(), p, "a source's file: its recording's project");
        let of_vertical: Vec<(String, PathBuf, u64)> =
            gather(&vertical).unwrap().pictures.into_iter().map(|t| (t.name, t.media.path, t.media.frames)).collect();
        let at_60: Vec<(String, PathBuf, u64)> = p.pictures.iter().map(|t| (t.name.clone(), t.media.path.clone(), 180)).collect();
        assert_eq!(of_vertical, at_60, "and a format's file's (on its own grid)");

        // a recording from before the mix (every sound track enabled: each is a source), with an ISO file for each: each
        // plays
        let older = d.join("Antiga.mp4");
        let older_sounds = ["Área de trabalho", "Microfone"];
        record(&older, Some(30), &older_sounds, 3);
        every_track_enabled(&older);
        for s in older_sounds {
            record(&d.join(format!("Antiga · ISO {}.mp4", s.to_lowercase())), None, &[s], 3);
        }
        let p = gather(&older).unwrap();
        assert!(!p.main.mix && p.main.sources().len() == 2);
        assert!(p.sounds.iter().all(|s| s.on && s.media.path.to_string_lossy().contains(" · ISO ")));
        check_all(&p);

        // from before the mix too, with the computer's sound and a program's (in it already) and the microphone: the
        // program's (or a media file's: the file does not say which) is there, off
        let program = trf("Sound of {app}", &[("app", "Firefox".into())]);
        let mut computers = vec![tr("Desktop"), "Desktop"];
        computers.dedup();
        for computer in computers {
            let both = d.join(format!("Antiga com programa {computer}.mp4"));
            record(&both, Some(30), &[computer, "Microfone", program.as_str()], 3);
            every_track_enabled(&both);
            let p = gather(&both).unwrap();
            let on: Vec<(&str, bool)> = p.sounds.iter().map(|s| (s.name.as_str(), s.on)).collect();
            assert_eq!(on, [(computer, true), ("Microfone", true), (program.as_str(), false)], "never a program twice");
            check_all(&p);
        }
        // a program's sound without the computer's: it plays
        let alone = d.join("Antiga só programa.mp4");
        record(&alone, Some(30), &["Microfone", program.as_str()], 3);
        every_track_enabled(&alone);
        assert!(gather(&alone).unwrap().sounds.iter().all(|s| s.on));
    }

    /// Makes a file of the writer look like one of the writer's from before the mix: every track enabled, no group.
    fn every_track_enabled(path: &Path) {
        let mut data = std::fs::read(path).unwrap();
        let moov = data.windows(4).position(|w| w == b"moov").unwrap();
        let end = moov + u32::from_be_bytes(data[moov - 4..moov].try_into().unwrap()) as usize - 4;
        let tkhds: Vec<usize> = (moov..end - 4).filter(|&at| &data[at..at + 4] == b"tkhd").collect();
        for at in tkhds {
            assert_eq!(data[at + 4], 1, "version 1");
            data[at + 7] = 0x03;
            data[at + 4 + 46..at + 4 + 48].copy_from_slice(&[0, 0]);
        }
        std::fs::write(path, &data).unwrap();
        let i = cast_mux::inspect::inspect_file(path).unwrap();
        assert!(i.audio().all(|t| t.enabled && t.group == 0) && i.mix().is_none());
    }

    /// What is not a recording of ours, or holds nothing, is said, never exported as an empty project.
    #[test]
    fn nothing_to_export_is_said() {
        let d = folder("nothing");
        let other = d.join("other.mp4");
        std::fs::write(&other, b"\0\0\0\x10ftypisom\0\0\0\0").unwrap();
        assert!(gather(&other).unwrap_err().contains("other.mp4"));
        assert!(gather(&d.join("missing.mp4")).is_err());
        let empty = d.join("empty.mp4");
        record(&empty, Some(30), &[], 0);
        assert!(gather(&empty).is_err());
    }

    /// A file the person chose is replaced whole (never half-written, never through a link); an automatic one never
    /// replaces anything, and is private like the recording.
    #[test]
    fn project_files_are_written_safely() {
        use std::os::unix::fs::PermissionsExt;
        let d = folder("write");
        let rec = d.join("Aula.mp4");
        std::fs::write(&rec, b"x").unwrap();
        let first = write_beside(&rec, Kind::Otio, "one").unwrap();
        assert_eq!(first, d.join("Aula.otio"));
        // a link planted at the next name is not followed: the name after it is used
        std::os::unix::fs::symlink(d.join("elsewhere"), d.join("Aula (2).otio")).unwrap();
        let second = write_beside(&rec, Kind::Otio, "two").unwrap();
        assert_eq!(second, d.join("Aula (3).otio"));
        assert!(!d.join("elsewhere").exists());
        assert_eq!(std::fs::read_to_string(&first).unwrap(), "one", "never replaced");
        assert_eq!(std::fs::metadata(&second).unwrap().permissions().mode() & 0o777, 0o600);
        assert_eq!(write_beside(&rec, Kind::Resolve, "r").unwrap(), d.join("Aula (DaVinci Resolve).fcpxml"));
        assert_eq!(write_beside(&rec, Kind::Premiere, "p").unwrap(), d.join("Aula (Premiere Pro).xml"));

        let chosen = d.join("chosen.fcpxml");
        std::fs::write(&chosen, "old").unwrap();
        save(&chosen, "new").unwrap();
        assert_eq!(std::fs::read_to_string(&chosen).unwrap(), "new");
        // a link at the chosen name is replaced by the file, its target untouched
        std::fs::write(d.join("target"), "theirs").unwrap();
        std::os::unix::fs::symlink(d.join("target"), d.join("link.otio")).unwrap();
        save(&d.join("link.otio"), "ours").unwrap();
        assert_eq!(std::fs::read_to_string(d.join("target")).unwrap(), "theirs");
        assert!(std::fs::symlink_metadata(d.join("link.otio")).unwrap().is_file());
        let left: Vec<_> = std::fs::read_dir(&d).unwrap().flatten().filter(|e| e.file_name().to_string_lossy().ends_with(".tmp")).collect();
        assert!(left.is_empty(), "no temporary file left");
        // a folder that cannot be written: said, nothing left
        assert!(save(&d.join("no-such-folder").join("x.otio"), "x").is_err());
    }
}
