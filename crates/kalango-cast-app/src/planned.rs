//! The design's pages whose engine is not there yet: "Diretor IA", "Editor de cena e fonte", "Legendas ao vivo" and
//! "Transmissão (vários destinos)" (page "34 · Kalango Cast"). Each keeps the design's layout with its true state:
//! controls that need the engine are off and say so, nothing pretends to work. What is real is shown: the local
//! models on this machine (with their sizes), the Studio's source and cursor as the scene's layers.

use std::path::PathBuf;

use cast_core::tr;
use gtk::glib;
use gtk::prelude::*;

use crate::ui::widgets::{hbox, icon, label, line_height, spacer, vbox};

fn wrap(text: &str, classes: &[&str]) -> gtk::Label {
    let l = label(text, classes);
    l.set_wrap(true);
    l.set_max_width_chars(1);
    l.set_hexpand(true);
    l
}

fn caps(text: &str) -> gtk::Label {
    label(&text.to_uppercase(), &["t11", "semibold", "muted", "caps"])
}

/// The page's header: title, subtitle and the widgets on the right.
fn header(title: &str, subtitle: &str, right: &[gtk::Widget]) -> gtk::Box {
    let head = hbox(8);
    head.add_css_class("after-head");
    let titles = vbox(3);
    titles.set_valign(gtk::Align::Center);
    let t = label(title, &["t16", "semibold"]);
    line_height(&t, 19);
    titles.append(&t);
    titles.append(&crate::ui::widgets::subtitle(subtitle));
    head.append(&titles);
    head.append(&spacer());
    for w in right {
        w.set_valign(gtk::Align::Center);
        head.append(w);
    }
    head
}

fn page_root(head: gtk::Box) -> gtk::Box {
    let root = vbox(0);
    root.add_css_class("after-page");
    root.append(&head);
    let line = hbox(0);
    line.add_css_class("hline");
    root.append(&line);
    root
}

fn off_button(text: &str, ic: &'static str, why: &str) -> gtk::Widget {
    let r = hbox(6);
    r.append(&icon(ic, 14, &["text2"]));
    r.append(&label(text, &["t12", "medium"]));
    gtk::Button::builder().child(&r).css_classes(["after-btn"]).sensitive(false).tooltip_text(why).build().upcast()
}

fn off_segmented(options: &[&str], on: usize, why: &str) -> gtk::Widget {
    let seg = hbox(2);
    seg.add_css_class("approve-seg");
    for (i, o) in options.iter().enumerate() {
        let b = gtk::Button::builder().label(*o).css_classes(["approve-opt"]).sensitive(false).build();
        if i == on {
            b.add_css_class("on");
        }
        seg.append(&b);
    }
    seg.set_tooltip_text(Some(why));
    seg.upcast()
}

/// A panel with a title and an empty state saying why it is empty.
fn empty_panel(title: &str, why: &str) -> gtk::Box {
    let p = vbox(8);
    p.add_css_class("perf-panel");
    p.append(&label(title, &["t13", "semibold"]));
    let e = vbox(6);
    e.add_css_class("plan-empty");
    e.set_vexpand(true);
    e.append(&wrap(why, &["t11", "muted"]));
    p.append(&e);
    p
}

/// A list of switches, off, each with its text and sub-text.
fn off_switches(items: &[(&str, &str)], why: &str) -> gtk::Box {
    let b = vbox(10);
    for (t, sub) in items {
        let r = hbox(10);
        let c = vbox(2);
        c.set_hexpand(true);
        c.append(&label(t, &["t12", "text2"]));
        if !sub.is_empty() {
            c.append(&label(sub, &["t11", "muted"]));
        }
        r.append(&c);
        r.append(&gtk::Switch::builder().sensitive(false).valign(gtk::Align::Center).build());
        r.set_tooltip_text(Some(why));
        b.append(&r);
    }
    b
}

