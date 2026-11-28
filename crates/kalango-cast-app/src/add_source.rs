//! "Adicionar fonte" (page "34 · Kalango Cast", frame "Adicionar fonte"): the 1000 × 700 dialog over the dimmed Studio.
//! The kinds the engine records are live: a whole screen, a window (the compositor's lists, the same as the Studio's
//! sources), the microphone and the computer's sound; "Capture the cursor" is sent to the engine. The other kinds of the
//! design (area, camera, an app's sound, image, media, text, web page, colour) are not in the engine yet and say so.

use std::cell::RefCell;
use std::rc::Rc;

use cast_core::tr;
use gtk::prelude::*;

use crate::ui::widgets::{hbox, icon, label, line_height, spacer, vbox};

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Kind {
    Screen,
    Window,
    Area,
    Camera,
    Microphone,
    AppSound,
    SystemSound,
    Image,
    Media,
    Text,
    Web,
    Colour,
}

impl Kind {
    const ALL: [Kind; 12] = [
        Kind::Screen,
        Kind::Window,
        Kind::Area,
        Kind::Camera,
        Kind::Microphone,
        Kind::AppSound,
        Kind::SystemSound,
        Kind::Image,
        Kind::Media,
        Kind::Text,
        Kind::Web,
        Kind::Colour,
    ];

    fn title(self) -> &'static str {
        match self {
            Kind::Screen => tr("Whole screen"),
            Kind::Window => tr("Window"),
            Kind::Area => tr("Screen area"),
            Kind::Camera => tr("Camera"),
            Kind::Microphone => tr("Microphone"),
            Kind::AppSound => tr("An app's sound"),
            Kind::SystemSound => tr("System sound"),
            Kind::Image => tr("Image"),
            Kind::Media => tr("Media file"),
            Kind::Text => tr("Text"),
            Kind::Web => tr("Web page"),
            Kind::Colour => tr("Colour or shape"),
        }
    }

    fn what(self) -> &'static str {
        match self {
            Kind::Screen => tr("A monitor, whole"),
            Kind::Window => tr("An open app"),
            Kind::Area => tr("A rectangle you choose"),
            Kind::Camera => tr("Webcam, capture card or phone"),
            Kind::Microphone => tr("Audio input"),
            Kind::AppSound => tr("Only one program's sound"),
            Kind::SystemSound => tr("Everything that is playing"),
            Kind::Image => tr("PNG, JPG, SVG, WebP"),
            Kind::Media => tr("Video or sound in a loop"),
            Kind::Text => tr("Title, lower third, counter"),
            Kind::Web => tr("Local HTML overlay"),
            Kind::Colour => tr("Background, frame, mask"),
        }
    }

    fn icon(self) -> &'static str {
        match self {
            Kind::Screen => "display",
            Kind::Window => "window",
            Kind::Area => "crop",
            Kind::Camera => "camera",
            Kind::Microphone => "mic",
            Kind::AppSound => "music",
            Kind::SystemSound => "volume",
            Kind::Image => "image",
            Kind::Media => "video",
            Kind::Text => "text",
            Kind::Web => "globe",
            Kind::Colour => "shape",
        }
    }

    /// Whether the engine records this kind.
    fn live(self) -> bool {
        matches!(self, Kind::Screen | Kind::Window | Kind::Microphone | Kind::SystemSound)
    }
}

/// What the dialog changes in the Studio.
pub struct Targets {
    pub window: gtk::ApplicationWindow,
    pub sources: gtk::ListBox,
    pub mic: gtk::Switch,
    pub desktop: gtk::Switch,
    pub cursor: gtk::CheckButton,
    /// Dims the Studio while the dialog is open.
    pub scrim: gtk::Box,
}

/// The `(key, title, what)` of the Studio's source rows (`m:` monitors, `w:` windows), read from the rows themselves.
fn rows_of(list: &gtk::ListBox, prefix: &str) -> Vec<(String, String, String)> {
    let mut out = Vec::new();
    let mut i = 0;
    while let Some(row) = list.row_at_index(i) {
        i += 1;
        let key = row.widget_name().to_string();
        if !key.starts_with(prefix) {
            continue;
        }
        let title = row.tooltip_text().map(|t| t.to_string()).unwrap_or_default();
        // the row's last child is the column of the title and what it is
        let what = row
            .child()
            .and_then(|b| b.last_child())
            .and_then(|col| col.last_child())
            .and_then(|l| l.downcast::<gtk::Label>().ok())
            .map(|l| l.label().to_string())
            .unwrap_or_default();
        out.push((key, title, what));
    }
    out
}

