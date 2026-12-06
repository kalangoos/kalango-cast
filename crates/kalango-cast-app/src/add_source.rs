//! "Adicionar fonte" (page "34 · Kalango Cast", frame "Adicionar fonte"): the 1000 × 700 dialog over the dimmed Studio.
//! The kinds the engine records are live: a whole screen, a window (the compositor's lists, the same as the Studio's
//! sources), the microphone and the computer's sound; "Capture the cursor" is sent to the engine. A colour or shape and
//! a media file are layers added to the scene being edited; a program's sound goes on a track of its own in the
//! recordings (the programs playing sound now, as the service lists them). A window shows only while it has the focus
//! where the compositor says which window has it (niri), and the option is not offered elsewhere (said why). A web page
//! is not offered: it would need a browser engine (WebKitGTK), a dependency the project has not decided to take. The
//! other kinds of the design are not in the engine yet and say so.

use std::cell::RefCell;
use std::rc::Rc;

use cast_core::{tr, trf};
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
        matches!(self, Kind::Screen | Kind::Window | Kind::Microphone | Kind::SystemSound | Kind::Colour | Kind::AppSound | Kind::Media)
    }

    /// Whether it is a layer added to the scene being edited (not the Studio's source or a sound switch).
    fn is_layer(self) -> bool {
        matches!(self, Kind::Colour | Kind::Media)
    }
}

/// What the service says of the programs playing sound: each program and how many streams it plays now, or why it
/// could not say.
pub type AppsDone = Box<dyn FnOnce(Result<Vec<(cast_capture::AppSound, usize)>, String>)>;

/// How the dialog asks the service which programs play sound (the App sets it: it holds the service and its secret).
pub type ListApps = Rc<RefCell<Option<Rc<dyn Fn(AppsDone)>>>>;

/// The programs in an `audio.apps` answer.
pub fn apps_of(v: &serde_json::Value) -> Vec<(cast_capture::AppSound, usize)> {
    v["apps"]
        .as_array()
        .map(|a| {
            a.iter()
                .filter_map(|x| {
                    let app = cast_capture::AppSound::of(x["binary"].as_str(), x["name"].as_str())?;
                    Some((app, x["streams"].as_u64().unwrap_or(1) as usize))
                })
                .collect()
        })
        .unwrap_or_default()
}

/// "1 sound", "3 sounds": how many streams a program plays.
fn n_streams(n: usize) -> String {
    if n == 1 {
        tr("1 sound playing").to_string()
    } else {
        trf("{n} sounds playing", &[("n", n.to_string())])
    }
}

/// The colour a colour layer starts with: the design's dark surface.
const DEFAULT_COLOUR: [u8; 4] = [0x1c, 0x1d, 0x24, 0xff];

