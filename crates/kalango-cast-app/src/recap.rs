//! What the Director makes of a finished recording, from the captions kept next to it (`<file>.vtt`) and its markers: a
//! summary, a few titles, and the moments worth a short clip. The words come from the local model
//! ([`crate::director::ask_task`]); which moments there are to choose from, where they start and end, and what is done with
//! a title are decided here. A recording with no captions is never listened to again for them (it may be hours): that is
//! said, and its markers alone are used.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};

use cast_core::markers::Marker;
use cast_core::{tr, trf};
use serde_json::{json, Value};

use crate::captions::Cue;

/// Why there is no answer: the person stopped it, or what went wrong.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Stopped {
    Cancelled,
    Failed(String),
}

/// The local model's answer to one question (the app's: [`crate::director::ask_task`]).
pub type Ask<'a> = &'a dyn Fn(&Value) -> Result<Value, String>;

/// What is said when a recording has no captions to read.
pub fn no_captions() -> &'static str {
    tr("This recording has no captions, and the Director reads them: turn the captions on (Captions page) before recording the next one.")
}

/// The recording a file belongs to (`a · 9x16.mp4` → `a.mp4`, when it is there), itself otherwise: its captions and
/// markers are the recording's.
pub fn main_of(path: &Path) -> PathBuf {
    crate::project_export::main_recording(path).unwrap_or_else(|| path.to_path_buf())
}

/// What one question reads at most: lines, and characters of them.
const PART_LINES: usize = 110;
const PART_CHARS: usize = 7000;

/// The captions in parts one question can read, in order.
pub fn parts(cues: &[Cue]) -> Vec<&[Cue]> {
    let mut out = Vec::new();
    let (mut from, mut chars) = (0, 0);
    for (i, c) in cues.iter().enumerate() {
        let n = c.text.chars().count();
        if i > from && (i - from >= PART_LINES || chars + n > PART_CHARS) {
            out.push(&cues[from..i]);
            (from, chars) = (i, 0);
        }
        chars += n;
    }
    if from < cues.len() {
        out.push(&cues[from..]);
    }
    out
}

fn said(cues: &[Cue]) -> Vec<Value> {
    cues.iter().map(|c| json!({"at_s": c.start, "texto": c.text})).collect()
}

/// A recording's summary: each part of its captions summarized, then the summaries put together. `progress` is told each
/// question (which one, of how many); `cancel` stops it at the next one.
pub fn summary(cues: &[Cue], ask: Ask, cancel: &AtomicBool, progress: &dyn Fn(usize, usize)) -> Result<String, Stopped> {
    if cues.is_empty() {
        return Err(Stopped::Failed(no_captions().to_string()));
    }
    let parts = parts(cues);
    let total = parts.len() + usize::from(parts.len() > 1);
    let one = |k: usize, input: Value| {
        if cancel.load(Ordering::Acquire) {
            return Err(Stopped::Cancelled);
        }
        progress(k + 1, total);
        let v = ask(&input).map_err(Stopped::Failed)?;
        let text = cast_core::text::escape_unsafe(v["resumo"].as_str().unwrap_or("").trim());
        if cancel.load(Ordering::Acquire) {
            return Err(Stopped::Cancelled);
        }
        if text.is_empty() {
            return Err(Stopped::Failed(tr("The local model did not answer: it is not there, or it failed this time.").to_string()));
        }
        Ok(text.chars().take(MAX_SUMMARY).collect::<String>())
    };
    let mut each: Vec<Cue> = Vec::with_capacity(parts.len());
    for (k, p) in parts.iter().enumerate() {
        let text = one(k, json!({"tarefa": "resumo", "falas": said(p)}))?;
        each.push(Cue { start: p[0].start, end: p[p.len() - 1].end, text });
    }
    if each.len() == 1 {
        return Ok(each.remove(0).text);
    }
    one(parts.len(), json!({"tarefa": "resumo", "juntar": true, "falas": said(&each)}))
}

/// The longest summary and title shown, and the most titles.
const MAX_SUMMARY: usize = 1200;
const MAX_TITLE: usize = 90;
const MAX_TITLES: usize = 3;

/// The lines a title is asked with: all of them, or a sample of a long recording, from its start to its end.
fn sample(cues: &[Cue], n: usize) -> Vec<Cue> {
    if cues.len() <= n {
        return cues.to_vec();
    }
    (0..n).map(|k| cues[k * (cues.len() - 1) / (n - 1).max(1)].clone()).collect()
}

/// Why there are no titles of a recording with neither captions nor named markers.
fn nothing_to_title() -> &'static str {
    tr("This recording has no captions and its markers have no names: there is nothing to make a title of. Turn the captions on (Captions page) before the next recording.")
}

