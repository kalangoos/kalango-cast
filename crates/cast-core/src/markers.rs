//! Markers of a recording: moments the person (or, later, the AI Director) marked, by media time. They live next to
//! the recording in `<file>.marcadores.json`, written whole at each new marker (a crash keeps every marker made), so
//! "After recording" lists them as chapters and exports them.

use std::io::{self, Write};
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

/// The most markers a recording keeps.
pub const MAX_MARKERS: usize = 1000;
/// The longest label, in characters.
pub const MAX_LABEL: usize = 120;
/// A markers file bigger than this is not one of ours.
const MAX_FILE: u64 = 1 << 20;

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Marker {
    /// Seconds of media from the recording's start (pauses excluded).
    pub at_s: f64,
    pub label: String,
}

/// `<file>.marcadores.json` next to the recording.
pub fn sidecar(recording: &Path) -> PathBuf {
    let mut name = recording.file_name().map(|n| n.to_os_string()).unwrap_or_default();
    name.push(".marcadores.json");
    recording.with_file_name(name)
}

/// Writes the markers next to the recording: a new private file beside it, then renamed over the old one (never a
/// half-written file, never through a link).
/// `ino` is the recording file's inode: [`read`] ignores markers written for another file at that name.
pub fn write(recording: &Path, ino: u64, markers: &[Marker]) -> io::Result<()> {
    let target = sidecar(recording);
    let mut tmp_name = std::ffi::OsString::from(".");
    tmp_name.push(target.file_name().unwrap_or_default());
    tmp_name.push(format!(".{}.tmp", std::process::id()));
    let tmp = target.with_file_name(tmp_name);
    let _ = std::fs::remove_file(&tmp);
    let body = serde_json::to_vec_pretty(&serde_json::json!({ "ino": ino, "marcadores": markers })).map_err(io::Error::other)?;
    let mut f = std::fs::OpenOptions::new().write(true).create_new(true).mode(0o600).custom_flags(libc::O_NOFOLLOW).open(&tmp)?;
    f.write_all(&body)?;
    f.sync_all()?;
    std::fs::rename(&tmp, &target)
}

/// Removes the markers file of `recording` (a regular file only): a new recording at a name where an older one, deleted
/// since, had markers.
pub fn forget(recording: &Path) {
    let p = sidecar(recording);
    if std::fs::symlink_metadata(&p).is_ok_and(|m| m.is_file()) {
        let _ = std::fs::remove_file(p);
    }
}

/// The markers of a recording (none when there is no file or it is not a markers file).
pub fn read(recording: &Path) -> Vec<Marker> {
    let path = sidecar(recording);
    let Ok(meta) = std::fs::symlink_metadata(&path) else { return Vec::new() };
    if !meta.is_file() || meta.len() > MAX_FILE {
        return Vec::new();
    }
    let Ok(text) = std::fs::read_to_string(&path) else { return Vec::new() };
    let Ok(v) = serde_json::from_str::<serde_json::Value>(&text) else { return Vec::new() };
    // markers of another recording that had this name (deleted or replaced since): not this one's
    if let Some(ino) = v.get("ino").and_then(serde_json::Value::as_u64) {
        use std::os::unix::fs::MetadataExt;
        if std::fs::metadata(recording).map(|m| m.ino()).ok() != Some(ino) {
            return Vec::new();
        }
    }
    let mut out: Vec<Marker> = v
        .get("marcadores")
        .and_then(|m| serde_json::from_value::<Vec<Marker>>(m.clone()).ok())
        .unwrap_or_default()
        .into_iter()
        .filter(|m| m.at_s.is_finite() && m.at_s >= 0.0)
        .map(|m| Marker { label: crate::text::escape_unsafe(&m.label.chars().take(MAX_LABEL).collect::<String>()), ..m })
        .take(MAX_MARKERS)
        .collect();
    out.sort_by(|a, b| a.at_s.total_cmp(&b.at_s));
    out
}

/// "01:58:12".
pub fn clock(at_s: f64) -> String {
    let s = at_s.max(0.0).round() as u64;
    format!("{:02}:{:02}:{:02}", s / 3600, s / 60 % 60, s % 60)
}

/// Chapters in Markdown, one line per marker with its time ("00:12:40 · Lifetimes"), for a class or a meeting's notes.
pub fn chapters_markdown(title: &str, markers: &[Marker]) -> String {
    let mut out = format!("# {title}\n\n");
    for m in markers {
        out.push_str(&format!("- {} · {}\n", clock(m.at_s), m.label));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn dir(name: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("cast-markers-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    #[test]
    fn markers_round_trip_next_to_the_recording_sorted() {
        let d = dir("rt");
        let rec = d.join("Cast 2026-11-28.mp4");
        let ms = vec![Marker { at_s: 31.0, label: "Pergunta \"static\"".into() }, Marker { at_s: 12.5, label: "Abertura".into() }];
        std::fs::write(&rec, b"the recording").unwrap();
        let ino = std::os::unix::fs::MetadataExt::ino(&std::fs::metadata(&rec).unwrap());
        write(&rec, ino, &ms).unwrap();
        assert_eq!(sidecar(&rec), d.join("Cast 2026-11-28.mp4.marcadores.json"));
        let back = read(&rec);
        assert_eq!(back.iter().map(|m| m.at_s).collect::<Vec<_>>(), vec![12.5, 31.0]);
        // written again whole, no temporary file left
        write(&rec, ino, &back[..1]).unwrap();
        assert_eq!(read(&rec).len(), 1);
        assert_eq!(std::fs::read_dir(&d).unwrap().count(), 2, "the recording and its markers, no temporary file");
        std::fs::remove_dir_all(&d).unwrap();
    }

    /// Markers of a recording that had this name before (deleted, replaced) are not shown as the new one's.
    #[test]
    fn markers_of_another_file_at_the_name_are_not_this_ones() {
        use std::os::unix::fs::MetadataExt;
        let d = dir("ino");
        let rec = d.join("a.mp4");
        std::fs::write(&rec, b"old").unwrap();
        let old_ino = std::fs::metadata(&rec).unwrap().ino();
        write(&rec, old_ino, &[Marker { at_s: 1.0, label: "old".into() }]).unwrap();
        assert_eq!(read(&rec).len(), 1);
        // a new recording at the same name (a new file: another inode)
        let tmp = d.join(".a.new");
        std::fs::write(&tmp, b"new").unwrap();
        std::fs::rename(&tmp, &rec).unwrap();
        assert!(read(&rec).is_empty(), "the old recording's chapters are not shown");
        std::fs::remove_dir_all(&d).unwrap();
    }

    #[test]
    fn a_strange_file_gives_no_markers() {
        let d = dir("bad");
        let rec = d.join("a.mp4");
        std::fs::write(sidecar(&rec), "not json").unwrap();
        assert!(read(&rec).is_empty());
        let body = format!(r#"{{"marcadores":[{{"at_s":-1,"label":"x"}},{{"at_s":2,"label":"ok{}"}}]}}"#, '\u{202e}');
        std::fs::write(sidecar(&rec), body).unwrap();
        let m = read(&rec);
        assert_eq!(m.len(), 1, "negative times are dropped");
        assert!(!m[0].label.contains('\u{202e}'), "invisible characters are not shown as is");
        std::fs::remove_dir_all(&d).unwrap();
    }

    #[test]
    fn chapters_read_like_a_list_of_times() {
        let md = chapters_markdown("Aula 42", &[Marker { at_s: 760.0, label: "Lifetimes".into() }]);
        assert_eq!(md, "# Aula 42\n\n- 00:12:40 · Lifetimes\n");
    }
}
