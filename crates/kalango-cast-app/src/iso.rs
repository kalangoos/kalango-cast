//! "Gravação ISO" (page "34 · Kalango Cast"): the Recording page while the engine records. What the engine writes is
//! one fragmented MP4 with the program (video) and the sound tracks on the same clock, so those are the tracks shown,
//! with the live numbers of `record.status`, the file's size and the disk's room. Separate ISO files, pause, the replay
//! buffer and markers are not in the engine yet and say so where the design draws them.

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
    pub path: String,
    pub finishing: bool,
}

/// Saves the replay buffer as a clip (blocking: for a worker thread); the clip, or why not.
pub fn save_replay() -> Result<Clip, String> {
    let socket = crate::client::default_socket().ok_or_else(|| tr("not connected to the service").to_string())?;
    let v = crate::client::call(&socket, "record.replay", json!({}), std::time::Duration::from_secs(60)).map_err(|e| e.message())?;
    Ok(Clip { path: v.get("path").and_then(Value::as_str).unwrap_or_default().to_string(), finishing: v["finishing"] == json!(true) })
}

/// Whether the service's status still lists `path` as being finished on disk.
fn still_finishing(status: &Value, path: &str) -> bool {
    status["finishing"].as_array().is_some_and(|l| l.iter().any(|f| f["path"].as_str() == Some(path)))
}

/// Waits (blocking: for a worker thread) until the service no longer finishes the clip at `path`, then says how it
/// ended: saved (a finished file there), or not.
pub fn wait_clip(path: &str) -> Result<String, String> {
    let shown = cast_core::text::escape_unsafe(path);
    let socket = crate::client::default_socket();
    loop {
        let status = socket.as_deref().and_then(|s| crate::client::call(s, "record.status", json!({}), std::time::Duration::from_secs(2)).ok());
        // (the service gone, or done with it: the file says how it ended)
        if !status.as_ref().is_some_and(|v| still_finishing(v, path)) {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(500));
    }
    clip_ended(Path::new(path)).map(|()| shown.clone()).map_err(|why| trf("{path}: {why}", &[("path", shown), ("why", why)]))
}