/// Titles for a recording, from what was said, its markers and its summary (when there is one).
pub fn titles(cues: &[Cue], marks: &[Marker], summary: Option<&str>, ask: Ask) -> Result<Vec<String>, String> {
    if cues.is_empty() && marks.is_empty() {
        return Err(no_captions().to_string());
    }
    let chapters: Vec<&str> = marks.iter().map(named).filter(|l| !l.is_empty()).take(40).collect();
    // markers with no name and nothing said: nothing to make a title of (O12: the model was asked with nothing, and
    // its empty answer was said as the model not being there)
    if cues.is_empty() && chapters.is_empty() && summary.is_none_or(|s| s.trim().is_empty()) {
        return Err(nothing_to_title().to_string());
    }
    let v = ask(&json!({"tarefa": "titulos", "resumo": summary.unwrap_or(""), "capitulos": chapters, "falas": said(&sample(cues, 60))}))?;
    let mut out: Vec<String> = Vec::new();
    for t in v["titulos"].as_array().into_iter().flatten().filter_map(Value::as_str) {
        let t: String = cast_core::text::escape_unsafe(t.trim()).chars().take(MAX_TITLE).collect();
        if !t.is_empty() && !out.contains(&t) {
            out.push(t);
        }
    }
    out.truncate(MAX_TITLES);
    if out.is_empty() {
        return Err(tr("The local model gave no title this time.").to_string());
    }
    Ok(out)
}

/// A moment worth a short clip, in seconds of the recording.
#[derive(Clone, Debug, PartialEq)]
pub struct Moment {
    pub from: f64,
    pub to: f64,
    /// What it is called: the marker's label, or the local model's title (may be empty).
    pub title: String,
    /// The person marked it (a marker is in it).
    pub marked: bool,
    /// The local model's grade, 0 to 10 (None: not asked).
    pub grade: Option<u64>,
}

/// A clip's shortest, usual and longest length (s).
const SHORTEST: f64 = 8.0;
const USUAL: f64 = 22.0;
const LONGEST: f64 = 50.0;
/// Around a marker with no captions: this long before it (what led to it), this long after.
const BEFORE_MARK: f64 = 10.0;
const AFTER_MARK: f64 = 20.0;
/// A silence this long ends a moment (s).
const SILENCE: f64 = 2.5;
/// The most moments the local model is asked about, and the most proposed.
const MAX_ASKED: usize = 24;
pub const MAX_PROPOSED: usize = 4;
/// The least the model must grade a moment the person did not mark.
const GOOD: u64 = 6;

fn ends_sentence(t: &str) -> bool {
    t.trim_end().ends_with(['.', '!', '?', '…'])
}

/// Whether a moment may start at cue `i`: the first one, after a silence, or after a sentence's end.
fn starts_at(cues: &[Cue], i: usize) -> bool {
    i == 0 || cues[i].start - cues[i - 1].end >= SILENCE || ends_sentence(&cues[i - 1].text)
}

/// The moment that starts at cue `i`: whole sentences, until it is as long as usual (or what is said stops).
fn grow(cues: &[Cue], i: usize) -> (f64, f64) {
    let from = cues[i].start;
    let mut to = cues[i].end;
    for k in i + 1..cues.len() {
        if to - from >= USUAL && ends_sentence(&cues[k - 1].text) {
            break;
        }
        if cues[k].start - to >= SILENCE || cues[k].end - from > LONGEST {
            break;
        }
        to = cues[k].end;
    }
    (from, to)
}

/// How promising a moment looks before anyone reads it: how much is said in it, and how lively.
fn promise(cues: &[Cue], (from, to): (f64, f64)) -> f64 {
    let inside = cues.iter().filter(|c| c.start >= from - 0.01 && c.end <= to + 0.01);
    let (mut chars, mut lively) = (0usize, 0usize);
    for c in inside {
        chars += c.text.chars().count();
        lively += c.text.matches(['!', '?']).count();
    }
    chars as f64 / (to - from).max(1.0) + 2.0 * lively.min(4) as f64
}

fn overlap(a: (f64, f64), b: (f64, f64)) -> bool {
    a.0 < b.1 && b.0 < a.1
}

/// What the person called a mark (nothing: the name the engine gives one made with the key).
fn named(m: &Marker) -> &str {
    let l = m.label.trim();
    if l == tr("Marker") {
        ""
    } else {
        l
    }
}