fn type_card(k: Kind) -> gtk::ToggleButton {
    let row = hbox(10);
    let tile = hbox(0);
    tile.add_css_class("add-tile");
    tile.set_size_request(32, 32);
    tile.set_valign(gtk::Align::Center);
    tile.append(&icon(k.icon(), 32, &["text2"]));
    row.append(&tile);
    let col = vbox(2);
    col.set_valign(gtk::Align::Center);
    let t = label(k.title(), &["t13", "medium"]);
    line_height(&t, 16);
    col.append(&t);
    let w = label(k.what(), &["t11", "muted"]);
    line_height(&w, 13);
    col.append(&w);
    row.append(&col);
    let b = gtk::ToggleButton::builder().child(&row).css_classes(["add-type"]).build();
    b.set_size_request(206, 62);
    if !k.live() {
        b.set_sensitive(false);
        b.set_tooltip_text(Some(tr("The engine does not record this kind of source yet.")));
    }
    b
}

fn choice_row(title: &str, what: &str, key: &str, kind_icon: &'static str) -> gtk::ListBoxRow {
    let r = hbox(10);
    r.add_css_class("add-choice");
    let tile = hbox(0);
    tile.add_css_class("add-tile");
    tile.set_size_request(32, 32);
    tile.set_valign(gtk::Align::Center);
    tile.append(&icon(kind_icon, 32, &["teal-fg"]));
    r.append(&tile);
    let col = vbox(2);
    col.set_valign(gtk::Align::Center);
    col.set_hexpand(true);
    let t = label(title, &["t12", "medium"]);
    t.set_ellipsize(gtk::pango::EllipsizeMode::End);
    t.set_max_width_chars(1);
    t.set_hexpand(true);
    col.append(&t);
    let w = label(what, &["t11", "muted"]);
    w.set_ellipsize(gtk::pango::EllipsizeMode::End);
    w.set_max_width_chars(1);
    col.append(&w);
    r.append(&col);
    let row = gtk::ListBoxRow::builder().child(&r).build();
    row.set_widget_name(key);
    row
}

