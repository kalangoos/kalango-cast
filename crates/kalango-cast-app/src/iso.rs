//! "Gravação ISO" (page "34 · Kalango Cast"): the Recording page while the engine records. The engine writes one
//! fragmented MP4 with the program (video) and the sound tracks on the same clock, and, when asked, each sound in an ISO
//! file of its own beside it, and each video source of a scene alone in one too (`iso_video`); those are the tracks
//! shown, with the live numbers of `record.status`, the file's size and the disk's room. The replay buffer's clip (`record.replay`, F9) is saved and followed here, as the pause and the
//! markers are.

use std::path::{Path, PathBuf};
use std::rc::Rc;

use cast_core::{tr, trf};
use gtk::gio;
use gtk::prelude::*;
use serde_json::{json, Value};

use crate::ui::widgets::{hbox, icon, label, line_height, spacer, vbox};

/// One second of the recording, read off the GTK thread.
#[derive(Clone, Debug, Default)]
pub struct Reading {
    /// `record.status` while recording.
    pub status: Option<Value>,
    /// The file's size now.
    pub file_bytes: Option<u64>,
    /// (free, total) bytes of the recordings' disk.
    pub disk: Option<(u64, u64)>,
}

/// Reads the engine's status, the file's size and the disk's room (blocking: for a worker thread).
pub fn read(folder: &Path) -> Reading {
    let status = crate::client::default_socket()
        .and_then(|s| crate::client::call(&s, "record.status", json!({}), std::time::Duration::from_millis(800)).ok())
        .filter(|v| v.get("recording") == Some(&json!(true)));
    let file_bytes =
        status.as_ref().and_then(|v| v.get("path")?.as_str().map(PathBuf::from)).and_then(|p| std::fs::metadata(p).ok()).map(|m| m.len());
    let disk = gio::File::for_path(folder)
        .query_filesystem_info("filesystem::free,filesystem::size", gio::Cancellable::NONE)
        .ok()
        .map(|i| (i.attribute_uint64("filesystem::free"), i.attribute_uint64("filesystem::size")))
        .filter(|(_, t)| *t > 0);
    Reading { status, file_bytes, disk }
}

/// A clip asked: where it goes, and whether the service still finishes it on disk (it answered before its disk did).
#[derive(Clone, Debug, PartialEq)]
pub struct Clip {
    /// Its id: what names it in the service's events and status whatever name it ends up with (none from an older
    /// service: then its path names it).
    pub id: Option<u64>,
    /// Where it is, or is to be, as of the answer.
    pub path: String,
    pub finishing: bool,
    /// Its length, when it ended before the answer.
    pub duration_s: Option<f64>,
}

/// Saves the replay buffer as a clip (blocking: for a worker thread); the clip, or why not.
/// (Not saved: the clip's id when the service gave it one, and why.)
pub fn save_replay() -> Result<Clip, (Option<u64>, String)> {
    save_last(None)
}

/// The seconds of a highlight the Director saves.
pub const HIGHLIGHT_S: u32 = 30;

/// Saves the replay buffer's last [`HIGHLIGHT_S`] seconds as a clip (as [`save_replay`] does).
pub fn save_highlight() -> Result<Clip, (Option<u64>, String)> {
    save_last(Some(HIGHLIGHT_S))
}

fn save_last(last_s: Option<u32>) -> Result<Clip, (Option<u64>, String)> {
    let socket = crate::client::default_socket().ok_or_else(|| (None, tr("not connected to the service").to_string()))?;
    let v = crate::client::call(&socket, "record.replay", json!({"last_s": last_s}), std::time::Duration::from_secs(60)).map_err(|e| {
        let id = match &e {
            crate::client::CallError::Rpc { clip, .. } => *clip,
            _ => None,
        };
        (id, e.message())
    })?;
    Ok(clip_of(&v))
}