/// The moments a recording of `duration` seconds offers: one around each marker, then the most promising stretches of
/// what was said, none over another; in time order.
pub fn moments(cues: &[Cue], marks: &[Marker], duration: f64) -> Vec<Moment> {
    let mut out: Vec<Moment> = Vec::new();
    let fits = |(from, to): (f64, f64)| {
        let (from, to) = (from.max(0.0), to.min(duration));
        (to - from >= SHORTEST && from.is_finite() && to.is_finite()).then_some((from, to))
    };
    for m in marks.iter().filter(|m| m.at_s.is_finite() && m.at_s >= 0.0 && m.at_s <= duration) {
        let name = named(m);
        // a mark in a moment there already: one clip, named by both
        if let Some(o) = out.iter_mut().find(|o| o.from <= m.at_s && m.at_s <= o.to) {
            if !name.is_empty() && !o.title.contains(name) {
                o.title = if o.title.is_empty() { name.to_string() } else { format!("{} · {name}", o.title) };
            }
            continue;
        }
        // the sentence it is in or right after (marked as it was said, or a moment later), else a stretch around it; never
        // over another moment
        let spoken = cues
            .iter()
            .enumerate()
            .filter(|(i, c)| c.start <= m.at_s && c.start >= m.at_s - BEFORE_MARK && starts_at(cues, *i))
            .map(|(i, _)| grow(cues, i))
            .find(|(_, to)| *to >= m.at_s);
        let around = (m.at_s - BEFORE_MARK, m.at_s + AFTER_MARK);
        let clear = |(from, to): (f64, f64)| {
            let before = out.iter().filter(|o| o.to <= m.at_s).map(|o| o.to).fold(from, f64::max);
            let after = out.iter().filter(|o| o.from >= m.at_s).map(|o| o.from).fold(to, f64::min);
            fits((before, after))
        };
        if let Some(span) = spoken.and_then(clear).or_else(|| clear(around)) {
            out.push(Moment { from: span.0, to: span.1, title: name.to_string(), marked: true, grade: None });
        }
    }
    let mut said: Vec<((f64, f64), f64)> =
        (0..cues.len()).filter(|i| starts_at(cues, *i)).filter_map(|i| fits(grow(cues, i))).map(|span| (span, promise(cues, span))).collect();
    said.sort_by(|a, b| b.1.total_cmp(&a.1).then(a.0 .0.total_cmp(&b.0 .0)));
    for (span, _) in said {
        if out.len() >= MAX_ASKED {
            break;
        }
        if !out.iter().any(|o| overlap((o.from, o.to), span)) {
            out.push(Moment { from: span.0, to: span.1, title: String::new(), marked: false, grade: None });
        }
    }
    out.sort_by(|a, b| a.from.total_cmp(&b.from));
    out
}

/// The moments proposed of the ones there are: the model grades (and names) each with something said in it; the best are
/// kept, what the person marked before anything else. Without the model (`ask` None), what they marked.
pub fn highlights(
    mut all: Vec<Moment>,
    cues: &[Cue],
    ask: Option<Ask>,
    cancel: &AtomicBool,
    progress: &dyn Fn(usize, usize),
) -> Result<Vec<Moment>, Stopped> {
    if let Some(ask) = ask {
        let total = all.len();
        let mut failed = None;
        for (k, m) in all.iter_mut().enumerate() {
            if cancel.load(Ordering::Acquire) {
                return Err(Stopped::Cancelled);
            }
            progress(k + 1, total);
            let inside: Vec<Cue> = cues.iter().filter(|c| c.start < m.to && c.end > m.from).cloned().collect();
            if inside.is_empty() {
                continue;
            }
            match ask(&json!({"tarefa": "destaque", "falas": said(&inside)})) {
                Ok(v) => {
                    m.grade = v["nota"].as_u64().filter(|n| *n <= 10);
                    if m.title.is_empty() {
                        m.title = cast_core::text::escape_unsafe(v["titulo"].as_str().unwrap_or("").trim()).chars().take(60).collect();
                    }
                }
                // one that fails is one moment less; the model not there at all is said once, below
                Err(e) => failed = Some(e),
            }
        }
        if cancel.load(Ordering::Acquire) {
            return Err(Stopped::Cancelled);
        }
        if let (Some(e), false) = (failed, all.iter().any(|m| m.grade.is_some() || m.marked)) {
            return Err(Stopped::Failed(e));
        }
    }
    all.retain(|m| m.marked || m.grade.is_some_and(|g| g >= GOOD));
    all.sort_by(|a, b| (b.marked, b.grade).cmp(&(a.marked, a.grade)).then(a.from.total_cmp(&b.from)));
    all.truncate(MAX_PROPOSED);
    all.sort_by(|a, b| a.from.total_cmp(&b.from));
    Ok(all)
}

/// The chapters and the summary in Markdown, for a class or a meeting's notes.
pub fn markdown(name: &str, summary: Option<&str>, marks: &[Marker]) -> String {
    let chapters = cast_core::markers::chapters_markdown(name, marks);
    match summary.map(str::trim).filter(|s| !s.is_empty()) {
        None => chapters,
        Some(s) => {
            let list = chapters.split_once("\n\n").map_or("", |(_, l)| l);
            let mut out = format!("# {name}\n\n## {}\n\n{s}\n", tr("Summary"));
            if !list.trim().is_empty() {
                out.push_str(&format!("\n## {}\n\n{list}", tr("Chapters")));
            }
            out
        }
    }
}

/// A title as a file's name: no folder sign, no control character, not hidden, and short enough for any file system.
pub fn file_title(title: &str) -> String {
    let mut out = String::new();
    for c in title.trim().chars() {
        let c = match c {
            '/' | '\\' | ':' | '|' => '-',
            '"' | '<' | '>' | '*' | '?' => continue,
            c if c.is_control() => ' ',
            c => c,
        };
        if out.len() + c.len_utf8() > 120 {
            break;
        }
        out.push(c);
    }
    out.split_whitespace().collect::<Vec<_>>().join(" ").trim_matches(['.', ' ']).to_string()
}