/// Opens the dialog over the Studio.
pub fn open(t: &Rc<Targets>) {
    let dialog = gtk::Window::builder()
        .transient_for(&t.window)
        .modal(true)
        .default_width(1000)
        .default_height(700)
        .resizable(false)
        .css_classes(["cast-dialog", "add-dialog"])
        .build();
    let no_titlebar = hbox(0);
    no_titlebar.set_visible(false);
    dialog.set_titlebar(Some(&no_titlebar));
    let root = vbox(0);
    root.add_css_class("add-root");

    // header: title, where it goes, close
    let head = hbox(10);
    let title = label(tr("Add source"), &["add-title"]);
    line_height(&title, 22);
    head.append(&title);
    let to = label(tr("to the Studio"), &["t13", "muted"]);
    to.set_valign(gtk::Align::End);
    head.append(&to);
    head.append(&spacer());
    let close = gtk::Button::builder().css_classes(["toolbtn"]).build();
    close.set_child(Some(&icon("close", 28, &["muted-fg"])));
    close.set_tooltip_text(Some(tr("Close")));
    head.append(&close);
    root.append(&head);

    // the search filters the kinds
    let search = hbox(8);
    search.add_css_class("add-search");
    search.set_margin_top(18);
    search.append(&icon("search", 14, &["muted-fg"]));
    let entry = gtk::Entry::new();
    entry.set_placeholder_text(Some(tr("Search a kind of source")));
    entry.set_hexpand(true);
    search.append(&entry);
    root.append(&search);

    let body = hbox(20);
    body.set_margin_top(16);
    let left = vbox(0);
    let grid = gtk::Grid::builder().row_spacing(8).column_spacing(10).build();
    let mut cards: Vec<(Kind, gtk::ToggleButton)> = Vec::new();
    for (i, k) in Kind::ALL.into_iter().enumerate() {
        let c = type_card(k);
        if let Some((_, first)) = cards.first() {
            c.set_group(Some(first));
        }
        grid.attach(&c, (i % 3) as i32, (i / 3) as i32, 1, 1);
        cards.push((k, c));
    }
    left.append(&grid);
    let opts_title = label(tr("Options"), &["t13", "semibold"]);
    opts_title.set_margin_top(18);
    left.append(&opts_title);
    let opts = vbox(10);
    opts.set_margin_top(12);
    // the cursor is the engine's; the others are the design's and not in the engine yet
    t.cursor.add_css_class("add-check");
    if let Some(parent) = t.cursor.parent() {
        if let Some(b) = parent.downcast_ref::<gtk::Box>() {
            b.remove(&t.cursor);
        }
    }
    opts.append(&t.cursor);
    for name in [tr("Crop the window's borders"), tr("Record as a separate ISO track"), tr("Show only while the window has focus")] {
        let c = gtk::CheckButton::builder().label(name).css_classes(["add-check"]).sensitive(false).build();
        c.set_tooltip_text(Some(tr("Not in the engine yet.")));
        opts.append(&c);
    }
    left.append(&opts);
    body.append(&left);

    // the right column: which one, and who approves the capture
    let right = vbox(12);
    let detail = vbox(8);
    detail.add_css_class("add-detail");
    detail.set_size_request(292, 340);
    let detail_title = label("", &["t13", "semibold"]);
    detail.append(&detail_title);
    let choices = gtk::ListBox::builder().selection_mode(gtk::SelectionMode::Single).css_classes(["add-choices"]).build();
    let scroll = gtk::ScrolledWindow::builder().hscrollbar_policy(gtk::PolicyType::Never).vexpand(true).child(&choices).build();
    detail.append(&scroll);
    let detail_note = label("", &["t11", "muted"]);
    detail_note.set_wrap(true);
    detail_note.set_max_width_chars(1);
    detail_note.set_hexpand(true);
    detail.append(&detail_note);
    right.append(&detail);
    let consent = hbox(12);
    consent.add_css_class("add-detail");
    consent.set_size_request(292, 140);
    let shield = icon("shield", 28, &["accent-fg"]);
    shield.set_valign(gtk::Align::Start);
    consent.append(&shield);
    let cc = vbox(6);
    let ct = label(tr("The system approves the capture"), &["t12", "semibold"]);
    cc.append(&ct);
    let cw = label(
        tr("When you press Record, KalangoOS asks you (not the app) what may be captured, and shows exactly what will run."),
        &["t11", "muted"],
    );
    cw.set_wrap(true);
    cw.set_max_width_chars(1);
    cw.set_hexpand(true);
    cc.append(&cw);
    consent.append(&cc);
    right.append(&consent);
    body.append(&right);
    root.append(&body);

    // footer: a tip, cancel, the action
    let gap = vbox(0);
    gap.set_vexpand(true);
    root.append(&gap);
    let line = hbox(0);
    line.add_css_class("add-line");
    root.append(&line);
    let foot = hbox(8);
    foot.set_margin_top(15);
    let tip = label(tr("The source you choose is what the next recording captures."), &["t11", "muted"]);
    foot.append(&tip);
    foot.append(&spacer());
    let cancel = gtk::Button::builder().label(tr("Cancel")).css_classes(["add-cancel"]).build();
    foot.append(&cancel);
    let act = gtk::Button::builder().label(tr("Use this screen")).css_classes(["first-primary"]).build();
    foot.append(&act);
    root.append(&foot);
    dialog.set_child(Some(&root));

    // what the chosen kind shows on the right and does
    let current: Rc<RefCell<Kind>> = Rc::new(RefCell::new(Kind::Screen));
    let show = {
        let t = t.clone();
        let (choices, detail_title, detail_note, act, current) =
            (choices.clone(), detail_title.clone(), detail_note.clone(), act.clone(), current.clone());
        move |k: Kind| {
            *current.borrow_mut() = k;
            while let Some(r) = choices.row_at_index(0) {
                choices.remove(&r);
            }
            detail_note.set_label("");
            match k {
                Kind::Screen | Kind::Window => {
                    let (prefix, ic) = if k == Kind::Screen { ("m:", "display") } else { ("w:", "window") };
                    detail_title.set_label(if k == Kind::Screen { tr("Which screen?") } else { tr("Which window?") });
                    let rows = rows_of(&t.sources, prefix);
                    if rows.is_empty() {
                        detail_note.set_label(tr("The compositor offers none right now."));
                    }
                    for (key, title, what) in rows {
                        choices.append(&choice_row(&title, &what, &key, ic));
                    }
                    if let Some(first) = choices.row_at_index(0) {
                        choices.select_row(Some(&first));
                    }
                    act.set_label(if k == Kind::Screen { tr("Use this screen") } else { tr("Use this window") });
                    act.set_sensitive(choices.row_at_index(0).is_some());
                }
                Kind::Microphone | Kind::SystemSound => {
                    let mic = k == Kind::Microphone;
                    detail_title.set_label(if mic { tr("Microphone") } else { tr("System sound") });
                    detail_note.set_label(if mic {
                        tr("The default input of the system goes into the recording.")
                    } else {
                        tr("Everything the computer plays goes into the recording.")
                    });
                    act.set_label(if mic { tr("Turn on the microphone") } else { tr("Turn on the computer's sound") });
                    act.set_sensitive(true);
                }
                _ => {}
            }
        }
    };
    let show = Rc::new(show);
    for (k, c) in &cards {
        let (k, show) = (*k, show.clone());
        c.connect_toggled(move |c| {
            if c.is_active() {
                show(k);
            }
        });
    }
    if let Some((_, first)) = cards.first() {
        first.set_active(true);
    }
    show(Kind::Screen);
    {
        let cards = cards.clone();
        entry.connect_changed(move |e| {
            let q = e.text().to_lowercase();
            for (k, c) in &cards {
                let hit = q.is_empty() || k.title().to_lowercase().contains(&q) || k.what().to_lowercase().contains(&q);
                c.set_visible(hit);
            }
        });
    }
    let put_back = {
        let t = t.clone();
        move || {
            // the cursor's check lives in the dialog only while it is open
            if let Some(parent) = t.cursor.parent() {
                if let Some(b) = parent.downcast_ref::<gtk::Box>() {
                    b.remove(&t.cursor);
                }
            }
        }
    };
    let put_back = Rc::new(put_back);
    {
        let d = dialog.clone();
        close.connect_clicked(move |_| d.close());
    }
    {
        let d = dialog.clone();
        cancel.connect_clicked(move |_| d.close());
    }
    t.scrim.set_visible(true);
    {
        let put_back = put_back.clone();
        let scrim = t.scrim.clone();
        dialog.connect_close_request(move |_| {
            scrim.set_visible(false);
            put_back();
            gtk::glib::Propagation::Proceed
        });
    }
    {
        let (t, d, choices, current) = (t.clone(), dialog.clone(), choices.clone(), current.clone());
        act.connect_clicked(move |_| {
            match *current.borrow() {
                Kind::Screen | Kind::Window => {
                    if let Some(sel) = choices.selected_row() {
                        let key = sel.widget_name();
                        let mut i = 0;
                        while let Some(row) = t.sources.row_at_index(i) {
                            i += 1;
                            if row.widget_name() == key {
                                t.sources.select_row(Some(&row));
                                break;
                            }
                        }
                    }
                }
                Kind::Microphone => t.mic.set_active(true),
                Kind::SystemSound => t.desktop.set_active(true),
                _ => {}
            }
            d.close();
        });
    }
    dialog.present();
}

