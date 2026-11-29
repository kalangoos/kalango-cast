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
    let l = label(&text.to_uppercase(), &["t11", "semibold", "muted", "caps"]);
    line_height(&l, 12);
    l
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

/// A permission as drawn: a 40 px row, its text 4 px from the top with the sub-text under it, the 30 × 18 switch.
pub(crate) fn permission_row(text: &str, sub: &str, switch: Option<&gtk::Switch>) -> gtk::Box {
    let r = hbox(10);
    r.set_size_request(-1, 40);
    let c = vbox(2);
    c.set_hexpand(true);
    c.set_valign(gtk::Align::Start);
    c.set_margin_top(4);
    let t = label(text, &["t12", "medium"]);
    line_height(&t, 15);
    c.append(&t);
    if !sub.is_empty() {
        let s = label(sub, &["t11", "muted"]);
        line_height(&s, 13);
        c.append(&s);
    }
    r.append(&c);
    if let Some(sw) = switch {
        sw.set_valign(gtk::Align::Center);
        r.append(sw);
    }
    r
}

/// A list of permissions, off (not in the engine yet), 4 px apart.
pub(crate) fn off_switches(items: &[(&str, &str)], why: &str) -> gtk::Box {
    let b = vbox(4);
    for (t, sub) in items {
        let sw = gtk::Switch::builder().sensitive(false).css_classes(["toggle30"]).build();
        let r = permission_row(t, sub, Some(&sw));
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
pub(crate) fn models_panel() -> gtk::Box {
    let p = vbox(0);
    let t = label(tr("Models (all on this machine)"), &["t13", "semibold"]);
    line_height(&t, 16);
    p.append(&t);
    let list = vbox(10);
    list.set_margin_top(10);
    p.append(&list);
    let (tx, rx) = async_channel::bounded::<Vec<(String, u64)>>(1);
    std::thread::spawn(move || {
        let _ = tx.send_blocking(local_models());
    });
    glib::spawn_future_local(async move {
        let Ok(models) = rx.recv().await else { return };
        if models.is_empty() {
            // one line (a wrapping label here measured several lines tall in the narrow column)
            let none = label(tr("No LFM3 model installed yet."), &["t11", "muted"]);
            none.set_ellipsize(gtk::pango::EllipsizeMode::End);
            none.set_max_width_chars(1);
            none.set_hexpand(true);
            list.append(&none);
        }
        for (name, bytes) in models {
            let r = hbox(8);
            let ic = icon("cpu", 16, &["muted-fg"]);
            ic.set_valign(gtk::Align::Start);
            ic.set_margin_top(2);
            r.append(&ic);
            let c = vbox(2);
            c.set_hexpand(true);
            let n = label(&cast_core::text::escape_unsafe(name.trim_end_matches(".gguf")), &["t12", "medium"]);
            line_height(&n, 15);
            c.append(&n);
            let u = label(&format!("{} · {}", model_use(&name), crate::after_recording::human_size(bytes)), &["t11", "muted"]);
            line_height(&u, 13);
            c.append(&u);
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
    // the design's three parts: the layers (268, the whole height at the left), the three screens, and the
    // inspector (340, the whole height at the right)
    let main = hbox(0);
    main.set_vexpand(true);
    let layers = vbox(0);
    layers.add_css_class("ed-layers");
    layers.set_size_request(268, -1);
    layers.set_hexpand(false);
    let lc = caps(tr("Layers (top to bottom)"));
    lc.set_margin_start(8);
    layers.append(&lc);
    let list = vbox(2);
    list.set_margin_top(12);
    // a layer as drawn: a 36 px row, its icon and name
    let row = |ic: &'static str, text: &str, sub: &str| {
        let r = hbox(8);
        r.add_css_class("ed-layer");
        r.set_size_request(-1, 36);
        r.append(&icon(ic, 14, &["text2"]));
        let c = vbox(1);
        c.set_valign(gtk::Align::Center);
        let t = label(text, &["t12", "text2"]);
        line_height(&t, 15);
        c.append(&t);
        if !sub.is_empty() {
            c.append(&label(sub, &["t11", "muted"]));
        }
        r.append(&c);
        r
    };
    let cursor_row = row("pin", tr("Cursor"), "");
    list.append(&cursor_row);
    list.append(&row("display", tr("The Studio's source"), tr("screen or window, whole")));
    layers.append(&list);
    let lnote = wrap(tr("Name tags, captions, cameras and groups come with the scene editor."), &["t11", "muted"]);
    lnote.set_margin_start(8);
    lnote.set_margin_top(10);
    layers.append(&lnote);
    main.append(&layers);

    let body = vbox(0);
    body.add_css_class("perf-body");
    body.add_css_class("ed-stage");
    body.set_hexpand(true);
    let screen = |title: &str, w: i32, h: i32, live: bool| {
        let c = vbox(0);
        let t = label(title, &["t12", "medium", "text2"]);
        line_height(&t, 15);
        c.append(&t);
        let f = vbox(0);
        f.add_css_class("plan-canvas");
        f.set_size_request(w, h);
        f.set_margin_top(9);
        c.append(&f);
        if !live {
            c.set_opacity(0.55);
            c.set_tooltip_text(Some(tr("Other formats at the same time are not in the engine yet.")));
        }
        (c, f)
    };
    let top = hbox(24);
    let (wide, frame) = screen(tr("16:9 · Program"), 760, 428, true);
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
    frame.set_vexpand(false);
    top.append(&wide);
    top.append(&screen(tr("9:16 · Vertical (Shorts, Reels)"), 241, 428, false).0);
    body.append(&top);
    let square = screen(tr("1:1 · Square (feed)"), 260, 260, false).0;
    square.set_margin_top(24);
    square.set_halign(gtk::Align::Start);
    body.append(&square);
    main.append(&body);

    let props = vbox(0);
    props.add_css_class("dir-side");
    props.set_size_request(340, -1);
    props.set_hexpand(false);
    let pt = label(tr("The Studio's source"), &["t14", "semibold"]);
    line_height(&pt, 17);
    props.append(&pt);
    let ps = label(tr("screen or window, whole"), &["t11", "muted"]);
    line_height(&ps, 13);
    ps.set_margin_top(3);
    props.append(&ps);
    let seg = off_segmented(&[tr("Transform"), tr("Crop"), tr("Mask"), tr("Filters")], 0, why);
    seg.add_css_class("seg28");
    seg.set_halign(gtk::Align::Start);
    seg.set_margin_top(11);
    props.append(&seg);
    let tc = caps(tr("Transform"));
    tc.set_margin_top(14);
    props.append(&tc);
    // the fields of the design: two of 150 × 30 a row, their names above
    let grid = gtk::Grid::builder().row_spacing(5).column_spacing(8).column_homogeneous(true).margin_top(8).build();
    for (i, t) in ["X", "Y", tr("Width"), tr("Height")].iter().enumerate() {
        let c = vbox(4);
        let l = label(t, &["t11", "muted"]);
        line_height(&l, 13);
        c.append(&l);
        // narrow by itself: the column's width decides (150 px each, as drawn)
        let e = gtk::Entry::builder()
            .sensitive(false)
            .placeholder_text("—")
            .css_classes(["ed-field"])
            .width_chars(4)
            .max_width_chars(4)
            .hexpand(true)
            .build();
        c.append(&e);
        grid.attach(&c, (i % 2) as i32, (i / 2) as i32, 1, 1);
    }
    props.append(&grid);
    let pn = wrap(why, &["t11", "muted"]);
    pn.set_margin_top(14);
    props.append(&pn);
    main.append(&props);
    crate::ui::widgets::reflow(&main, 1300, vec![(layers.clone().upcast(), 268), (props.clone().upcast(), 340)]);
    root.append(&main);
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
.ed-layers { padding: 16px 8px 16px 8px; background: @k_base; border-right: 1px solid @k_border; }
.ed-layer { padding: 0 8px; border-radius: 4px; }
entry.ed-field { min-height: 28px; min-width: 0; }
entry.ed-field text { min-width: 0; }
.ed-stage { padding-left: 24px; }
.dir-side { padding: 16px 16px 16px 15px; background: @k_base; border-left: 1px solid @k_border; }
.dir-manual { min-height: 30px; padding: 0 10px; border-radius: 4px; background: @k_surface2; border: 1px solid @k_border; }
.approve-seg.seg32 { padding: 1px; }
.approve-seg.seg30 { padding: 0; }
.t28 { font-size: 28px; }
.dir-side .after-chip { min-height: 26px; padding: 0 8px; }
.cap-delay-chip { min-height: 30px; padding: 0 10px; border-radius: 4px; background: @k_surface2; border: 1px solid @k_border; }
.cap-style { padding: 9px; border-radius: 6px; background: @k_surface; border: 1px solid @k_border; }
.cap-style.on { padding: 8px; border: 2px solid @k_accent; }
.cap-sample { border-radius: 4px; background: @k_sunken; }
.cap-band { padding: 2px 6px; border-radius: 3px; background: alpha(#000000, 0.7); color: #ffffff; }
.cap-outline { color: #ffffff; text-shadow: 0 0 2px #000000, 0 0 2px #000000; }
.cap-word { color: #ffffff; }
.cap-word-on { padding: 0 4px; border-radius: 3px; background: @k_accent; color: @k_accent_fg; }
.cap-z-ok { background: @k_teal; border-radius: 4px 0 0 4px; }
.cap-z-ok + .cap-z-ok { border-radius: 0; }
.cap-z-good { background: @k_gold; }
.cap-z-slow { background: @k_coral; border-radius: 0 4px 4px 0; }
.cap-marker { background: @k_text; border-radius: 1px; }
.cap-history-box { border-radius: 6px; background: @k_surface; border: 1px solid @k_border; }
.cap-history { padding: 10px 12px; }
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