/// Renames `from` to `to`, only when nothing is there (never over another file).
pub fn rename_new(from: &Path, to: &Path) -> std::io::Result<()> {
    use std::os::unix::ffi::OsStrExt;
    let c = |p: &Path| std::ffi::CString::new(p.as_os_str().as_bytes()).map_err(|_| std::io::Error::from(std::io::ErrorKind::InvalidInput));
    let (a, b) = (c(from)?, c(to)?);
    // SAFETY: two NUL-terminated paths that outlive the call.
    let r = unsafe { libc::renameat2(libc::AT_FDCWD, a.as_ptr(), libc::AT_FDCWD, b.as_ptr(), libc::RENAME_NOREPLACE) };
    if r == 0 {
        return Ok(());
    }
    let e = std::io::Error::last_os_error();
    match e.raw_os_error() {
        // a file system without it: a hard link fails when the name is taken, then the old name goes
        Some(libc::EINVAL | libc::ENOSYS) => std::fs::hard_link(from, to).and_then(|()| std::fs::remove_file(from)),
        _ => Err(e),
    }
}

/// The files of the recording `main` in its folder: what its name is followed by in each (".mp4", ".vtt", ".en.vtt",
/// ".mp4.marcadores.json", ".mp4.legendas-na-imagem.json", " · 9x16.mp4"…). Never another recording's ("aula 1.mp4" is not
/// "aula"'s).
fn family(main: &Path) -> std::io::Result<Vec<String>> {
    let (Some(dir), Some(stem)) = (main.parent(), main.file_stem().and_then(|s| s.to_str())) else { return Ok(Vec::new()) };
    let mut out = Vec::new();
    for e in std::fs::read_dir(dir)? {
        let e = e?;
        let name = e.file_name();
        let Some(rest) = name.to_str().and_then(|n| n.strip_prefix(stem)) else { continue };
        let language = |r: &str| {
            r.strip_suffix(".vtt").and_then(|l| l.strip_prefix('.')).is_some_and(|l| l.len() == 2 && l.chars().all(|c| c.is_ascii_lowercase()))
        };
        let own =
            matches!(rest, ".mp4" | ".vtt" | ".mp4.marcadores.json" | ".mp4.legendas-na-imagem.json") || language(rest) || rest.starts_with(" · ");
        if own && e.file_type()?.is_file() {
            out.push(rest.to_string());
        }
    }
    out.sort();
    Ok(out)
}

/// A project file made of the recording (an editor's file): its old and new name, and its text under each (the new one
/// points at the files' new names).
#[derive(Clone, Debug, PartialEq, Eq)]
struct ProjectFile {
    old: PathBuf,
    new: PathBuf,
    old_text: String,
    new_text: String,
}

/// What a renaming did: each file's old and new name, to undo it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Renamed {
    pub recording: PathBuf,
    pairs: Vec<(PathBuf, PathBuf)>,
    projects: Vec<ProjectFile>,
}

/// `text` with every file of `pairs` named by its new name where the project files name them (their `file://` URLs,
/// the editors' two spellings), the longest names first (none is a part of another's).
fn repointed(text: &str, pairs: &[(PathBuf, PathBuf)]) -> String {
    let mut swaps: Vec<(String, String)> = pairs
        .iter()
        .flat_map(|(a, b)| [false, true].map(|l| (crate::project_export::file_url(a, l), crate::project_export::file_url(b, l))))
        .collect();
    swaps.sort_by_key(|(a, _)| std::cmp::Reverse(a.len()));
    let mut out = text.to_string();
    for (a, b) in swaps {
        // (the whole URL only: one followed by more of a name is another file's)
        let mut next = String::with_capacity(out.len());
        let mut rest = out.as_str();
        while let Some(i) = rest.find(&a) {
            let after = rest[i + a.len()..].chars().next();
            let whole = after.is_none_or(|c| !(c.is_ascii_alphanumeric() || matches!(c, '-' | '.' | '_' | '~' | '/' | '%')));
            next.push_str(&rest[..i]);
            next.push_str(if whole { &b } else { &a });
            rest = &rest[i + a.len()..];
        }
        next.push_str(rest);
        out = next;
    }
    out
}

/// Writes `text` as a new file at `to` (never over one).
fn write_new(to: &Path, text: &str) -> std::io::Result<()> {
    use std::io::Write;
    let mut f = std::fs::OpenOptions::new().write(true).create_new(true).open(to)?;
    f.write_all(text.as_bytes()).and_then(|()| f.sync_all()).inspect_err(|_| {
        let _ = std::fs::remove_file(to);
    })
}

/// Moves a project file from `from` to `to` with `text` (the other name's), `from` gone once `to` is there.
fn move_project(from: &Path, to: &Path, text: &str) -> std::io::Result<()> {
    write_new(to, text)?;
    std::fs::remove_file(from).inspect_err(|_| {
        let _ = std::fs::remove_file(to);
    })
}