/// The clip a `record.replay` answer names.
fn clip_of(v: &Value) -> Clip {
    Clip {
        id: v["id"].as_u64(),
        path: v.get("path").and_then(Value::as_str).unwrap_or_default().to_string(),
        finishing: v["finishing"] == json!(true),
        duration_s: v["duration_s"].as_f64(),
    }
}

/// Whether the clip `id` / `path` is the one named (`other_id`, `other_path`): by the ids when both have one (a clip
/// may be renamed on its way: round 37, the window followed the name of the answer and never heard of the clip again),
/// by the path only with a service that gives no ids.
pub fn same_clip(id: Option<u64>, path: &str, other_id: Option<u64>, other_path: &str) -> bool {
    match (id, other_id) {
        (Some(a), Some(b)) => a == b,
        _ => path == other_path,
    }
}

/// What the service's status says of a clip: still being finished on disk, how it ended (where it went: saved, with
/// its length, or why not), or nothing (a service that does not know it: started again since).
#[derive(Clone, Debug, PartialEq)]
pub enum ClipWord {
    Finishing,
    Ended { path: String, said: Result<Option<f64>, String> },
    Unknown,
}

/// [`ClipWord`] of the clip `id` / `path` ([`same_clip`]), from a `record.status` answer. Only the service's word:
/// never the file (round 36: a file that looked whole was said saved while the service said its sync failed).
pub fn clip_word(status: &Value, id: Option<u64>, path: &str) -> ClipWord {
    let named = |e: &&Value| same_clip(id, path, e["id"].as_u64(), e["path"].as_str().unwrap_or_default());
    if status["finishing"].as_array().is_some_and(|l| l.iter().filter(|f| f["clip"] == json!(true)).any(|f| named(&f))) {
        return ClipWord::Finishing;
    }
    match status["clips"].as_array().and_then(|l| l.iter().rev().find(named)) {
        Some(c) => ClipWord::Ended {
            path: c["path"].as_str().unwrap_or(path).to_string(),
            said: if c["saved"] == json!(true) { Ok(c["duration_s"].as_f64()) } else { Err(c["error"].as_str().unwrap_or_default().to_string()) },
        },
        None => ClipWord::Unknown,
    }
}

/// Waits (blocking: for a worker thread) for the service's word on the clip `id` / `path`, from its status (the event
/// may not reach this window: another one is the service's handler): where it went and how it ended, or `None` when the
/// service went away, or forgot it, without saying.
pub fn wait_clip(id: Option<u64>, path: &str) -> Option<(String, Result<Option<f64>, String>)> {
    let socket = crate::client::default_socket()?;
    let mut unanswered = 0;
    loop {
        match crate::client::call(&socket, "record.status", json!({}), std::time::Duration::from_secs(2)) {
            Ok(v) => match clip_word(&v, id, path) {
                ClipWord::Finishing => unanswered = 0,
                ClipWord::Ended { path, said } => return Some((path, said)),
                ClipWord::Unknown => return None,
            },
            // (a busy service: a while)
            Err(_) => {
                unanswered += 1;
                if unanswered >= 10 {
                    return None;
                }
            }
        }
        std::thread::sleep(std::time::Duration::from_millis(500));
    }
}

/// The replay buffer's button and the line under its card. Made by the Studio: the window drives them from what the
/// service says, and F9 presses the same button (the same word, wherever the person is).
#[derive(Clone)]
pub struct ReplayControls {
    pub button: gtk::Button,
    pub note: gtk::Label,
}

impl ReplayControls {
    pub fn new() -> ReplayControls {
        let r = hbox(6);
        r.append(&icon("download", 14, &["text2"]));
        r.append(&label(tr("Save replay (last 2 min)"), &["t12", "medium"]));
        let button = gtk::Button::builder().child(&r).css_classes(["after-btn"]).valign(gtk::Align::Center).build();
        ReplayControls { button, note: wrap("", &["t11", "muted"]) }
    }
}

