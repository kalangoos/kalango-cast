//! The design's pages whose engine is not there yet: "Diretor IA", "Editor de cena e fonte", "Legendas ao vivo" and
//! "Transmissão (vários destinos)" (those two now have pages of their own) (page "34 · Kalango Cast"). Each keeps the design's layout with its true state:
//! controls that need the engine are off and say so, nothing pretends to work. What is real is shown: the local
//! models on this machine (with their sizes), the Studio's source and cursor as the scene's layers.

use std::path::PathBuf;

use cast_core::tr;
use gtk::glib;
use gtk::prelude::*;

use crate::ui::widgets::{hbox, icon, label, line_height, spacer, vbox};

pub(crate) fn wrap(text: &str, classes: &[&str]) -> gtk::Label {
    let l = label(text, classes);
    l.set_wrap(true);
    l.set_max_width_chars(1);
    l.set_hexpand(true);
    l
}

pub(crate) fn caps(text: &str) -> gtk::Label {
    label(&text.to_uppercase(), &["t11", "semibold", "muted", "caps"])
}

/// The page's header: title, subtitle and the widgets on the right.
pub(crate) fn header(title: &str, subtitle: &str, right: &[gtk::Widget]) -> gtk::Box {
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

pub(crate) fn page_root(head: gtk::Box) -> gtk::Box {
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
pub(crate) fn empty_panel(title: &str, why: &str) -> gtk::Box {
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
pub(crate) fn off_switches(items: &[(&str, &str)], why: &str) -> gtk::Box {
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
    models_in(&model_dirs())
}

/// Where kalango-agente finds the models, in its order: `KALANGO_MODELOS`, the person's folder, the system's.
fn model_dirs() -> Vec<PathBuf> {
    std::env::var_os("KALANGO_MODELOS")
        .filter(|d| !d.is_empty())
        .map(PathBuf::from)
        .into_iter()
        .chain([glib::user_data_dir().join("kalango").join("modelos"), PathBuf::from("/usr/share/kalango/modelos")])
        .collect()
}

/// The LFM3 models in `dirs` (each name once: the first folder that has it).
fn models_in(dirs: &[PathBuf]) -> Vec<(String, u64)> {
    let mut out: Vec<(String, u64)> = Vec::new();
    for e in dirs.iter().flat_map(std::fs::read_dir).flatten().flatten() {
        let name = e.file_name().to_string_lossy().to_string();
        let Ok(meta) = std::fs::metadata(e.path()) else { continue };
        if name.starts_with("LFM3-") && name.ends_with(".gguf") && meta.is_file() && !out.iter().any(|(n, _)| *n == name) {
            out.push((name, meta.len()));
        }
    }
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
pub(crate) fn models_panel() -> gtk::Box {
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
            // the captions may still work: kalango-agente may find its models where this list cannot look
            let text = if crate::captions::transcriber().is_some() {
                tr("No LFM3 model found in the models folders; the local model (kalango-agente) uses the ones it finds.")
            } else {
                tr("No LFM3 model installed yet.")
            };
            list.append(&wrap(text, &["t11", "muted"]));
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

pub(crate) fn local_card() -> gtk::Box {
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