/// Renames a recording (the one `path` belongs to) and its other files to `title`: all of them or none, never over another
/// file, and not while it is being recorded. Its project files (the editors' files made of it) go with it, pointing at
/// the new names.
pub fn rename(path: &Path, title: &str) -> Result<Renamed, String> {
    let main = main_of(path);
    let stem = file_title(title);
    if stem.is_empty() {
        return Err(tr("That title cannot be a file's name.").to_string());
    }
    let human = |e: std::io::Error| cast_core::text::humane(&e.to_string());
    let old = main.file_stem().and_then(|s| s.to_str()).ok_or_else(|| tr("The recording's name cannot be changed here.").to_string())?.to_string();
    let file = std::fs::File::open(&main).map_err(human)?;
    if cast_mux::being_recorded(&file) {
        return Err(tr("It is still being recorded.").to_string());
    }
    drop(file);
    let at = |stem: &str, rest: &str| main.with_file_name(format!("{stem}{rest}"));
    let pairs: Vec<(PathBuf, PathBuf)> = family(&main).map_err(human)?.iter().map(|rest| (at(&old, rest), at(&stem, rest))).collect();
    // the project files made of it (O16: renaming was refused whenever "Automático ao terminar" had written one)
    let mut projects = Vec::new();
    for k in crate::project_export::Kind::ALL {
        let (a, b) = (main.with_file_name(k.file_name(&old)), main.with_file_name(k.file_name(&stem)));
        if a == b || !std::fs::symlink_metadata(&a).is_ok_and(|m| m.is_file()) {
            continue;
        }
        let old_text = std::fs::read_to_string(&a).map_err(human)?;
        let new_text = repointed(&old_text, &pairs);
        projects.push(ProjectFile { old: a, new: b, old_text, new_text });
    }
    let targets = pairs.iter().filter(|(a, b)| a != b).map(|(_, b)| b).chain(projects.iter().map(|p| &p.new));
    if let Some(taken) = targets.into_iter().find(|b| std::fs::symlink_metadata(b).is_ok()) {
        let name = taken.file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_default();
        return Err(trf("There is already a file named {name} in this folder.", &[("name", name)]));
    }
    let done = Renamed { recording: at(&stem, ".mp4"), pairs, projects };
    if old != stem {
        done.apply(false).map_err(human)?;
    }
    Ok(done)
}

impl Renamed {
    /// Gives every file its new name (its old one with `back`); one that cannot be puts back the ones that were.
    fn apply(&self, back: bool) -> std::io::Result<()> {
        let mut moved: Vec<(&Path, &Path)> = Vec::new();
        let put_back = |moved: &[(&Path, &Path)]| {
            for (f, t) in moved.iter().rev() {
                let _ = rename_new(t, f);
            }
        };
        for (a, b) in &self.pairs {
            let (from, to) = if back { (b.as_path(), a.as_path()) } else { (a.as_path(), b.as_path()) };
            if let Err(e) = rename_new(from, to) {
                put_back(&moved);
                return Err(e);
            }
            moved.push((from, to));
        }
        // then the project files, each with the text that points at the names the files have now
        let mut carried: Vec<(&Path, &Path, &str)> = Vec::new();
        for p in &self.projects {
            let (from, to, text, from_text) =
                if back { (&p.new, &p.old, &p.old_text, &p.new_text) } else { (&p.old, &p.new, &p.new_text, &p.old_text) };
            if let Err(e) = move_project(from, to, text) {
                for (f, t, f_text) in carried.iter().rev() {
                    let _ = move_project(t, f, f_text);
                }
                put_back(&moved);
                return Err(e);
            }
            carried.push((from, to, from_text));
        }
        Ok(())
    }

    /// The recording's old name.
    pub fn old(&self) -> PathBuf {
        self.pairs.iter().find(|(_, new)| *new == self.recording).map_or_else(|| self.recording.clone(), |(old, _)| old.clone())
    }