/// Whether the clip at `path` is a finished file.
fn clip_ended(path: &Path) -> Result<(), String> {
    match cast_mux::inspect::inspect_file(path) {
        Ok(i) if !i.is_unfinished() => Ok(()),
        Ok(_) => Err(tr("its disk did not finish it").to_string()),
        Err(e) => Err(e.to_string()),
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
pub fn view(
    stop: gtk::Button,
    pause: gtk::Button,
    desktop: gtk::Switch,
    mic: gtk::Switch,
    folder: Rc<std::cell::RefCell<PathBuf>>,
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
    let replay_btn = btn(tr("Save replay (last 2 min)"), "download", None, true, "");
    head.append(&replay_btn);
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
    let note =
        wrap(tr("Each piece of the file is closed about every 2 s: if the system goes down, at most the last piece is lost."), &["t11", "muted"]);
    note.set_margin_top(10);
    tracks.append(&note);
    left.append(&tracks);
    let cards = hbox(16);
    cards.set_homogeneous(true);
    let before = vbox(8);
    before.add_css_class("perf-panel");
    before.append(&label(tr("Before recording"), &["t13", "semibold"]));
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
    {
        let c = vbox(8);
        c.add_css_class("perf-panel");
        c.append(&label(tr("Pause without breaking"), &["t13", "semibold"]));
        c.append(&wrap(
            tr("Pausing leaves the video and the sound out together; on resuming, the file goes on from a keyframe on the same clock, with no gap."),
            &["t11", "muted"],
        ));
        cards.append(&c);
    }
    let replay_note = wrap("", &["t11", "muted"]);
    {
        let c = vbox(8);
        c.add_css_class("perf-panel");
        c.append(&label(tr("Replay buffer"), &["t13", "semibold"]));
        c.append(&wrap(
            tr("Keeps the last 2 min in memory (not on disk). F9 or Save replay saves them as a clip next to the recording, without stopping it."),
            &["t11", "muted"],
        ));
        c.append(&replay_note);
        cards.append(&c);
    }
    {
        let replay_note = replay_note.clone();
        replay_btn.connect_clicked(move |b| {
            b.set_sensitive(false);
            replay_note.set_label(tr("Saving the clip…"));
            // first what the service answered; a clip it still finishes on disk is said so, and how it ended once it did
            // (round 35: "Saved" was said of a clip still being finished)
            let (tx, rx) = async_channel::bounded::<(Result<String, String>, bool)>(2);
            std::thread::spawn(move || match save_replay() {
                Ok(Clip { path, finishing: true }) => {
                    let _ = tx.send_blocking((Ok(cast_core::text::escape_unsafe(&path)), true));
                    let _ = tx.send_blocking((wait_clip(&path), false));
                }
                Ok(Clip { path, .. }) => {
                    let _ = tx.send_blocking((Ok(cast_core::text::escape_unsafe(&path)), false));
                }
                Err(e) => {
                    let _ = tx.send_blocking((Err(e), false));
                }
            });
            let (b, replay_note) = (b.clone(), replay_note.clone());
            gtk::glib::spawn_future_local(async move {
                while let Ok((r, finishing)) = rx.recv().await {
                    replay_note.set_label(&match (r, finishing) {
                        (Ok(path), true) => trf("Finishing the clip on disk: {path}…", &[("path", path)]),
                        (Ok(path), false) => trf("Saved: {path}", &[("path", path)]),
                        (Err(e), _) => trf("Not saved: {why}", &[("why", e)]),
                    });
                    // (the button again once the service answered: another clip may be asked meanwhile)
                    b.set_sensitive(true);
                }
            });
        });
    }
    left.append(&cards);
    body.append(&left);

    // right column: disk, nothing is lost, format, markers
    let right = vbox(10);
    right.add_css_class("after-right");
    right.set_size_request(420, -1);
    right.append(&label(tr("Disk"), &["t14", "semibold"]));
    let disk_path = label("", &["t11", "muted"]);
    disk_path.set_ellipsize(gtk::pango::EllipsizeMode::Middle);
    right.append(&disk_path);
    let bar = gtk::LevelBar::builder().min_value(0.0).max_value(1.0).build();
    bar.add_css_class("iso-disk");
    right.append(&bar);
    let room = label("", &["t12", "semibold"]);
    right.append(&room);
    let rate = label("", &["t11", "muted"]);
    right.append(&rate);
    let safe = vbox(6);
    safe.add_css_class("perf-panel");
    safe.add_css_class("perf-capacity");
    let sh = hbox(8);
    sh.append(&icon("shield", 14, &["teal-fg"]));
    sh.append(&label(tr("At most the last piece is lost"), &["t12", "semibold"]));
    safe.append(&sh);
    safe.append(&wrap(tr("Fragmented MP4: each file closes a piece about every 2 s. If the system goes down, you lose at most the last one, and Kalango Cast finishes the file when it opens."), &["t11", "text2"]));
    right.append(&safe);
    let fmt = label(&tr("Format").to_uppercase(), &["t11", "semibold", "muted", "caps"]);
    fmt.set_margin_top(8);
    right.append(&fmt);
    let fmt1 = label(tr("Fragmented MP4 (recommended)"), &["t12", "iso-field"]);
    right.append(&fmt1);
    let fmt2 = label("", &["t12", "iso-field"]);
    right.append(&fmt2);
    let mk = label(&tr("Markers").to_uppercase(), &["t11", "semibold", "muted", "caps"]);
    mk.set_margin_top(8);
    right.append(&mk);
    let markers = vbox(6);
    right.append(&markers);
    let markers_note = wrap(tr("M or the flag marks this moment."), &["t11", "muted"]);
    right.append(&markers_note);
    body.append(&right);
    root.append(&body);
    crate::ui::widgets::reflow(&body, 1300, vec![(right.clone().upcast(), 420)]);
    crate::ui::widgets::reflow(&cards, 1100, vec![]);

    let update: Update = Rc::new(move |r: &Reading| {
        let dir = folder.borrow().clone();
        disk_path.set_label(&crate::app::tilde(&dir));
        let Some(st) = r.status.as_ref() else { return };
        let paused = st.get("paused") == Some(&json!(true));
        if replay_note.label().is_empty() || replay_note.label().starts_with('⏺') {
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
        clock_l.set_label(&trf("Single clock · {n} sound corrections", &[("n", corrections.to_string())]));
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
.iso-field { padding: 8px 10px; border-radius: 4px; background: @k_surface2; border: 1px solid @k_border; }
levelbar.iso-disk trough { min-height: 8px; border-radius: 4px; background: @k_control2; border: none; }
levelbar.iso-disk block.filled { border-radius: 4px; background: @k_accent; }
button.after-btn.danger { background: @k_red; border-color: @k_red; color: @k_accent_fg; }
"#;

#[cfg(test)]
mod tests {
    use super::*;

    /// A clip the service still finishes is said so until its status no longer lists it; then the file says how it
    /// ended (round 35: "Saved" was said of a clip still being finished).
    #[test]
    fn a_clip_still_being_finished_is_followed_to_its_end() {
        let status = json!({"recording": true, "finishing": [{"path": "/v/a · replay 00-01-00.mp4", "clip": true}]});
        assert!(still_finishing(&status, "/v/a · replay 00-01-00.mp4"));
        assert!(!still_finishing(&status, "/v/b.mp4"));
        assert!(!still_finishing(&json!({"recording": true}), "/v/a · replay 00-01-00.mp4"));
        let dir = std::env::temp_dir().join(format!("cast-clip-end-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let config = cast_mux::Config {
            video: None,
            audio: vec![cast_mux::AudioTrack { channels: 2, pre_skip: 312, input_sample_rate: 48_000, name: "Som".into() }],
            fragment_ns: 2_000_000_000,
            sync: false,
        };
        let (done, torn) = (dir.join("done.mp4"), dir.join("torn.mp4"));
        let mut w = cast_mux::Writer::create(&done, &config, false).unwrap();
        for i in 0..100u64 {
            w.write_audio(0, &[0xfc, 0xff, 0xfe], i * 20_000_000, 960).unwrap();
        }
        w.finish().unwrap();
        let mut w = cast_mux::Writer::create(&torn, &config, false).unwrap();
        for i in 0..150u64 {
            w.write_audio(0, &[0xfc, 0xff, 0xfe], i * 20_000_000, 960).unwrap();
        }
        drop(w);
        assert_eq!(clip_ended(&done), Ok(()));
        assert!(clip_ended(&torn).is_err(), "an unfinished clip is not said saved");
        assert!(clip_ended(&dir.join("none.mp4")).is_err());
        let _ = std::fs::remove_dir_all(&dir);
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