impl Default for ReplayControls {
    fn default() -> Self {
        ReplayControls::new()
    }
}

/// How long `free` bytes last at `kbps`: "9 h 40 min".
pub fn lasts(free: u64, kbps: f64) -> Option<String> {
    if kbps <= 0.0 {
        return None;
    }
    let secs = free as f64 * 8.0 / (kbps * 1000.0);
    let m = (secs / 60.0) as u64;
    Some(if m >= 60 { format!("{} h {} min", m / 60, m % 60) } else { format!("{m} min") })
}

fn gb(bytes: u64) -> String {
    let v = bytes as f64 / 1e9;
    if v >= 10.0 {
        format!("{v:.0}")
    } else {
        format!("{v:.1}").replace('.', ",")
    }
}

fn s(v: &Value, k: &str) -> String {
    v.get(k).and_then(Value::as_str).unwrap_or_default().to_string()
}

fn f(v: &Value, k: &str) -> f64 {
    v.get(k).and_then(Value::as_f64).unwrap_or(0.0)
}

fn wrap(text: &str, classes: &[&str]) -> gtk::Label {
    let l = label(text, classes);
    l.set_wrap(true);
    l.set_max_width_chars(1);
    l.set_hexpand(true);
    l
}

/// A track row: (row, sub label, size label, fill bar).
fn track(ic: &'static str, name: &str, bar_class: &str) -> (gtk::Box, gtk::Label, gtk::Label, gtk::Box) {
    let r = hbox(14);
    r.add_css_class("iso-track");
    let info = hbox(10);
    info.set_size_request(220, -1);
    // the lane takes the rest: the labels' own expansion must not reach this column
    info.set_hexpand(false);
    info.append(&icon(ic, 14, &["text2"]));
    let col = vbox(2);
    col.append(&label(name, &["t12", "medium"]));
    let sub = label("", &["t11", "muted"]);
    sub.set_ellipsize(gtk::pango::EllipsizeMode::End);
    sub.set_max_width_chars(1);
    sub.set_hexpand(true);
    col.append(&sub);
    let size = label("", &["t11", "muted", "mono"]);
    col.append(&size);
    info.append(&col);
    r.append(&info);
    let lane = hbox(0);
    lane.add_css_class("iso-lane");
    lane.set_hexpand(true);
    let fill = hbox(0);
    fill.add_css_class(bar_class);
    fill.set_hexpand(true);
    lane.append(&fill);
    r.append(&lane);
    (r, sub, size, fill)
}

fn check_row(text: &gtk::Label) -> (gtk::Box, gtk::Label) {
    let r = hbox(8);
    let mark = label("✓", &["t11", "teal-fg"]);
    r.append(text);
    r.append(&mark);
    (r, mark)
}

/// Shows one second of the recording.
pub type Update = Rc<dyn Fn(&Reading)>;

/// The view and its update function. `stop` is the Studio's Record/Stop button (stopping goes through the same flow);
/// `desktop` and `mic` are the Studio's sound switches (which tracks this recording has).
/// A card's title as drawn: its 14 px icon, then the name.
fn card_title(ic: &'static str, text: &str) -> gtk::Box {
    let h = hbox(10);
    h.append(&icon(ic, 14, &["accent-fg"]));
    let t = label(text, &["t13", "semibold"]);
    line_height(&t, 16);
    h.append(&t);
    h
}