/// The dialog's rules (sizes and colours of the design).
pub const CSS: &str = r#"
window.add-dialog { background: @k_surface; border: 1px solid @k_border; border-radius: 8px; }
.add-root { padding: 20px 24px 16px 24px; }
.add-title { font-size: 18px; font-weight: 600; color: @k_text; }
.add-search { min-height: 36px; padding: 0 10px; border-radius: 6px; background: @k_field; border: 1px solid @k_border; }
.add-search entry { background: transparent; border: none; box-shadow: none; min-height: 34px; }
button.add-type { padding: 0 12px; border-radius: 6px; background: @k_surface2; border: 1px solid @k_border; box-shadow: none; }
button.add-type:checked { background: @k_raised; border: 2px solid @k_accent; }
button.add-type:disabled { opacity: 0.55; }
.add-tile { border-radius: 4px; background: @k_control; }
.add-detail { padding: 12px 14px; border-radius: 6px; background: @k_surface2; border: 1px solid @k_border; }
list.add-choices { background: transparent; }
list.add-choices row { border-radius: 6px; padding: 0; margin-bottom: 6px; }
list.add-choices row:selected { background: @k_raised; box-shadow: inset 0 0 0 1px @k_accent; }
.add-choice { min-height: 64px; padding: 0 10px; }
checkbutton.add-check { color: @k_text2; font-size: 12px; }
.add-line { min-height: 1px; background: @k_border; margin: 0 -24px; }
button.add-cancel { min-height: 32px; padding: 0 12px; border-radius: 4px; background: @k_surface2; border: 1px solid @k_border; box-shadow: none; color: @k_text; font-size: 12px; }
"#;