/// What the dialog changes in the Studio.
pub struct Targets {
    pub window: gtk::ApplicationWindow,
    pub sources: gtk::ListBox,
    pub mic: gtk::Switch,
    pub desktop: gtk::Switch,
    pub cursor: gtk::CheckButton,
    /// Dims the Studio while the dialog is open.
    pub scrim: gtk::Box,
    /// The scene a layer is added to (the one the scene editor shows).
    pub editor: Rc<crate::scene_editor::Editor>,
    /// Asks the service which programs play sound.
    pub list_apps: ListApps,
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
    // (a web page needs a browser engine: not offered at all, never a card that does nothing)
    for (i, k) in Kind::ALL.into_iter().filter(|k| *k != Kind::Web).enumerate() {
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
    // (a separate ISO file per video source is not in the engine: not offered, never a dead check)
    for name in [tr("Crop the window's borders")] {
        let c = gtk::CheckButton::builder().label(name).css_classes(["add-check"]).sensitive(false).build();
        c.set_tooltip_text(Some(tr("Not in the engine yet.")));
        opts.append(&c);
    }
    // a window shown only while it has the focus: where the compositor says which window has it; elsewhere said why
    let focus = gtk::CheckButton::builder().label(tr("Show only while the window has focus")).css_classes(["add-check"]).build();
    let focus_note = label(tr("This session's compositor does not say which window has the focus: the window always shows."), &["t11", "muted"]);
    focus_note.set_wrap(true);
    focus_note.set_max_width_chars(1);
    focus_note.set_hexpand(true);
    opts.append(&focus);
    opts.append(&focus_note);
    left.append(&opts);
    body.append(&left);

    // the right column: which one, and who approves the capture
    let right = vbox(12);
    let detail = vbox(8);
    detail.add_css_class("add-detail");
    detail.set_size_request(292, 340);
    let detail_title = label("", &["t13", "semibold"]);
    detail.append(&detail_title);
    // a kind's own controls, above its list (a colour's picker)
    let extra = vbox(8);
    detail.append(&extra);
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
    // the media file picked, and whether it plays in a loop
    let media: Rc<RefCell<Option<String>>> = Rc::default();
    let looped = gtk::CheckButton::builder().label(tr("Play in a loop")).active(true).css_classes(["add-check"]).build();
    // the programs playing sound, as last listed (a row's number is its place here)
    let listed: Rc<RefCell<Vec<cast_capture::AppSound>>> = Rc::default();
    // which ask for that list is the last one (an answer to an older one is dropped)
    let asked: Rc<std::cell::Cell<u64>> = Rc::default();
    // the colour a colour layer is added with
    let colour = gtk::ColorDialogButton::new(Some(gtk::ColorDialog::builder().title(tr("Colour")).with_alpha(true).modal(true).build()));
    colour.set_rgba(&crate::scene_editor::rgba_of(DEFAULT_COLOUR));
    let show = {
        let t = t.clone();
        let (choices, detail_title, detail_note, act, current) =
            (choices.clone(), detail_title.clone(), detail_note.clone(), act.clone(), current.clone());
        let (extra, to, colour) = (extra.clone(), to.clone(), colour.clone());
        let (focus, focus_note, listed) = (focus.clone(), focus_note.clone(), listed.clone());
        let (media, looped, dialog, asked) = (media.clone(), looped.clone(), dialog.clone(), asked.clone());
        move |k: Kind| {
            let known = k == Kind::Window && crate::scenes::focus_known();
            focus.set_visible(known);
            focus_note.set_visible(k == Kind::Window && !known);
            *current.borrow_mut() = k;
            while let Some(r) = choices.row_at_index(0) {
                choices.remove(&r);
            }
            while let Some(c) = extra.first_child() {
                extra.remove(&c);
            }
            detail_note.set_label("");
            // a layer goes to the scene being edited (said in the title, as the design)
            let (scene, room) = t.editor.scene_for_more();
            to.set_label(&if k.is_layer() { trf("to the scene “{name}”", &[("name", scene)]) } else { tr("to the Studio").to_string() });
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
                Kind::AppSound => {
                    detail_title.set_label(tr("Which program?"));
                    detail_note.set_label(tr("Looking for the programs playing sound…"));
                    act.set_label(tr("Add the program's sound"));
                    act.set_sensitive(false);
                    let ask = t.list_apps.borrow().clone();
                    let (choices, detail_note, act, current) = (choices.clone(), detail_note.clone(), act.clone(), current.clone());
                    let listed = listed.clone();
                    listed.borrow_mut().clear();
                    let room = t.editor.app_sounds_room();
                    asked.set(asked.get() + 1);
                    let (asked, this) = (asked.clone(), asked.get());
                    match ask {
                        None => detail_note.set_label(tr("The recording service is not ready yet.")),
                        Some(ask) => ask(Box::new(move |r| {
                            // (the person may have picked another kind meanwhile, or asked again)
                            if *current.borrow() != Kind::AppSound || asked.get() != this {
                                return;
                            }
                            match r {
                                Ok(apps) if apps.is_empty() => {
                                    detail_note.set_label(tr("No program is playing sound now: play something in it, then open this again."))
                                }
                                Ok(apps) => {
                                    for (i, (a, n)) in apps.iter().enumerate() {
                                        let what = if a.binary.is_empty() || a.binary == a.name {
                                            n_streams(*n)
                                        } else {
                                            format!("{} · {}", a.binary, n_streams(*n))
                                        };
                                        choices.append(&choice_row(a.label(), &what, &format!("a:{i}"), "music"));
                                    }
                                    // (what is added is what was shown: the row's number in this list)
                                    *listed.borrow_mut() = apps.into_iter().map(|(a, _)| a).collect();
                                    if let Some(first) = choices.row_at_index(0) {
                                        choices.select_row(Some(&first));
                                    }
                                    detail_note.set_label(if room {
                                        tr("Everything it plays goes into the recording on a track of its own, whatever else plays.")
                                    } else {
                                        tr("A recording takes the sound of at most 4 programs, and this one has them (or is being recorded).")
                                    });
                                    act.set_sensitive(room);
                                }
                                Err(why) => detail_note.set_label(&why),
                            }
                        })),
                    }
                }
                Kind::Media => {
                    detail_title.set_label(tr("Which file?"));
                    let chosen = label(&media.borrow().as_deref().map(crate::layer_images::file_name).unwrap_or_default(), &["t12", "medium"]);
                    chosen.set_ellipsize(gtk::pango::EllipsizeMode::Middle);
                    chosen.set_max_width_chars(1);
                    chosen.set_hexpand(true);
                    let choose = gtk::Button::builder().label(tr("Choose a file…")).css_classes(["add-cancel"]).build();
                    let row = hbox(8);
                    row.append(&chosen);
                    row.append(&choose);
                    extra.append(&row);
                    if let Some(p) = looped.parent() {
                        if let Some(b) = p.downcast_ref::<gtk::Box>() {
                            b.remove(&looped);
                        }
                    }
                    extra.append(&looped);
                    detail_note.set_label(if room {
                        tr("A video shows in the scene, its sound goes into the recording on a track of its own; a sound file only plays into it.")
                    } else {
                        tr("This scene cannot take another layer now (it has the most it can, or it is being recorded).")
                    });
                    act.set_label(tr("Add the file"));
                    act.set_sensitive(room && media.borrow().is_some());
                    let (media, act, dialog) = (media.clone(), act.clone(), dialog.clone());
                    choose.connect_clicked(move |_| {
                        let (media, act, chosen) = (media.clone(), act.clone(), chosen.clone());
                        crate::scene_editor::pick_media(Some(dialog.upcast_ref()), move |file| {
                            chosen.set_label(&crate::layer_images::file_name(&file));
                            *media.borrow_mut() = Some(file);
                            act.set_sensitive(room);
                        });
                    });
                }
                Kind::Colour => {
                    detail_title.set_label(tr("Which colour and shape?"));
                    let row = hbox(8);
                    row.append(&label(tr("Colour"), &["t12"]));
                    row.append(&spacer());
                    if let Some(p) = colour.parent() {
                        if let Some(b) = p.downcast_ref::<gtk::Box>() {
                            b.remove(&colour);
                        }
                    }
                    row.append(&colour);
                    extra.append(&row);
                    for (i, s) in crate::scenes::Shape::ALL.into_iter().enumerate() {
                        let what = if s == crate::scenes::Shape::Background { tr("Under every other layer") } else { tr("On top, in the middle") };
                        choices.append(&choice_row(tr(s.title()), what, &format!("s:{i}"), s.icon()));
                    }
                    if let Some(first) = choices.row_at_index(0) {
                        choices.select_row(Some(&first));
                    }
                    detail_note.set_label(if room {
                        tr("Its place, its shape and its transparency can be changed afterwards in the scene.")
                    } else {
                        tr("This scene cannot take another layer now (it has the most it can, or it is being recorded).")
                    });
                    act.set_label(tr("Add the colour"));
                    act.set_sensitive(room);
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
        let (t, d, choices, current, colour, focus) = (t.clone(), dialog.clone(), choices.clone(), current.clone(), colour.clone(), focus.clone());
        let listed = listed.clone();
        let (media, looped) = (media.clone(), looped.clone());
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
                    // (the source picked is now the scene's bottom layer: a window, shown only with the focus if asked)
                    if *current.borrow() == Kind::Window && focus.is_visible() {
                        t.editor.set_base_focus(focus.is_active());
                    }
                }
                Kind::Microphone => t.mic.set_active(true),
                Kind::SystemSound => t.desktop.set_active(true),
                Kind::Media => {
                    if let Some(file) = media.borrow().clone() {
                        t.editor.add_layer(crate::scenes::SceneSource::Media { file, looped: looped.is_active() });
                    }
                }
                Kind::AppSound => {
                    let picked = choices.selected_row().and_then(|r| r.widget_name().strip_prefix("a:").and_then(|i| i.parse::<usize>().ok()));
                    if let Some(app) = picked.and_then(|i| listed.borrow().get(i).cloned()) {
                        t.editor.add_app_sound(app);
                    }
                }
                Kind::Colour => {
                    let shape = choices
                        .selected_row()
                        .and_then(|r| r.widget_name().strip_prefix("s:").and_then(|i| i.parse::<usize>().ok()))
                        .and_then(|i| crate::scenes::Shape::ALL.get(i).copied());
                    if let Some(shape) = shape {
                        t.editor.add_shape(crate::scene_editor::rgba_from(&colour.rgba()), shape);
                    }
                }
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
.add-root button.first-primary:disabled { opacity: 0.45; }
button.add-cancel { min-height: 32px; padding: 0 12px; border-radius: 4px; background: @k_surface2; border: 1px solid @k_border; box-shadow: none; color: @k_text; font-size: 12px; }
"#;

#[cfg(test)]
mod tests {
    use super::*;

    /// Every widget under `w` (itself first).
    fn all(w: &gtk::Widget) -> Vec<gtk::Widget> {
        let mut out = vec![w.clone()];
        let mut c = w.first_child();
        while let Some(child) = c {
            out.extend(all(&child));
            c = child.next_sibling();
        }
        out
    }

    /// The text of every label under `w`.
    fn texts(w: &gtk::Widget) -> Vec<String> {
        all(w).into_iter().filter_map(|x| x.downcast::<gtk::Label>().ok()).map(|l| l.label().to_string()).collect()
    }

    /// The widget of type `T` under `w` that shows `text` (a label inside it, or its own label).
    fn find<T: IsA<gtk::Widget>>(w: &gtk::Widget, text: &str) -> T {
        all(w)
            .into_iter()
            .filter_map(|x| x.downcast::<T>().ok())
            .find(|b| {
                let own = b.find_property("label").and_then(|_| b.property::<Option<String>>("label"));
                texts(b.upcast_ref()).iter().any(|t| t == text) || own.as_deref() == Some(text)
            })
            .unwrap_or_else(|| panic!("nothing shows {text}"))
    }

    fn settle() {
        let ctx = gtk::glib::MainContext::default();
        let end = std::time::Instant::now() + std::time::Duration::from_millis(200);
        while std::time::Instant::now() < end {
            ctx.iteration(false);
        }
    }

    /// The dialog open now (the last one opened).
    fn dialog() -> gtk::Window {
        gtk::Window::list_toplevels()
            .into_iter()
            .filter_map(|w| w.downcast::<gtk::Window>().ok())
            .filter(|w| w.has_css_class("add-dialog") && w.is_visible())
            .last()
            .expect("the dialog")
    }

    /// [`the_dialog_adds_a_colour_and_a_programs_sound`] on every run of the tests, on a private display.
    #[test]
    fn the_dialog_on_a_private_display() {
        crate::on_private_display("add_source::tests::the_dialog_adds_a_colour_and_a_programs_sound");
    }

    /// The dialog's new kinds do what they say: a colour goes into the scene being edited, in the shape picked; a
    /// program's sound, picked among the ones the service lists (the program as listed, never the row's text), goes to
    /// the recordings of the collection; the web page is not offered; the focus option is offered only where the
    /// compositor says which window has the focus, and said why elsewhere.
    #[test]
    #[ignore = "needs a display (headless: xvfb-run -a)"]
    fn the_dialog_adds_a_colour_and_a_programs_sound() {
        crate::on_gtk(|| {
            let dir = cast_core::testing::path("kalango-cast-app-add-source");
            let _ = std::fs::create_dir_all(&dir);
            let scenes = Rc::new(RefCell::new(crate::scenes::Scenes::default()));
            let saver = crate::scenes::Saver::new(scenes.clone(), dir.join("cenas.json"), true);
            let (_page, editor) = crate::scene_editor::page(scenes.clone(), saver);
            editor.set_context(crate::model::Profile::Work, &crate::model::SourceList::default(), true);
            let list_apps: ListApps = Rc::default();
            let firefox = cast_capture::AppSound { binary: "firefox".into(), name: "Firefox".into() };
            let lab = cast_capture::AppSound { binary: String::new(), name: "Lab Player".into() };
            let listed = vec![(firefox.clone(), 2), (lab.clone(), 1)];
            *list_apps.borrow_mut() = Some(Rc::new(move |done: AppsDone| done(Ok(listed.clone()))));
            let window = gtk::ApplicationWindow::builder().build();
            let t = Rc::new(Targets {
                window: window.clone(),
                sources: gtk::ListBox::new(),
                mic: gtk::Switch::new(),
                desktop: gtk::Switch::new(),
                cursor: gtk::CheckButton::new(),
                scrim: gtk::Box::new(gtk::Orientation::Horizontal, 0),
                editor: editor.clone(),
                list_apps,
            });
            let collection = |s: &Rc<RefCell<crate::scenes::Scenes>>| s.borrow_mut().collection(crate::model::Profile::Work, || None).clone();
            open(&t);
            settle();
            let d = dialog();
            let root: gtk::Widget = d.clone().upcast();
            assert!(!texts(&root).iter().any(|t| t == tr("Web page")), "the web page is not offered");
            // a colour, as a circle
            find::<gtk::ToggleButton>(&root, tr("Colour or shape")).set_active(true);
            settle();
            assert!(texts(&root).iter().any(|t| t == tr("Which colour and shape?")));
            let choices = all(&root).into_iter().find_map(|w| w.downcast::<gtk::ListBox>().ok().filter(|l| l.has_css_class("add-choices"))).unwrap();
            let circle = (0..).map_while(|i| choices.row_at_index(i)).find(|r| texts(r.upcast_ref()).iter().any(|t| t == tr("Circle"))).unwrap();
            choices.select_row(Some(&circle));
            find::<gtk::Button>(&root, tr("Add the colour")).emit_clicked();
            settle();
            let layers = collection(&scenes).scenes[0].layers.clone();
            let colour = layers.iter().find(|l| matches!(l.source, crate::scenes::SceneSource::Colour { .. })).expect("a colour layer");
            assert_eq!(colour.mask, crate::scenes::Mask::Ellipse { feather: 0 });
            assert_eq!(colour.source, crate::scenes::SceneSource::Colour { rgba: DEFAULT_COLOUR });
            // a program's sound: the second one listed
            open(&t);
            settle();
            let d = dialog();
            let root: gtk::Widget = d.clone().upcast();
            find::<gtk::ToggleButton>(&root, tr("An app's sound")).set_active(true);
            settle();
            let choices = all(&root).into_iter().find_map(|w| w.downcast::<gtk::ListBox>().ok().filter(|l| l.has_css_class("add-choices"))).unwrap();
            let rows: Vec<Vec<String>> = (0..).map_while(|i| choices.row_at_index(i)).map(|r| texts(r.upcast_ref())).collect();
            assert_eq!(rows.len(), 2, "{rows:?}");
            assert!(rows[0].iter().any(|t| t == "Firefox") && rows[0].iter().any(|t| t.contains("firefox")), "{rows:?}");
            choices.select_row(choices.row_at_index(1).as_ref());
            find::<gtk::Button>(&root, tr("Add the program's sound")).emit_clicked();
            settle();
            assert_eq!(collection(&scenes).app_sounds, vec![lab.clone()]);
            // the focus option: offered only where the compositor says which window has the focus
            open(&t);
            settle();
            let d = dialog();
            let root: gtk::Widget = d.clone().upcast();
            find::<gtk::ToggleButton>(&root, tr("Window")).set_active(true);
            settle();
            let focus = find::<gtk::CheckButton>(&root, tr("Show only while the window has focus"));
            assert_eq!(focus.is_visible(), crate::scenes::focus_known());
            let note = tr("This session's compositor does not say which window has the focus: the window always shows.");
            let said = all(&root).into_iter().filter_map(|w| w.downcast::<gtk::Label>().ok()).find(|l| l.label() == note).expect("the note");
            assert_eq!(said.is_visible(), !crate::scenes::focus_known());
            d.close();
            window.destroy();
            let _ = std::fs::remove_dir_all(&dir);
        });
    }
}