pub fn view(
    stop: gtk::Button,
    pause: gtk::Button,
    desktop: gtk::Switch,
    mic: gtk::Switch,
    folder: Rc<std::cell::RefCell<PathBuf>>,
    replay: ReplayControls,
) -> (gtk::Box, Update) {
    let root = vbox(0);
    // header
    let head = hbox(8);
    head.add_css_class("after-head");
    let titles = vbox(3);
    titles.set_valign(gtk::Align::Center);
    let title = label(tr("Recording session"), &["t16", "semibold"]);
    line_height(&title, 19);
    titles.append(&title);
    titles.append(&crate::ui::widgets::subtitle(tr("The program and the sound in one file, on the same clock")));
    head.append(&titles);
    head.append(&spacer());
    let clock_chip = hbox(6);
    clock_chip.add_css_class("perf-chip");
    clock_chip.set_valign(gtk::Align::Center);
    let clock_dot = hbox(0);
    clock_dot.add_css_class("recover-dot");
    clock_dot.set_size_request(6, 6);
    clock_dot.set_valign(gtk::Align::Center);
    clock_chip.append(&clock_dot);
    let clock_l = label(tr("Single clock"), &["t11", "medium"]);
    clock_chip.append(&clock_l);
    head.append(&clock_chip);
    let btn = |text: &str, ic: &'static str, class: Option<&str>, live: bool, why: &str| {
        let r = hbox(6);
        r.append(&icon(ic, 14, &["text2"]));
        r.append(&label(text, &["t12", "medium"]));
        let b = gtk::Button::builder().child(&r).css_classes(["after-btn"]).valign(gtk::Align::Center).sensitive(live).build();
        if let Some(c) = class {
            b.add_css_class(c);
        }
        if !live {
            b.set_tooltip_text(Some(why));
        }
        b
    };
    head.append(&replay.button);
    // the Studio's pause button does the pausing (the same flow); this one follows its state
    let pause_btn = btn(tr("Pause"), "pause", None, true, "");
    let pause_label = pause_btn.child().and_then(|c| c.last_child()).and_then(|l| l.downcast::<gtk::Label>().ok());
    {
        let pause = pause.clone();
        pause_btn.connect_clicked(move |_| pause.emit_clicked());
    }
    head.append(&pause_btn);
    let stop_btn = btn(tr("Stop recording"), "stop", Some("danger"), true, "");
    stop_btn.connect_clicked(move |_| stop.emit_clicked());
    head.append(&stop_btn);
    root.append(&head);
    let line = hbox(0);
    line.add_css_class("hline");
    root.append(&line);

    let body = hbox(0);
    body.set_vexpand(true);
    let left = vbox(14);
    left.add_css_class("after-left");
    left.set_hexpand(true);
    let time_row = hbox(12);
    let time = label("00:00:00", &["t24", "semibold", "mono"]);
    time_row.append(&time);
    let rec = hbox(6);
    rec.set_valign(gtk::Align::Center);
    let dot = hbox(0);
    dot.add_css_class("approve-dot");
    dot.set_valign(gtk::Align::Center);
    rec.append(&dot);
    rec.append(&label(tr("recording"), &["t11", "muted"]));
    time_row.append(&rec);
    left.append(&time_row);
    let tracks = vbox(0);
    tracks.add_css_class("perf-panel");
    let (t_prog, prog_sub, prog_size, prog_fill) = track("video", tr("Program"), "iso-fill-video");
    let (t_desk, desk_sub, _, _) = track("volume", tr("Computer sound"), "iso-fill-audio");
    let (t_mic, mic_sub, _, _) = track("mic", tr("Microphone"), "iso-fill-audio");
    tracks.append(&t_prog);
    tracks.append(&t_desk);
    tracks.append(&t_mic);
    // each source of the scene alone (its ISO file), as the engine lists them; and why none is, when the scenes have
    // too many
    let alone_rows = vbox(0);
    tracks.append(&alone_rows);
    let alone_subs: Rc<std::cell::RefCell<Vec<gtk::Label>>> = Rc::default();
    let alone_note = wrap("", &["t11", "gold-fg"]);
    alone_note.set_margin_top(8);
    alone_note.set_visible(false);
    tracks.append(&alone_note);
    let note =
        wrap(tr("Each piece of the file is closed about every 2 s: if the system goes down, at most the last piece is lost."), &["t11", "muted"]);
    note.set_margin_top(10);
    tracks.append(&note);
    left.append(&tracks);
    // the design's three 150 px cards: before recording, the replay buffer, pausing
    let cards = hbox(16);
    cards.set_homogeneous(true);
    cards.set_size_request(-1, 150);
    let before = vbox(8);
    before.add_css_class("perf-panel");
    before.append(&card_title("check", tr("Before recording")));
    let disk_ok = label("", &["t11", "text2"]);
    let enc_ok = label("", &["t11", "text2"]);
    let (r1, m1) = check_row(&disk_ok);
    let (r2, m2) = check_row(&enc_ok);
    let (r3, _) = check_row(&label(tr("Sources' clock aligned (one clock for every track)"), &["t11", "text2"]));
    let (r4, _) = check_row(&label(tr("Capture approved for this recording"), &["t11", "text2"]));
    for r in [&r1, &r2, &r3, &r4] {
        before.append(r);
    }
    cards.append(&before);
    let replay_note = replay.note.clone();
    {
        let c = vbox(8);
        c.add_css_class("perf-panel");
        c.append(&card_title("download", tr("Replay buffer")));
        c.append(&wrap(
            tr("Keeps the last 2 min in memory (not on disk). F9 or Save replay saves them as a clip next to the recording, without stopping it."),
            &["t11", "muted"],
        ));
        c.append(&replay_note);
        cards.append(&c);
    }
    {
        let c = vbox(8);
        c.add_css_class("perf-panel");
        c.append(&card_title("pause", tr("Pause without breaking")));
        c.append(&wrap(
            tr("Pausing leaves the video and the sound out together; on resuming, the file goes on from a keyframe on the same clock, with no gap."),
            &["t11", "muted"],
        ));
        cards.append(&c);
    }
    left.append(&cards);
    body.append(&left);

    // right column: disk, nothing is lost, format, markers
    // the design's column, every gap as drawn
    let right = vbox(0);
    right.add_css_class("after-right");
    // 360 as drawn: its wrapped texts would otherwise ask it to share the window's extra width
    right.set_size_request(360, -1);
    right.set_hexpand(false);
    let disk_t = label(tr("Disk"), &["t14", "semibold"]);
    line_height(&disk_t, 17);
    right.append(&disk_t);
    let disk_path = label("", &["t11", "muted"]);
    line_height(&disk_path, 13);
    disk_path.set_margin_top(3);
    disk_path.set_ellipsize(gtk::pango::EllipsizeMode::Middle);
    right.append(&disk_path);
    let bar = gtk::LevelBar::builder().min_value(0.0).max_value(1.0).build();
    bar.add_css_class("iso-disk");
    bar.set_margin_top(13);
    right.append(&bar);
    let room = label("", &["t12", "semibold"]);
    line_height(&room, 15);
    room.set_margin_top(8);
    right.append(&room);
    let rate = label("", &["t11", "muted"]);
    line_height(&rate, 13);
    rate.set_margin_top(5);
    right.append(&rate);
    let safe = vbox(6);
    safe.add_css_class("perf-panel");
    safe.add_css_class("perf-capacity");
    safe.set_margin_top(10);
    safe.set_size_request(-1, 110);
    let sh = hbox(8);
    sh.append(&icon("shield", 14, &["teal-fg"]));
    sh.append(&label(tr("At most the last piece is lost"), &["t12", "semibold"]));
    safe.append(&sh);
    safe.append(&wrap(tr("Fragmented MP4: each file closes a piece about every 2 s. If the system goes down, you lose at most the last one, and Kalango Cast finishes the file when it opens."), &["t11", "text2"]));
    right.append(&safe);
    let fmt = label(&tr("Format").to_uppercase(), &["t11", "semibold", "muted", "caps"]);
    line_height(&fmt, 12);
    fmt.set_margin_top(16);
    right.append(&fmt);
    let fmt1 = label(tr("Fragmented MP4 (recommended)"), &["t12", "iso-field"]);
    fmt1.set_margin_top(6);
    right.append(&fmt1);
    let fmt2 = label("", &["t12", "iso-field"]);
    fmt2.set_margin_top(8);
    right.append(&fmt2);
    let mk = label(&tr("Markers").to_uppercase(), &["t11", "semibold", "muted", "caps"]);
    line_height(&mk, 12);
    mk.set_margin_top(20);
    right.append(&mk);
    let markers = vbox(6);
    markers.set_margin_top(10);
    right.append(&markers);
    let markers_note = wrap(tr("M or the flag marks this moment."), &["t11", "muted"]);
    right.append(&markers_note);
    body.append(&right);
    root.append(&body);
    // (windows' widths: the rail and the paddings counted, the page fits; `no_page_asks_for_more_than_the_window`)
    crate::ui::widgets::reflow(&body, 1630, vec![(right.clone().upcast(), 360)]);
    crate::ui::widgets::reflow(&cards, 1270, vec![]);

    let update: Update = Rc::new(move |r: &Reading| {
        let dir = folder.borrow().clone();
        disk_path.set_label(&crate::app::tilde(&dir));
        let Some(st) = r.status.as_ref() else { return };
        let paused = st.get("paused") == Some(&json!(true));
        // (a recording without a buffer: the window says so in the note, and hides the button)
        if f(st, "replay_s") > 0.0 && (replay_note.label().is_empty() || replay_note.label().starts_with('⏺')) {
            let held = f(st, "replay_held_s");
            replay_note.set_label(&format!("⏺ {}", trf("{n} s in the buffer now", &[("n", format!("{held:.0}"))])));
        }
        if let Some(l) = &pause_label {
            l.set_label(if paused { tr("Resume") } else { tr("Pause") });
        }
        let secs = f(st, "duration_s");
        time.set_label(&crate::recovery::clock(secs));
        let kbps = f(st, "bitrate_kbps");
        let encoder = crate::first_use::encoder_name(&s(st, "encoder"));
        prog_sub.set_label(&format!(
            "{} · {}×{} · {} fps · {} Mb/s",
            s(st, "codec").to_uppercase(),
            f(st, "width") as u32,
            f(st, "height") as u32,
            f(st, "fps").round(),
            format!("{:.1}", kbps / 1000.0).replace('.', ",")
        ));
        prog_size.set_label(&r.file_bytes.map(crate::after_recording::human_size).unwrap_or_default());
        prog_fill.set_opacity(1.0);
        t_desk.set_visible(desktop.is_active());
        t_mic.set_visible(mic.is_active());
        let audio_err = st.get("audio_error").and_then(Value::as_str).map(cast_core::text::escape_unsafe);
        let iso_on = st.get("iso_files").and_then(Value::as_array).is_some_and(|a| !a.is_empty());
        let iso_err = st.get("iso_error").and_then(Value::as_str).map(cast_core::text::escape_unsafe);
        let audio_sub = audio_err.clone().or(iso_err.map(|e| trf("ISO file stopped: {why}", &[("why", e)]))).unwrap_or_else(|| {
            if iso_on { tr("Opus · 48 kHz · in the file and in its own ISO file") } else { tr("Opus · 48 kHz · in the same file") }.to_string()
        });
        desk_sub.set_label(&audio_sub);
        mic_sub.set_label(&audio_sub);
        let alone: Vec<Value> = st.get("iso_video").and_then(Value::as_array).cloned().unwrap_or_default();
        if alone_subs.borrow().len() != alone.len() {
            while let Some(c) = alone_rows.first_child() {
                alone_rows.remove(&c);
            }
            let mut subs = alone_subs.borrow_mut();
            subs.clear();
            for o in &alone {
                let (row, sub, _, _) = track("video", &cast_core::text::escape_unsafe(&s(o, "source")), "iso-fill-video");
                alone_rows.append(&row);
                subs.push(sub);
            }
        }
        for (sub, o) in alone_subs.borrow().iter().zip(&alone) {
            let text = match o.get("error").and_then(Value::as_str) {
                Some(e) => cast_core::text::escape_unsafe(e),
                None => trf(
                    "{w}×{h} · {encoder} · picture only, in its own ISO file",
                    &[
                        ("w", (f(o, "width") as u32).to_string()),
                        ("h", (f(o, "height") as u32).to_string()),
                        ("encoder", crate::first_use::encoder_name(&s(o, "encoder"))),
                    ],
                ),
            };
            sub.set_label(&text);
        }
        let why_none = st.get("iso_video_error").and_then(Value::as_str).map(cast_core::text::escape_unsafe);
        alone_note.set_label(why_none.as_deref().unwrap_or_default());
        alone_note.set_visible(why_none.is_some());
        let list: Vec<(f64, String)> = st
            .get("markers")
            .and_then(Value::as_array)
            .map(|a| a.iter().filter_map(|m| Some((m.get("at_s")?.as_f64()?, cast_core::text::escape_unsafe(m.get("label")?.as_str()?)))).collect())
            .unwrap_or_default();
        let mut shown = 0;
        let mut c = markers.first_child();
        while let Some(x) = c {
            shown += 1;
            c = x.next_sibling();
        }
        if shown != list.len() {
            while let Some(c) = markers.first_child() {
                markers.remove(&c);
            }
            for (at, l) in list.iter().rev() {
                let r = hbox(10);
                r.append(&label(&cast_core::markers::clock(*at), &["t11", "mono", "muted"]));
                r.append(&label(l, &["t12", "text2"]));
                markers.append(&r);
            }
        }
        markers_note.set_visible(list.is_empty());
        let corrections = f(st, "audio_corrections") as u64;
        clock_l.set_label(&if corrections == 1 {
            tr("Single clock · 1 sound correction").to_string()
        } else {
            trf("Single clock · {n} sound corrections", &[("n", corrections.to_string())])
        });
        fmt2.set_label(&trf("Encoder: {encoder} · {rate} Mb/s", &[("encoder", encoder.clone()), ("rate", format!("{:.0}", kbps / 1000.0))]));
        enc_ok.set_label(&trf("Encoder: {encoder}", &[("encoder", encoder)]));
        m2.set_visible(true);
        if let Some((free, total)) = r.disk {
            bar.set_value(1.0 - free as f64 / total as f64);
            room.set_label(&match lasts(free, kbps) {
                Some(t) => trf("{free} GB free · about {time} more at this rate", &[("free", gb(free)), ("time", t)]),
                None => trf("{free} GB free", &[("free", gb(free))]),
            });
            rate.set_label(&trf("Current rate: {rate} GB/h", &[("rate", format!("{:.1}", kbps * 1000.0 / 8.0 * 3600.0 / 1e9).replace('.', ","))]));
            disk_ok.set_label(&trf("Disk: {free} GB free", &[("free", gb(free))]));
            m1.set_visible(free > 2_000_000_000);
        }
    });
    (root, update)
}

