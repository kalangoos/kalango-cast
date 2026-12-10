//! The OpenTimelineIO project of a recording (`.otio`, among "Outros editores (arquivo de projeto)" in "Pós-gravação",
//! and what FilmCraft opens when it is chosen): a timeline another editor opens, the media pointed at where it is
//! (`file://` URLs): never re-encoded.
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
//! [`otio`] is pure (a [`Timeline`] in, text out); [`gather`] reads the files and copies the sound tracks (off the GTK
//! thread). The other editors' files are [`crate::project_export`]'s.

use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use cast_core::{tr, trf};
use serde_json::{json, Value};

use crate::project_export::{file_url, main_recording, media_of, nominal_fps, place_markers, shown, Media, FALLBACK_RATE};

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
pub struct Timeline {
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

impl Timeline {
    /// The frames of `m` that the project plays: never past the picture's end (a sound may last a little longer).
    fn played(&self, m: &Media) -> u64 {
        if self.main.video.is_some() {
            m.frames.min(self.main.frames)
        } else {
            m.frames
        }
    }
}

/// The file sound track `k` (from 0) of the recording at `path`, named `name`, is copied to, beside it:
/// `<name> · faixa 2 microfone.mp4` (renamed and removed with it).
pub fn track_file(path: &Path, k: usize, name: &str) -> PathBuf {
    let stem = path.file_stem().map(|n| n.to_string_lossy().to_string()).unwrap_or_default();
    let name: String = name.to_lowercase().chars().map(|c| if c == '/' || c.is_control() { '_' } else { c }).collect();
    path.with_file_name(format!("{stem} · {} {} {name}.mp4", tr("track"), k + 1))
}

/// Whether `path` is a sound track copied for a project ([`track_file`]: `<name> · faixa 2 microfone.mp4`, named in this
/// language or in English).
pub fn is_track_file(path: &Path) -> bool {
    let stem = path.file_stem().map(|n| n.to_string_lossy().to_string()).unwrap_or_default();
    [tr("track"), "track"].iter().any(|word| {
        let mark = format!(" · {word} ");
        stem.match_indices(&mark).any(|(i, _)| {
            let after = &stem[i + mark.len()..];
            let digits = after.bytes().take_while(u8::is_ascii_digit).count();
            digits > 0 && after[digits..].starts_with(' ')
        })
    })
}

/// Sound track `k` of the recording at `path` (read as `info`) in a file of its own at `to`: the one there when it is
/// that copy already (a file of ours, not a link, with that one sound, as many packets, to the same end), else copied
/// anew, written whole beside it and renamed over it. It has the recording's time (a list of recordings, newest first,
/// shows it with its recording, not above it).
fn copied(path: &Path, info: &cast_mux::inspect::Inspection, k: usize, to: &Path, fps: u32, made: &mut Made) -> Result<Media, String> {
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
    made.0.push(to.to_path_buf());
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

/// [`gather_made`], keeping what it made (the tests' reading of a project).
#[cfg(test)]
pub fn gather(path: &Path) -> Result<Timeline, String> {
    gather_made(path).map(|(t, made)| {
        made.keep();
        t
    })
}

/// The files a project's [`gather_made`] made beside its recording (the sound tracks it copied this time; never one that was
/// there already): removed when this is dropped, unless [`Made::keep`] — the person cancelled, or the project file could
/// not be written, and nothing they did not ask for stays.
#[derive(Debug, Default)]
pub struct Made(Vec<PathBuf>);

impl Made {
    /// They stay (the project that points at them was written).
    pub fn keep(mut self) {
        self.0.clear();
    }

    #[cfg(test)]
    pub fn files(&self) -> &[PathBuf] {
        &self.0
    }
}

impl Drop for Made {
    fn drop(&mut self) {
        for f in self.0.drain(..) {
            let _ = std::fs::remove_file(f);
        }
    }
}

/// Reads a recording (and the files beside it) as a project: its picture, markers and sound, each sound track in a file
/// of its own ([`Track`]): the mix copied from it ([`track_file`]), each source from its ISO file (`<name> · ISO
/// <sound>.mp4`, the recorder's names) when there is one for each, else copied from it too; and each source of the scene
/// recorded alone ([`pictures_beside`]). A file of one sound (an ISO file) is that sound; a source's picture alone (a
/// video ISO file) is its recording's project. A format's file (`<name> · 9x16.mp4`) or an ISO file without markers of
/// its own takes its recording's.
/// Also the files it made ([`Made`]; removed if it fails halfway, as when the [`Made`] is dropped).
pub fn gather_made(path: &Path) -> Result<(Timeline, Made), String> {
    let mut made = Made::default();
    let t = gather_into(path, &mut made)?;
    Ok((t, made))
}

fn gather_into(path: &Path, made: &mut Made) -> Result<Timeline, String> {
    let read =
        |p: &Path| cast_mux::inspect::inspect_file(p).map_err(|e| trf("Could not read {file}: {why}", &[("file", shown(p)), ("why", e.to_string())]));
    let info = read(path)?;
    if !info.is_ours() || info.tracks.iter().all(|t| t.samples == 0) {
        return Err(trf("{file} has no picture or sound recorded by Kalango Cast: there is nothing to put in a project.", &[("file", shown(path))]));
    }
    // a source's picture alone: the recording it is part of (with it, and every other source, beside its picture)
    if info.video().is_some() && info.audio().next().is_none() && path.file_stem().is_some_and(|s| s.to_string_lossy().contains(" · ISO ")) {
        if let Some(owner) = main_recording(path) {
            return gather_into(&owner, made);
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
            copied(path, &info, k, &track_file(path, k, &s.name), fps, made)?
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
    Ok(Timeline { name: main.name(), fps, markers: place_markers(&marks, fps, main.frames), main, sounds, pictures })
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

/// OpenTimelineIO (the JSON of `.otio`: `Timeline.1`, `Stack.1`, `Track.1`, `Clip.2`, `ExternalReference.1`,
/// `Marker.2`): the picture on a video track, each source's picture alone on a video track above it, turned off, each
/// sound on an audio track of its own from its own file, the ones not played turned off (the track's `enabled`: the mix
/// plays; its sources, the same sounds, are there for editing), the markers on the recording's clip (on the first
/// sound's without a picture).
pub fn otio(p: &Timeline) -> String {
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::project_export::tests::{every_track_enabled, folder, labels, mark, media, record, url_path, DIR, STEM};
    use crate::project_export::Sound;
    use std::os::unix::ffi::OsStrExt;

    /// A recording of `frames` at 30 fps from before the mix, with two sounds, each in a file of its own (its ISO file
    /// with `iso`, a little longer than the picture; a copy otherwise), both played, `n` markers spread over it.
    fn project(n: usize, iso: bool, video: bool, frames: u64) -> Timeline {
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
        Timeline { name: STEM.into(), fps: 30, main, sounds, markers, pictures: Vec::new() }
    }

    /// The same, a scene's recording with each of its sources alone in a file of its own (a little longer than the
    /// picture; one of another size), off.
    fn with_pictures(mut p: Timeline) -> Timeline {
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
    fn project_with_mix(n: usize, iso: bool, video: bool, frames: u64) -> Timeline {
        let mut p = project(n, iso, video, frames);
        p.main.sounds.insert(0, Sound { name: "Mistura".into(), channels: 2 });
        p.main.mix = true;
        p.sounds.iter_mut().for_each(|t| t.on = false);
        let mix = track_file(&p.main.path, 0, "Mistura");
        p.sounds.insert(0, Track { name: "Mistura".into(), media: media(&mix.to_string_lossy(), false, &["Mistura"], frames), on: true });
        p
    }

    /// A file of one sound alone (an ISO file chosen in the list): that sound, from that very file, played.
    fn sound_alone(n: usize, frames: u64) -> Timeline {
        let mut p = project(n, false, false, frames);
        p.main.sounds.truncate(1);
        p.sounds = vec![Track { name: p.main.sounds[0].name.clone(), media: p.main.clone(), on: true }];
        p
    }

    /// The names of the clips an editor plays (`kind`: "Audio") or shows ("Video") when it opens `text`: every clip of
    /// that kind not turned off, by its name.
    fn plays(kind: &str, text: &str) -> Vec<String> {
        let v: Value = serde_json::from_str(text).unwrap();
        v["tracks"]["children"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|t| t["kind"] == kind && t["enabled"] == true)
            .flat_map(|t| t["children"].as_array().unwrap().iter().filter(|c| c["enabled"] == true).map(|c| c["name"].as_str().unwrap().to_string()))
            .collect()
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
    fn check_otio(text: &str, p: &Timeline) {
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

    fn check_all(p: &Timeline) {
        let text = otio(p);
        check_otio(&text, p);
        // it plays what the project says, each sound once, and shows the recording's picture alone (each source's
        // picture is in it)
        let want: Vec<String> = p.sounds.iter().filter(|s| s.on).map(|s| s.name.clone()).collect();
        let picture: Vec<String> = p.main.video.iter().map(|_| p.main.name()).collect();
        assert_eq!(plays("Audio", &text), want, "what plays as it opens");
        assert_eq!(plays("Video", &text), picture, "what shows as it opens");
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

    /// Marks every few seconds of a two-hour class, and the largest the engine keeps: on the frame grid, exactly.
    #[test]
    fn long_recordings_and_many_markers() {
        let mut p = project(cast_core::markers::MAX_MARKERS, true, true, 48 * 3600 * 60);
        p.fps = 60;
        p.markers = (0..cast_core::markers::MAX_MARKERS as u64).map(|k| (k * 10_368, format!("m{k}"))).collect();
        check_all(&p);
        assert!(otio(&p).contains("10357632.0"), "the last marker's frame, exactly");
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
        let d = folder("otio-gather");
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

    /// F16: the sound tracks copied for a project go when it is not written (the person cancelled the dialog, or the
    /// file could not be saved): only those made this time; ones there already (a project saved before) stay.
    #[test]
    fn what_a_project_made_goes_unless_it_is_written() {
        let d = folder("otio-made");
        let sounds = ["Mistura", "Área de trabalho", "Microfone"];
        let main = d.join("Gravação feita.mp4");
        record(&main, Some(30), &sounds, 3);
        let tracks: Vec<PathBuf> = (0..3).map(|k| track_file(&main, k, sounds[k])).collect();
        // cancelled: what was made goes
        let (_, made) = gather_made(&main).unwrap();
        assert_eq!(made.files(), tracks.as_slice());
        assert!(tracks.iter().all(|t| t.exists()));
        drop(made);
        assert!(tracks.iter().all(|t| !t.exists()), "nothing the person did not ask for stays");
        // written: they stay; asked again, nothing is made (they are there), and a cancel then removes none of them
        let (_, made) = gather_made(&main).unwrap();
        made.keep();
        assert!(tracks.iter().all(|t| t.exists()));
        let (_, again) = gather_made(&main).unwrap();
        assert!(again.files().is_empty());
        drop(again);
        assert!(tracks.iter().all(|t| t.exists()), "a project saved before keeps its tracks");
        // the project file through Kind::export_made: the same
        tracks.iter().for_each(|t| std::fs::remove_file(t).unwrap());
        let (_, made) = crate::project_export::Kind::Otio.export_made(&main).unwrap();
        assert_eq!(made.files().len(), 3);
        drop(made);
        assert!(tracks.iter().all(|t| !t.exists()));
        let (_, none) = crate::project_export::Kind::Resolve.export_made(&main).unwrap();
        assert!(none.files().is_empty(), "the other editors' files copy nothing");
    }

    /// What is not a recording of ours, or holds nothing, is said, never exported as an empty project.
    #[test]
    fn nothing_to_export_is_said() {
        let d = folder("otio-nothing");
        let other = d.join("other.mp4");
        std::fs::write(&other, b"\0\0\0\x10ftypisom\0\0\0\0").unwrap();
        assert!(gather(&other).unwrap_err().contains("other.mp4"));
        assert!(gather(&d.join("missing.mp4")).is_err());
        let empty = d.join("empty.mp4");
        record(&empty, Some(30), &[], 0);
        assert!(gather(&empty).is_err());
    }
}