/// The local models (`$XDG_DATA_HOME/kalango/modelos/LFM3-*.gguf`): (file name, bytes). Off the GTK thread.
pub fn local_models() -> Vec<(String, u64)> {
    let dir: PathBuf = glib::user_data_dir().join("kalango").join("modelos");
    let mut out: Vec<(String, u64)> = std::fs::read_dir(dir)
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|e| {
            let name = e.file_name().to_string_lossy().to_string();
            let meta = std::fs::symlink_metadata(e.path()).ok()?;
            (name.starts_with("LFM3-") && name.ends_with(".gguf") && meta.is_file()).then_some((name, meta.len()))
        })
        .collect();
    out.sort();
    out
}

/// What a model file is for, in the Cast.
fn model_use(name: &str) -> &'static str {
    if name.starts_with("LFM3-Audio") {
        tr("captions, translation and who is speaking")
    } else if name.starts_with("LFM3-VL") {
        tr("local vision: sensitive windows, the game's highlights")
    } else if name.starts_with("LFM3-Omni") {
        tr("sound and image together")
    } else {
        tr("decisions with confidence")
    }
}

/// A panel listing the local models, filled off the GTK thread.
fn models_panel() -> gtk::Box {
    let p = vbox(8);
    p.append(&label(tr("Models (all on this machine)"), &["t13", "semibold"]));
    let list = vbox(8);
    p.append(&list);
    let (tx, rx) = async_channel::bounded::<Vec<(String, u64)>>(1);
    std::thread::spawn(move || {
        let _ = tx.send_blocking(local_models());
    });
    glib::spawn_future_local(async move {
        let Ok(models) = rx.recv().await else { return };
        if models.is_empty() {
            list.append(&wrap(tr("No LFM3 model installed yet."), &["t11", "muted"]));
        }
        for (name, bytes) in models {
            let r = hbox(10);
            r.append(&icon("cpu", 14, &["muted-fg"]));
            let c = vbox(2);
            c.set_hexpand(true);
            c.append(&label(&cast_core::text::escape_unsafe(name.trim_end_matches(".gguf")), &["t12", "medium"]));
            c.append(&label(&format!("{} · {}", model_use(&name), crate::after_recording::human_size(bytes)), &["t11", "muted"]));
            r.append(&c);
            list.append(&r);
        }
    });
    p
}

fn local_card() -> gtk::Box {
    let c = vbox(4);
    c.add_css_class("perf-panel");
    c.add_css_class("perf-capacity");
    let h = hbox(8);
    h.append(&icon("shield", 14, &["teal-fg"]));
    h.append(&label(tr("Nothing leaves this machine"), &["t12", "semibold"]));
    c.append(&h);
    c.append(&wrap(tr("Sound, screen and chat will be analysed here, by the models above. No cloud, no sending to train."), &["t11", "text2"]));
    c
}

