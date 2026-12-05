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
    write_with(recording, ino, markers, |f, body| f.write_all(body), |f| f.sync_all())
}

/// [`write`], with how the list goes into its temporary file (`put`) and how that is synced (the tests: a full disk).
/// What failed is cleaned up: a temporary file not fully written goes; one fully written whose sync or rename failed
/// stays (the whole list: the recovery adopts it once this process is gone, if no later write did better), and the next
/// write starts over (round 36: a failed write left an empty temporary file behind).
fn write_with(
    recording: &Path,
    ino: u64,
    markers: &[Marker],
    put: impl FnOnce(&mut std::fs::File, &[u8]) -> io::Result<()>,
    sync: impl FnOnce(&std::fs::File) -> io::Result<()>,
) -> io::Result<()> {
    let target = sidecar(recording);
    let mut tmp_name = std::ffi::OsString::from(".");
    tmp_name.push(target.file_name().unwrap_or_default());
    tmp_name.push(format!(".{}.tmp", std::process::id()));
    let tmp = target.with_file_name(tmp_name);
    let _ = std::fs::remove_file(&tmp);
    let body = serde_json::to_vec_pretty(&serde_json::json!({ "ino": ino, "marcadores": markers })).map_err(io::Error::other)?;
    let mut f = std::fs::OpenOptions::new().write(true).create_new(true).mode(0o600).custom_flags(libc::O_NOFOLLOW).open(&tmp)?;
    if let Err(e) = put(&mut f, &body) {
        drop(f);
        let _ = std::fs::remove_file(&tmp);
        return Err(e);
    }
    sync(&f)?;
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

/// The markers a write left in its temporary file (`.<file>.marcadores.json.<pid>.tmp`) when the process ended while
/// its disk held the write (round 35: SIGTERM with a stuck disk lost them): ours, so for each recording in `dir`, the
/// newest list for the recording at that name (the most markers: a list only grows) takes the markers file's place if
/// it holds more than it; the others go (superseded, or for a file no longer at that name, or unreadable). A temporary
/// file of a process still alive is left alone (it may be writing it now). How many lists were adopted.
pub fn adopt_leftovers_in(dir: &Path) -> usize {
    use std::os::unix::fs::MetadataExt;
    // per recording's name: each temporary file, and what it holds if it reads (the inode it is for, how many markers)
    type Leftover = (PathBuf, Option<(u64, usize)>);
    let mut by_recording: std::collections::BTreeMap<String, Vec<Leftover>> = Default::default();
    // SAFETY: getuid has no preconditions
    let me = unsafe { libc::getuid() };
    for e in std::fs::read_dir(dir).into_iter().flatten().flatten() {
        let name = e.file_name().to_string_lossy().to_string();
        // ".<recording>.marcadores.json.<pid>.tmp"
        let Some(rest) = name.strip_prefix('.').and_then(|n| n.strip_suffix(".tmp")) else { continue };
        let Some((sidecar_name, pid)) = rest.rsplit_once('.') else { continue };
        let Some(recording) = sidecar_name.strip_suffix(".marcadores.json") else { continue };
        let Ok(pid) = pid.parse::<i32>() else { continue };
        let Ok(meta) = std::fs::symlink_metadata(e.path()) else { continue };
        // SAFETY: kill with signal 0 only asks whether the process exists; errno is read right after it
        let alive = pid > 0 && unsafe { libc::kill(pid, 0) == 0 || *libc::__errno_location() == libc::EPERM };
        if !meta.is_file() || meta.uid() != me || alive {
            continue;
        }
        let parsed = (meta.len() <= MAX_FILE)
            .then(|| std::fs::read_to_string(e.path()).ok())
            .flatten()
            .and_then(|t| serde_json::from_str::<serde_json::Value>(&t).ok())
            .and_then(|v| Some((v.get("ino")?.as_u64()?, v.get("marcadores")?.as_array()?.len())));
        by_recording.entry(recording.to_string()).or_default().push((e.path(), parsed));
    }
    let mut adopted = 0;
    for (recording, leftovers) in by_recording {
        let rec = dir.join(&recording);
        let ino = std::fs::metadata(&rec).map(|m| m.ino()).ok();
        let have = read(&rec).len();
        // the newest list for the file at that name, if it holds more than the markers file
        let best = leftovers
            .iter()
            .filter(|(_, p)| p.is_some_and(|(i, n)| Some(i) == ino && n > have))
            .max_by_key(|(_, p)| p.map(|(_, n)| n))
            .map(|(path, _)| path.clone());
        if let Some(best) = &best {
            if std::fs::rename(best, sidecar(&rec)).is_ok() {
                adopted += 1;
            }
        }
        for (path, _) in &leftovers {
            if Some(path) != best.as_ref() {
                let _ = std::fs::remove_file(path);
            }
        }
    }
    adopted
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

    /// A write that failed leaves no empty or half temporary file (round 36: a full disk left a 0-byte one); one whose
    /// list was all written but whose sync failed keeps it, whole, for the recovery; the markers file is untouched.
    #[test]
    fn a_failed_write_leaves_only_a_whole_list_behind() {
        use std::os::unix::fs::MetadataExt;
        let d = dir("failed");
        let rec = d.join("a.mp4");
        std::fs::write(&rec, b"the recording").unwrap();
        let ino = std::fs::metadata(&rec).unwrap().ino();
        let m = |n: usize| (0..n).map(|k| Marker { at_s: k as f64, label: format!("m{k}") }).collect::<Vec<_>>();
        write(&rec, ino, &m(1)).unwrap();
        let tmps = || {
            std::fs::read_dir(&d)
                .unwrap()
                .flatten()
                .map(|e| e.file_name().to_string_lossy().to_string())
                .filter(|n| n.ends_with(".tmp"))
                .collect::<Vec<_>>()
        };
        let full = || io::Error::from_raw_os_error(libc::ENOSPC);
        // nothing written
        assert!(write_with(&rec, ino, &m(2), |_, _| Err(full()), |_| Ok(())).is_err());
        assert!(tmps().is_empty(), "{:?}", tmps());
        // half of it
        assert!(write_with(&rec, ino, &m(2), |f, body| f.write_all(&body[..body.len() / 2]).and(Err(full())), |_| Ok(())).is_err());
        assert!(tmps().is_empty(), "{:?}", tmps());
        assert_eq!(read(&rec).len(), 1, "the markers file untouched");
        // all of it, the sync failed: kept whole
        assert!(write_with(&rec, ino, &m(3), |f, body| f.write_all(body), |_| Err(io::Error::from_raw_os_error(libc::EIO))).is_err());
        let left = tmps();
        assert_eq!(left.len(), 1, "{left:?}");
        let v: serde_json::Value = serde_json::from_slice(&std::fs::read(d.join(&left[0])).unwrap()).unwrap();
        assert_eq!(v["marcadores"].as_array().map(Vec::len), Some(3));
        // the next write starts over
        write(&rec, ino, &m(3)).unwrap();
        assert!(tmps().is_empty());
        assert_eq!(read(&rec).len(), 3);
        let _ = std::fs::remove_dir_all(&d);
    }

    /// What a write left behind when its process ended with the disk holding it (round 35) is adopted: the newest
    /// list for the recording at that name takes the markers file's place; a list for a file no longer at that name, a
    /// shorter one and an unreadable one go; a temporary file of a process still alive is left alone.
    #[test]
    fn markers_left_by_a_stuck_write_are_adopted() {
        use std::os::unix::fs::MetadataExt;
        let d = dir("leftovers");
        let rec = d.join("a.mp4");
        std::fs::write(&rec, b"the recording").unwrap();
        let ino = std::fs::metadata(&rec).unwrap().ino();
        let m = |n: usize| (0..n).map(|k| Marker { at_s: k as f64, label: format!("m{k}") }).collect::<Vec<_>>();
        write(&rec, ino, &m(1)).unwrap();
        // a process that ended (its pid free now)
        let mut child = std::process::Command::new("true").spawn().unwrap();
        let dead = child.id();
        child.wait().unwrap();
        let tmp = |pid: u32, n: usize, for_ino: u64| {
            let p = d.join(format!(".a.mp4.marcadores.json.{pid}.tmp"));
            std::fs::write(&p, serde_json::to_vec(&serde_json::json!({"ino": for_ino, "marcadores": m(n)})).unwrap()).unwrap();
            p
        };
        let newest = tmp(dead, 3, ino);
        let older = d.join(format!(".a.mp4.marcadores.json.{}.tmp", dead + 100_000));
        std::fs::write(&older, serde_json::to_vec(&serde_json::json!({"ino": ino, "marcadores": m(2)})).unwrap()).unwrap();
        let other_file = d.join(format!(".a.mp4.marcadores.json.{}.tmp", dead + 100_001));
        std::fs::write(&other_file, serde_json::to_vec(&serde_json::json!({"ino": ino + 1, "marcadores": m(9)})).unwrap()).unwrap();
        let torn = d.join(format!(".a.mp4.marcadores.json.{}.tmp", dead + 100_002));
        std::fs::write(&torn, b"{\"ino\": 1, \"marcad").unwrap();
        let alive = tmp(std::process::id(), 7, ino);
        assert_eq!(adopt_leftovers_in(&d), 1);
        assert_eq!(read(&rec).len(), 3, "the newest list for this file");
        assert!(!newest.exists() && !older.exists() && !other_file.exists() && !torn.exists(), "the others went");
        assert!(alive.exists(), "a process still alive may be writing it");
        // nothing more to adopt: nothing changes; a list shorter than the markers file's is never adopted (it goes)
        let _ = std::fs::remove_file(&alive);
        assert_eq!(adopt_leftovers_in(&d), 0);
        assert_eq!(read(&rec).len(), 3);
        let shorter = tmp(dead, 2, ino);
        assert_eq!(adopt_leftovers_in(&d), 0);
        assert_eq!(read(&rec).len(), 3, "a shorter list took its place");
        assert!(!shorter.exists());
        let _ = std::fs::remove_dir_all(&d);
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