    /// The old names back.
    pub fn undo(&self) -> Result<(), String> {
        self.apply(true).map_err(|e| cast_core::text::humane(&e.to_string()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::{Cell, RefCell};

    fn cue(start: f64, end: f64, text: &str) -> Cue {
        Cue { start, end, text: text.into() }
    }

    fn mark(at_s: f64, label: &str) -> Marker {
        Marker { at_s, label: label.into() }
    }

    /// `n` pieces of 4 s, each a sentence.
    fn talk(n: usize) -> Vec<Cue> {
        (0..n).map(|i| cue(i as f64 * 4.0, i as f64 * 4.0 + 4.0, &format!("Esta é a fala número {i} da gravação."))).collect()
    }

    #[test]
    fn a_long_recording_is_read_in_parts_and_every_line_once() {
        for n in [1, 5, 110, 111, 900] {
            let t = talk(n);
            let p = parts(&t);
            assert_eq!(p.iter().map(|x| x.len()).sum::<usize>(), n);
            assert!(p.iter().all(|x| !x.is_empty() && x.len() <= PART_LINES), "{n}");
            assert_eq!(p.concat(), t);
        }
        // a line longer than a part is a part
        let long = vec![cue(0.0, 4.0, &"a".repeat(9000)), cue(4.0, 8.0, "b")];
        assert_eq!(parts(&long).len(), 2);
        assert!(parts(&[]).is_empty());
    }

    #[test]
    fn the_summary_puts_the_parts_together_and_can_be_stopped() {
        let t = talk(300);
        let asked = RefCell::new(Vec::new());
        let told = RefCell::new(Vec::new());
        let ask = |v: &Value| {
            asked.borrow_mut().push(v.clone());
            Ok(json!({"gerado": true, "resumo": format!("parte {}", asked.borrow().len())}))
        };
        let s = summary(&t, &ask, &AtomicBool::new(false), &|k, n| told.borrow_mut().push((k, n))).unwrap();
        assert_eq!(s, "parte 4");
        assert_eq!(*told.borrow(), [(1, 4), (2, 4), (3, 4), (4, 4)]);
        let last = asked.borrow()[3].clone();
        assert_eq!(last["juntar"], true);
        assert_eq!(last["falas"][1]["texto"], "parte 2");
        // one part: one question
        asked.borrow_mut().clear();
        assert_eq!(summary(&talk(3), &ask, &AtomicBool::new(false), &|_, _| {}).unwrap(), "parte 1");
        assert_eq!(asked.borrow().len(), 1);
        // stopped while it answers: nothing more is asked, and its answer is not used
        let cancel = AtomicBool::new(false);
        let n = Cell::new(0);
        let ask = |_: &Value| {
            n.set(n.get() + 1);
            cancel.store(true, Ordering::Release);
            Ok(json!({"resumo": "x"}))
        };
        assert_eq!(summary(&t, &ask, &cancel, &|_, _| {}), Err(Stopped::Cancelled));
        assert_eq!(n.get(), 1);
        // no captions, and a model that does not answer
        assert_eq!(summary(&[], &ask, &AtomicBool::new(false), &|_, _| {}), Err(Stopped::Failed(no_captions().into())));
        assert_eq!(summary(&t, &|_| Err("caiu".into()), &AtomicBool::new(false), &|_, _| {}), Err(Stopped::Failed("caiu".into())));
        assert!(matches!(summary(&t, &|_| Ok(json!({"resumo": " "})), &AtomicBool::new(false), &|_, _| {}), Err(Stopped::Failed(_))));
    }

    #[test]
    fn titles_are_a_few_and_shown_safely() {
        let ask = |v: &Value| {
            assert_eq!(v["capitulos"], json!(["Vasos"]));
            assert!(v["falas"].as_array().unwrap().len() <= 60);
            Ok(json!({"titulos": ["Horta na varanda", "Horta na varanda", "Pão\u{202e}", "c", "d", 3]}))
        };
        let t = titles(&talk(500), &[mark(1.0, "Vasos"), mark(2.0, " ")], Some("r"), &ask).unwrap();
        assert_eq!(t.len(), 3);
        assert_eq!(t[0], "Horta na varanda");
        assert!(t.iter().all(|t| !t.contains('\u{202e}')), "{t:?}");
        assert!(titles(&[], &[], None, &ask).is_err());
        assert!(titles(&talk(2), &[], None, &|_| Ok(json!({"titulos": []}))).is_err());
        let s = sample(&talk(500), 60);
        assert!(s.len() == 60 && s[0] == talk(500)[0] && s[59] == talk(500)[499], "from its start to its end");
    }

    #[test]
    fn moments_are_whole_sentences_that_never_overlap() {
        let mut t = talk(60);
        // a silence, then a long speech without a full stop
        t.extend((0..30).map(|i| cue(300.0 + i as f64 * 4.0, 304.0 + i as f64 * 4.0, "e aí a gente continua falando sem parar")));
        let marks = [mark(50.0, "Compilou!"), mark(52.0, "De novo"), mark(1000.0, "depois do fim")];
        let m = moments(&t, &marks, 420.0);
        assert!(m.len() > 4 && m.len() <= MAX_ASKED, "{}", m.len());
        for w in m.windows(2) {
            assert!(w[0].to <= w[1].from, "{w:?}");
        }
        for x in &m {
            assert!(x.to - x.from >= SHORTEST && x.to - x.from <= LONGEST + 0.1, "{x:?}");
            assert!(x.from >= 0.0 && x.to <= 420.0);
            assert!(t.iter().any(|c| c.start == x.from), "starts with a sentence: {x:?}");
        }
        let marked: Vec<&Moment> = m.iter().filter(|x| x.marked).collect();
        assert_eq!(marked.len(), 1, "two marks in one moment are one clip, one after the end is none: {marked:?}");
        assert!(marked[0].from <= 50.0 && marked[0].to >= 50.0);
        assert_eq!(marked[0].title, "Compilou! · De novo");
        // with no captions: around the markers alone, inside the recording
        let m = moments(&[], &[mark(3.0, "a"), mark(118.0, "b")], 120.0);
        assert_eq!(m.iter().map(|x| (x.from, x.to)).collect::<Vec<_>>(), [(0.0, 23.0), (108.0, 120.0)]);
        // close to each other: each its own, none over another; one made with the key has no name of its own
        let m = moments(&talk(30), &[mark(9.5, tr("Marker")), mark(30.0, "Compilou")], 120.0);
        let marked: Vec<&Moment> = m.iter().filter(|x| x.marked).collect();
        assert_eq!(marked.iter().map(|x| x.title.as_str()).collect::<Vec<_>>(), ["", "Compilou"], "{marked:?}");
        assert!(marked[0].from <= 9.5 && marked[0].to >= 9.5 && marked[1].from <= 30.0 && marked[1].to >= 30.0, "{marked:?}");
        assert!(m.windows(2).all(|w| w[0].to <= w[1].from), "{m:?}");
        // nothing that short is a clip
        assert!(moments(&talk(1), &[mark(1.0, "x")], 4.0).is_empty());
        assert!(moments(&[], &[], 100.0).is_empty());
        assert!(moments(&[], &[mark(f64::NAN, "x"), mark(-4.0, "y")], 100.0).is_empty());
    }

    #[test]
    fn the_best_moments_are_proposed_and_the_persons_come_first() {
        let t = talk(120);
        let all = moments(&t, &[mark(100.0, "Meu momento")], 480.0);
        let n = all.len();
        let k = Cell::new(0u64);
        let ask = |v: &Value| {
            assert_eq!(v["tarefa"], "destaque");
            k.set(k.get() + 1);
            // the second best, a tie, a bad one, a broken grade…
            let grade = [3, 9, 7, 99, 8, 7][(k.get() % 6) as usize];
            Ok(json!({"nota": grade, "titulo": format!("t{}", k.get())}))
        };
        let h = highlights(all.clone(), &t, Some(&ask), &AtomicBool::new(false), &|_, _| {}).unwrap();
        assert_eq!(k.get() as usize, n, "each asked once");
        assert_eq!(h.len(), MAX_PROPOSED);
        assert!(h.windows(2).all(|w| w[0].from < w[1].from));
        assert!(h.iter().any(|m| m.marked && m.title == "Meu momento"), "what the person marked, by its own name");
        assert!(h.iter().all(|m| m.marked || m.grade >= Some(GOOD)), "{h:?}");
        // none good enough: only what was marked
        let h = highlights(all.clone(), &t, Some(&|_| Ok(json!({"nota": 2, "titulo": "x"}))), &AtomicBool::new(false), &|_, _| {}).unwrap();
        assert!(h.len() == 1 && h[0].marked);
        // no model: what was marked
        let h = highlights(all.clone(), &t, None, &AtomicBool::new(false), &|_, _| {}).unwrap();
        assert!(h.len() == 1 && h[0].marked && h[0].grade.is_none());
        // the model gone and nothing marked: said; stopped: nothing
        let unmarked = moments(&t, &[], 480.0);
        let r = highlights(unmarked, &t, Some(&|_| Err("caiu".into())), &AtomicBool::new(false), &|_, _| {});
        assert_eq!(r, Err(Stopped::Failed("caiu".into())));
        assert_eq!(highlights(all, &t, Some(&ask), &AtomicBool::new(true), &|_, _| {}), Err(Stopped::Cancelled));
    }

    #[test]
    fn the_markdown_has_the_summary_and_the_chapters_there_are() {
        let m = [mark(0.0, "Abertura"), mark(760.0, "Lifetimes")];
        assert_eq!(markdown("Aula", None, &m), cast_core::markers::chapters_markdown("Aula", &m));
        let t = markdown("Aula", Some(" Foi assim. "), &m);
        assert!(t.starts_with("# Aula\n\n## ") && t.contains("Foi assim.") && t.contains("- 00:12:40 · Lifetimes\n"), "{t}");
        let t = markdown("Aula", Some("Só isso."), &[]);
        assert!(t.contains("Só isso.") && !t.contains("- "), "{t}");
    }

    #[test]
    fn a_title_becomes_a_safe_file_name() {
        assert_eq!(file_title(" Pão: parte 1/2? \n"), "Pão- parte 1-2");
        assert_eq!(file_title("../../etc/passwd"), "-..-etc-passwd");
        assert_eq!(file_title("..."), "");
        assert_eq!(file_title("\u{0}\u{7}"), "");
        assert!(file_title(&"é".repeat(500)).len() <= 120);
    }

    #[test]
    fn a_recording_is_renamed_with_its_files_or_not_at_all() {
        let d = cast_core::testing::path("cast-recap-rename");
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        let mine = [
            "aula.mp4",
            "aula.vtt",
            "aula.en.vtt",
            "aula.mp4.marcadores.json",
            "aula.mp4.legendas-na-imagem.json",
            "aula · 9x16.mp4",
            "aula · 9x16.mp4.marcadores.json",
        ];
        let others = ["aula 2.mp4", "aula.notas.txt", "aula.b.mp4", "aulas.mp4", "x.mp4"];
        for n in mine.iter().chain(&others) {
            std::fs::write(d.join(n), n).unwrap();
        }
        let names = || {
            let mut v: Vec<String> = std::fs::read_dir(&d).unwrap().flatten().map(|e| e.file_name().to_string_lossy().to_string()).collect();
            v.sort();
            v
        };
        let before = names();
        // another file has one of the names: nothing changes
        std::fs::write(d.join("Pão.vtt"), "meu").unwrap();
        assert!(rename(&d.join("aula.mp4"), "Pão").is_err());
        std::fs::remove_file(d.join("Pão.vtt")).unwrap();
        assert_eq!(names(), before);
        assert!(rename(&d.join("aula.mp4"), " / ").is_ok_and(|r| r.recording.ends_with("-.mp4") && r.undo().is_ok()));
        assert!(rename(&d.join("aula.mp4"), "...").is_err());
        // by one of its other formats too
        let r = rename(&d.join("aula · 9x16.mp4"), "Pão caseiro").unwrap();
        assert_eq!(r.recording, d.join("Pão caseiro.mp4"));
        for n in mine {
            assert_eq!(std::fs::read_to_string(d.join(n.replacen("aula", "Pão caseiro", 1))).unwrap(), n, "each whole, under its new name");
        }
        for n in others {
            assert_eq!(std::fs::read_to_string(d.join(n)).unwrap(), n, "untouched");
        }
        assert_eq!(r.old(), d.join("aula.mp4"));
        r.undo().unwrap();
        assert_eq!(names(), before);
        // one that cannot be moved: the ones moved go back
        let r = rename(&d.join("aula.mp4"), "Outro").unwrap();
        std::fs::write(d.join("aula.mp4"), "de outra pessoa").unwrap();
        assert!(r.undo().is_err());
        assert!(d.join("Outro.mp4").exists() && d.join("Outro.vtt").exists(), "{:?}", names());
        assert_eq!(std::fs::read_to_string(d.join("aula.mp4")).unwrap(), "de outra pessoa");
        // being recorded
        std::fs::remove_file(d.join("aula.mp4")).unwrap();
        let f = std::fs::OpenOptions::new().write(true).open(d.join("Outro.mp4")).unwrap();
        cast_mux::lock_recording(&f).unwrap();
        assert!(rename(&d.join("Outro.mp4"), "Mais um").is_err());
        drop(f);
        assert!(rename(&d.join("Outro.mp4"), "Mais um").is_ok());
        let _ = std::fs::remove_dir_all(&d);
    }

    /// The project files made of a recording go with it, pointing at its files' new names, and come back with an undo
    /// (O16: renaming was always refused once "Automático ao terminar" had written its .otio).
    #[test]
    fn a_recordings_project_files_go_with_it() {
        use crate::project_export::{file_url, Kind};
        let d = cast_core::testing::path("cast-recap-rename-projects");
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        let (main, iso, other) = (d.join("Cast 1.mp4"), d.join("Cast 1 · ISO microfone.mp4"), d.join("Cast 1.mp4x"));
        for f in [&main, &iso] {
            std::fs::write(f, "mp4").unwrap();
        }
        let otio = format!(
            "{{\"target_url\": \"{}\", \"iso\": \"{}\", \"x\": \"{}\"}}",
            file_url(&main, false),
            file_url(&iso, false),
            file_url(&other, false)
        );
        let xml = format!("<pathurl>{}</pathurl><pathurl>{}</pathurl>", file_url(&main, true), file_url(&iso, true));
        std::fs::write(d.join(Kind::Otio.file_name("Cast 1")), &otio).unwrap();
        std::fs::write(d.join(Kind::Premiere.file_name("Cast 1")), &xml).unwrap();
        let r = rename(&main, "Aula de hoje").unwrap();
        let (new_main, new_iso) = (d.join("Aula de hoje.mp4"), d.join("Aula de hoje · ISO microfone.mp4"));
        assert!(new_main.is_file() && new_iso.is_file() && !main.exists());
        assert!(!d.join(Kind::Otio.file_name("Cast 1")).exists());
        let o = std::fs::read_to_string(d.join(Kind::Otio.file_name("Aula de hoje"))).unwrap();
        assert!(o.contains(&file_url(&new_main, false)) && o.contains(&file_url(&new_iso, false)), "{o}");
        assert!(!o.contains(&format!("{}\"", file_url(&main, false))), "{o}");
        assert!(o.contains(&file_url(&other, false)), "another file's name is left as it was: {o}");
        let x = std::fs::read_to_string(d.join(Kind::Premiere.file_name("Aula de hoje"))).unwrap();
        assert_eq!(x, format!("<pathurl>{}</pathurl><pathurl>{}</pathurl>", file_url(&new_main, true), file_url(&new_iso, true)));
        r.undo().unwrap();
        assert!(main.is_file() && iso.is_file());
        assert_eq!(std::fs::read_to_string(d.join(Kind::Otio.file_name("Cast 1"))).unwrap(), otio);
        assert_eq!(std::fs::read_to_string(d.join(Kind::Premiere.file_name("Cast 1"))).unwrap(), xml);
        assert!(!d.join(Kind::Otio.file_name("Aula de hoje")).exists());
        // a project file's new name taken: nothing changes
        std::fs::write(d.join(Kind::Otio.file_name("Outra")), "de outra").unwrap();
        assert!(rename(&main, "Outra").is_err());
        assert!(main.is_file() && !d.join("Outra.mp4").exists());
        let _ = std::fs::remove_dir_all(&d);
    }

    /// Markers with no name and nothing said: the titles say there is nothing to make one of, and the model is never
    /// asked (O12: "the local model did not answer: it is not there").
    #[test]
    fn titles_of_nothing_are_not_asked() {
        let asked = std::cell::Cell::new(false);
        let ask = |_: &Value| -> Result<Value, String> {
            asked.set(true);
            Err("not there".to_string())
        };
        for label in ["", "  ", tr("Marker")] {
            let unnamed = [Marker { at_s: 3.0, label: label.to_string() }];
            assert_eq!(titles(&[], &unnamed, None, &ask), Err(nothing_to_title().to_string()));
        }
        assert!(!asked.get());
        // a named one is something to make a title of
        let named = [Marker { at_s: 3.0, label: "Compilou".into() }];
        assert!(titles(&[], &named, None, &ask).is_err() && asked.get());
    }
}