/// "Diretor IA".
pub fn director() -> gtk::Box {
    let why = tr("The AI Director is not in the engine yet.");
    let root = page_root(header(
        tr("AI Director"),
        tr("Watches and proposes. It acts alone only where you allow, and everything can be undone."),
        &[off_segmented(&[tr("Manual"), tr("Only watches"), tr("Proposes"), tr("Acts within limits")], 0, why)],
    ));
    let body = hbox(16);
    body.add_css_class("perf-body");
    body.set_vexpand(true);
    let left = vbox(12);
    left.set_size_request(400, -1);
    left.set_hexpand(false);
    left.append(&caps(tr("Proposals now")));
    left.append(&empty_panel(
        tr("Nothing proposed"),
        tr("When the Director is in the engine, its proposals (switch scene, mark a chapter) show here with their confidence, waiting for you."),
    ));
    left.append(&caps(tr("Done alone (allowed) · with undo")));
    left.append(&empty_panel(tr("Nothing done alone"), why));
    left.append(&caps(tr("Session history")));
    left.append(&empty_panel(tr("No history"), tr("Each proposal and what you decided will be listed here, with the time.")));
    body.append(&left);
    let mid = vbox(12);
    mid.set_hexpand(true);
    mid.append(&caps(tr("Who is speaking")));
    mid.append(&empty_panel(tr("No speech detected"), tr("The local speech detector (LFM3-Audio) is not in the engine yet.")));
    mid.append(&caps(tr("Summary of what happened")));
    mid.append(&empty_panel(tr("No summary"), why));
    mid.append(&caps(tr("Captions and translation")));
    mid.append(&empty_panel(tr("Captions are off"), tr("See the Captions page.")));
    body.append(&mid);
    let right = vbox(12);
    right.add_css_class("plan-right");
    right.set_size_request(380, -1);
    right.set_hexpand(false);
    right.append(&label(tr("What it may do alone"), &["t13", "semibold"]));
    right.append(&label(tr("The rest becomes a proposal. Change whenever you like."), &["t11", "muted"]));
    right.append(&off_switches(
        &[
            (tr("Mark chapters and highlights"), ""),
            (tr("Captions and translation"), ""),
            (tr("Hide private windows and passwords"), ""),
            (tr("Moderate the chat on screen"), ""),
            (tr("Save clips (last 30 s)"), ""),
            (tr("Switch scene"), tr("asks for approval")),
            (tr("Change volume and mute"), tr("asks for approval")),
            (tr("Start or stop the live"), tr("never alone")),
        ],
        why,
    ));
    right.append(&models_panel());
    right.append(&local_card());
    body.append(&right);
    crate::ui::widgets::reflow(&body, 1300, vec![(left.clone().upcast(), 400), (right.clone().upcast(), 380)]);
    let scroll = gtk::ScrolledWindow::builder().hscrollbar_policy(gtk::PolicyType::Never).vexpand(true).child(&body).build();
    root.append(&scroll);
    root
}

/// "Editor de cena e fonte". `cursor` is the Studio's "Capture the cursor".
pub fn scene_editor(cursor: gtk::CheckButton) -> gtk::Box {
    let why = tr("The scene editor (layers, canvas, crop, masks) is not in the engine yet: a recording is one source.");
    let root = page_root(header(
        tr("Scene editor"),
        tr("One source per recording today: the screen or the window chosen in the Studio"),
        &[off_segmented(&["16:9 · 1920×1080", tr("9:16 · vertical"), tr("1:1 · square")], 0, why), off_button(tr("Undo"), "undo", why)],
    ));
    let body = hbox(16);
    body.add_css_class("perf-body");
    body.set_vexpand(true);
    let layers = vbox(6);
    layers.set_size_request(240, -1);
    layers.set_hexpand(false);
    layers.append(&caps(tr("Layers (top to bottom)")));
    let list = vbox(0);
    list.add_css_class("perf-panel");
    let row = |ic: &'static str, text: &str, sub: &str| {
        let r = hbox(10);
        r.add_css_class("ctl-row");
        r.append(&icon(ic, 14, &["text2"]));
        let c = vbox(1);
        c.append(&label(text, &["t12", "text2"]));
        c.append(&label(sub, &["t11", "muted"]));
        r.append(&c);
        r
    };
    let cursor_row = row("pin", tr("Cursor"), "");
    list.append(&cursor_row);
    list.append(&row("display", tr("The Studio's source"), tr("screen or window, whole")));
    layers.append(&list);
    layers.append(&wrap(tr("Name tags, captions, cameras and groups come with the scene editor."), &["t11", "muted"]));
    body.append(&layers);
    let canvas = vbox(8);
    canvas.set_hexpand(true);
    canvas.append(&label(tr("16:9 · Program"), &["t11", "medium", "muted"]));
    let frame = vbox(0);
    frame.add_css_class("plan-canvas");
    frame.set_vexpand(true);
    let msg = wrap(
        tr("The live preview is not in the engine yet: the recording takes the source whole, scaled into 16:9 with its proportion."),
        &["t12", "muted"],
    );
    msg.set_valign(gtk::Align::Center);
    msg.set_halign(gtk::Align::Center);
    msg.set_justify(gtk::Justification::Center);
    msg.set_vexpand(true);
    // centred, so it keeps a readable width of its own
    msg.set_hexpand(false);
    msg.set_max_width_chars(56);
    frame.append(&msg);
    canvas.append(&frame);
    body.append(&canvas);
    let props = vbox(10);
    props.add_css_class("plan-right");
    props.set_size_request(320, -1);
    props.set_hexpand(false);
    props.append(&label(tr("The Studio's source"), &["t13", "semibold"]));
    props.append(&off_segmented(&[tr("Transform"), tr("Crop"), tr("Mask"), tr("Filters")], 0, why));
    let grid = gtk::Grid::builder().row_spacing(8).column_spacing(8).build();
    for (i, t) in ["X", "Y", tr("Width"), tr("Height")].iter().enumerate() {
        let c = vbox(4);
        c.append(&label(t, &["t11", "muted"]));
        let e = gtk::Entry::builder().sensitive(false).placeholder_text("—").build();
        c.append(&e);
        grid.attach(&c, (i % 2) as i32, (i / 2) as i32, 1, 1);
    }
    props.append(&grid);
    props.append(&wrap(why, &["t11", "muted"]));
    body.append(&props);
    crate::ui::widgets::reflow(&body, 1100, vec![(layers.clone().upcast(), 240), (props.clone().upcast(), 320)]);
    root.append(&body);
    let sync = {
        let cursor_row = cursor_row.clone();
        move |c: &gtk::CheckButton| cursor_row.set_opacity(if c.is_active() { 1.0 } else { 0.45 })
    };
    sync(&cursor);
    cursor.connect_toggled(sync);
    root
}