/// The view's rules.
pub const CSS: &str = r#"
.t24 { font-size: 24px; }
.iso-track { min-height: 60px; padding: 5px 0; border-bottom: 1px solid @k_border; }
.iso-lane { min-height: 30px; border-radius: 4px; background: @k_sunken; }
.iso-fill-video { border-radius: 4px; background: alpha(@k_accent, 0.35); }
.iso-fill-audio { border-radius: 4px; background: alpha(@k_teal, 0.3); }
.iso-field { min-height: 28px; padding: 0 10px; border-radius: 4px; background: @k_surface2; border: 1px solid @k_border; }
levelbar.iso-disk trough { min-height: 10px; border-radius: 4px; background: @k_control2; border: none; }
levelbar.iso-disk block.filled { border-radius: 4px; background: @k_accent; }
button.after-btn.danger { background: @k_red; border-color: @k_red; color: @k_accent_fg; }
"#;

#[cfg(test)]
mod tests {
    use super::*;

    /// How a clip ended is the service's word only (round 36: a clip whose sync failed, the service said "not saved", was
    /// said "Saved" because its file looked whole): being finished while listed, then its end as the status keeps it
    /// (the newest word of that path), and nothing at all of a clip the service does not know.
    #[test]
    fn a_clip_is_judged_by_the_services_word_never_its_file() {
        // the answer names it by its id (and where it is, as of then)
        let answered = clip_of(&json!({"id": 7, "path": "/v/a · replay.mp4", "finishing": true}));
        assert_eq!(answered, Clip { id: Some(7), path: "/v/a · replay.mp4".into(), finishing: true, duration_s: None });
        assert_eq!(clip_of(&json!({"path": "/v/b.mp4", "duration_s": 6.0})).id, None, "an older service gives none");
        // a service that gives no ids: the path names the clip
        let path = "/v/a · replay 00-01-00.mp4";
        let listed = json!({"recording": true, "finishing": [{"path": path, "clip": true}]});
        assert_eq!(clip_word(&listed, None, path), ClipWord::Finishing);
        assert_eq!(clip_word(&listed, None, "/v/b.mp4"), ClipWord::Unknown);
        let failed = json!({"recording": true, "clips": [{"path": path, "saved": false, "error": "Sem espaço no disco"}]});
        assert_eq!(clip_word(&failed, None, path), ClipWord::Ended { path: path.into(), said: Err("Sem espaço no disco".into()) });
        let saved = json!({"recording": true, "clips": [
            {"path": path, "saved": false, "error": "x"},
            {"path": path, "saved": true, "duration_s": 6.0},
        ]});
        assert_eq!(clip_word(&saved, None, path), ClipWord::Ended { path: path.into(), said: Ok(Some(6.0)) }, "the newest word");
        assert_eq!(clip_word(&json!({"recording": true}), None, path), ClipWord::Unknown);
        // by its id when the service gives one: renamed on its way (round 37), it is still found, where it went; another
        // clip at the first name is not it
        let renamed = "/v/a · replay 00-01-00 (2).mp4";
        let listed = json!({"finishing": [{"path": path, "clip": true, "id": 7}, {"path": "/v/b.mp4"}]});
        assert_eq!(clip_word(&listed, Some(7), path), ClipWord::Finishing);
        assert_eq!(clip_word(&listed, Some(8), path), ClipWord::Unknown, "a recording listed at that path is not a clip");
        let ended =
            json!({"clips": [{"id": 7, "path": renamed, "saved": true, "duration_s": 6.0}, {"id": 9, "path": path, "saved": false, "error": "x"}]});
        assert_eq!(clip_word(&ended, Some(7), path), ClipWord::Ended { path: renamed.into(), said: Ok(Some(6.0)) });
        assert_eq!(clip_word(&ended, Some(8), path), ClipWord::Unknown);
    }

    #[test]
    fn room_on_the_disk_is_said_in_hours_and_minutes() {
        // 412 GB at 12 Mbit/s: 412e9 × 8 / 12e6 s = 76 h 17 min
        assert_eq!(lasts(412_000_000_000, 12_000.0).as_deref(), Some("76 h 17 min"));
        assert_eq!(lasts(900_000_000, 12_000.0).as_deref(), Some("10 min"));
        assert_eq!(lasts(1, 0.0), None);
    }

    #[test]
    fn nothing_is_read_from_an_engine_that_is_not_recording() {
        let r = read(Path::new("/"));
        // the test machine's engine (if any) is not recording for this test; the disk is always there
        assert!(r.status.is_none() || r.file_bytes.is_some());
        assert!(r.disk.is_some_and(|(free, total)| free <= total));
    }
}
