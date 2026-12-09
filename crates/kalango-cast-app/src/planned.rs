//! The pieces the pages of "34 · Kalango Cast" share (the Director, Streaming, Captions, After recording, Settings):
//! the header and the page's root, the captions in capitals, a panel's empty state, a permission's row, and what is
//! real about the local models (the LFM3 files on this machine, with their sizes) and that nothing leaves it.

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
            // the captions may still work: kalango-agente may find its models where this list cannot look (one line: a
            // wrapping label here measured several lines tall in the narrow column)
            let text = if crate::captions::transcriber().is_some() {
                tr("No LFM3 model found in the models folders; the local model (kalango-agente) uses the ones it finds.")
            } else {
                tr("No LFM3 model installed yet.")
            };
            let none = label(text, &["t11", "muted"]);
            none.set_ellipsize(gtk::pango::EllipsizeMode::End);
            none.set_max_width_chars(1);
            none.set_hexpand(true);
            none.set_tooltip_text(Some(text));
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
button.cap-style-btn { padding: 0; min-width: 0; min-height: 0; background: none; border: none; box-shadow: none; border-radius: 6px; }
button.cap-style-btn:hover > .cap-style:not(.on) { border-color: @k_muted; }
button.cap-style-btn:disabled > .cap-style { opacity: 0.6; }
.cap-band { padding: 2px 6px; border-radius: 3px; background: alpha(#000000, 0.7); color: #ffffff; }
.cap-outline { color: #ffffff; text-shadow: 0 0 2px #000000, 0 0 2px #000000; }
.cap-word { color: #ffffff; }
.cap-word-on { padding: 0 4px; border-radius: 3px; background: @k_accent; color: @k_accent_fg; }
button.cap-chip, menubutton.cap-chip > button { min-height: 26px; min-width: 0; padding: 0 8px; border-radius: 4px; border: none; background: @k_control; color: @k_text2; font-size: 11px; font-weight: 500; }
button.cap-chip:checked { background: alpha(@k_accent, 0.24); color: @k_text; }
button.cap-chip:disabled, menubutton.cap-chip > button:disabled { opacity: 0.55; }
.cap-z-ok { background: @k_teal; border-radius: 4px 0 0 4px; }
.cap-z-ok + .cap-z-ok { border-radius: 0; }
.cap-z-good { background: @k_gold; }
.cap-z-slow { background: @k_coral; border-radius: 0 4px 4px 0; }
.cap-marker { background: @k_text; border-radius: 1px; }
.cap-history-box { border-radius: 6px; background: @k_surface; border: 1px solid @k_border; }
.cap-history { padding: 10px 12px; }
.plan-canvas { border-radius: 6px; background: @k_sunken; border: 1px solid @k_border; }
.plan-caption { padding: 6px 12px; border-radius: 4px; background: alpha(#000000, 0.6); color: #ffffff; }
.spk-0 { color: @k_accent; }
.spk-1 { color: @k_teal; }
.spk-2 { color: @k_gold; }
.spk-3 { color: @k_text2; }
.spk-dot { min-width: 22px; min-height: 22px; border-radius: 11px; background: @k_surface2; }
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