/// "Legendas ao vivo".
pub fn captions() -> gtk::Box {
    let why = tr("Live captions (LFM3-Audio on this machine) are not in the engine yet.");
    let on = gtk::Switch::builder().sensitive(false).tooltip_text(why).build();
    let root = page_root(header(
        tr("Live captions"),
        tr("Local transcription and translation (LFM3-Audio), on screen or as a separate track"),
        &[off_button(tr("Caption delay"), "clock", why), on.upcast()],
    ));
    let body = hbox(16);
    body.add_css_class("perf-body");
    body.set_vexpand(true);
    let left = vbox(12);
    left.set_hexpand(true);
    let preview = vbox(0);
    preview.add_css_class("plan-canvas");
    preview.set_vexpand(true);
    let cap = label(tr("…the captions appear here, over the picture."), &["t13", "plan-caption"]);
    cap.set_valign(gtk::Align::End);
    cap.set_halign(gtk::Align::Center);
    cap.set_vexpand(true);
    cap.set_margin_bottom(24);
    preview.append(&cap);
    left.append(&preview);
    left.append(&caps(tr("Style on screen")));
    let styles = hbox(12);
    styles.set_homogeneous(true);
    for s in [tr("Dark band"), tr("Outline"), tr("Word by word"), tr("At the top")] {
        let c = vbox(6);
        c.add_css_class("perf-panel");
        c.add_css_class("dim-stage");
        c.append(&label(s, &["t11", "medium"]));
        styles.append(&c);
    }
    styles.set_tooltip_text(Some(why));
    left.append(&styles);
    body.append(&left);
    let mid = vbox(12);
    mid.set_size_request(380, -1);
    mid.set_hexpand(false);
    mid.append(&empty_panel(tr("Tracks"), tr("Speech, translations and their delay will be listed here.")));
    mid.append(&models_panel());
    body.append(&mid);
    let right = vbox(12);
    right.add_css_class("plan-right");
    right.set_size_request(320, -1);
    right.set_hexpand(false);
    right.append(&label(tr("Languages"), &["t13", "semibold"]));
    right.append(&off_segmented(&["Português", "English", "Español"], 0, why));
    right.append(&label(tr("Output"), &["t13", "semibold"]));
    for t in [tr("Burn into the video"), tr("Separate track on the live"), tr(".vtt file with the recording")] {
        let c = gtk::CheckButton::builder().label(t).sensitive(false).tooltip_text(why).build();
        right.append(&c);
    }
    right.append(&label(tr("Live transcription"), &["t13", "semibold"]));
    right.append(&wrap(why, &["t11", "muted"]));
    body.append(&right);
    crate::ui::widgets::reflow(&body, 1300, vec![(mid.clone().upcast(), 380), (right.clone().upcast(), 320)]);
    root.append(&body);
    root
}

/// "Transmissão (vários destinos)".
pub fn broadcast() -> gtk::Box {
    let why = tr("Streaming is not in the engine yet: Kalango Cast records to a file.");
    let root = page_root(header(
        tr("Streaming"),
        tr("One output, several destinations at once · the keys stay in the system's Vault"),
        &[off_button(tr("Test bandwidth"), "gauge", why), off_button(tr("End live"), "stop", why)],
    ));
    let body = hbox(16);
    body.add_css_class("perf-body");
    body.set_vexpand(true);
    let left = vbox(12);
    left.set_hexpand(true);
    left.append(&caps(tr("Destinations (none)")));
    let dest =
        empty_panel(tr("No destination"), tr("RTMP, RTMPS, SRT and WHIP destinations, each with its key kept in the Vault, come with streaming."));
    dest.set_vexpand(true);
    left.append(&dest);
    left.append(&off_button(tr("Add destination (RTMP, RTMPS, SRT, WHIP)"), "plus", why));
    left.append(&caps(tr("How it will work")));
    let how = hbox(12);
    how.set_homogeneous(true);
    for (t, d) in [
        (tr("Encode once"), tr("Destinations of the same quality share the same encoder.")),
        (tr("Title and category per destination"), tr("Each platform gets its own; the Director can suggest them.")),
        (tr("One chat, moderated"), tr("The platforms' messages in one panel, filtered here.")),
    ] {
        let c = vbox(6);
        c.add_css_class("perf-panel");
        c.append(&label(t, &["t12", "semibold"]));
        c.append(&wrap(d, &["t11", "muted"]));
        how.append(&c);
    }
    left.append(&how);
    body.append(&left);
    let right = vbox(12);
    right.add_css_class("plan-right");
    right.set_size_request(420, -1);
    right.set_hexpand(false);
    right.append(&empty_panel(tr("Bandwidth test"), why));
    right.append(&label(tr("Quality governor"), &["t13", "semibold"]));
    right.append(&wrap(
        tr("When the machine or the network is short, the live drops quality first and the recording never does: it comes with streaming."),
        &["t11", "muted"],
    ));
    right.append(&off_switches(&[(tr("Automatic"), "")], why));
    let rec = vbox(4);
    rec.add_css_class("perf-panel");
    rec.add_css_class("perf-capacity");
    rec.append(&label(tr("Recording untouched"), &["t12", "semibold"]));
    rec.append(&wrap(tr("The recording keeps its own quality and encoder, whatever the live does."), &["t11", "text2"]));
    right.append(&rec);
    body.append(&right);
    crate::ui::widgets::reflow(&body, 1200, vec![(right.clone().upcast(), 420)]);
    root.append(&body);
    root
}

/// The pages' rules.
pub const CSS: &str = r#"
.plan-empty { padding: 12px; border-radius: 6px; border: 1px dashed @k_border; min-height: 60px; }
.plan-right { padding-left: 4px; }
.plan-canvas { border-radius: 6px; background: @k_sunken; border: 1px solid @k_border; }
.plan-caption { padding: 6px 12px; border-radius: 4px; background: alpha(#000000, 0.6); color: #ffffff; }
"#;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_model_has_a_use() {
        for n in ["LFM3-Audio-2B-Q4_K_M.gguf", "LFM3-VL-2B-Q4_K_M.gguf", "LFM3-Omni-2B-Q4_K_M.gguf", "LFM3-1.7B-Q4_K_M.gguf"] {
            assert!(!model_use(n).is_empty());
        }
        assert_ne!(model_use("LFM3-Audio-2B.gguf"), model_use("LFM3-1.7B.gguf"));
    }

    #[test]
    fn only_lfm3_model_files_are_listed() {
        // whatever is installed here: every entry is an LFM3 gguf with a size
        assert!(local_models().iter().all(|(n, b)| n.starts_with("LFM3-") && n.ends_with(".gguf") && *b > 0));
    }
}
