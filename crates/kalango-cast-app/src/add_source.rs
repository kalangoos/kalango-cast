//! "Adicionar fonte" (page "34 · Kalango Cast", frame "Adicionar fonte"): the 1000 × 700 dialog over the dimmed Studio.
//! A whole screen or a window is the Studio's source (the compositor's lists, the same as the Studio's sources); a
//! camera, a picture, a text (a lower third: a name and a subtitle), an area of a screen (a monitor and the part of it
//! shown), a colour or shape and a media file are layers added to the scene on the air, through the scene editor; the
//! microphone and the computer's sound turn on; a program's sound goes on a track of its own in the recordings (the
//! programs playing sound now, as the service lists them). "Capture the cursor" is sent to the engine, "Crop the window's
//! borders" opens the window's layer in the scene editor on its Crop, and a window shows only while it has the focus where
//! the compositor says which window has it (niri; elsewhere the option is not offered, said why). A web page is not offered:
//! it would need a browser engine (WebKitGTK), a dependency the project has not decided to take.

use std::cell::{Cell, RefCell};
use std::path::PathBuf;
use std::rc::Rc;

use cast_core::{tr, trf, Rect};
use gtk::prelude::*;

use crate::model::SourceList;
use crate::scenes::SceneSource;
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
        self != Kind::Web
    }

    /// Whether the system approves capturing it (a screen, a window, a camera, a sound), unlike what the app makes itself.
    fn captures(self) -> bool {
        !matches!(self, Kind::Image | Kind::Text | Kind::Colour | Kind::Media | Kind::Web)
    }

    /// Whether it is a layer of the scene on the air (the others are the Studio's source or its sounds).
    fn is_layer(self) -> bool {
        matches!(self, Kind::Area | Kind::Camera | Kind::Image | Kind::Text | Kind::Colour | Kind::Media)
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

/// The height of a row of the area's screens (a whole row always shows).
const AREA_ROW_H: i32 = 70;

/// Why a list is empty: the service's state when it is not running (it is what lists them), else `otherwise`.
fn none_why(service_down: &RefCell<Option<String>>, otherwise: &str) -> String {
    service_down.borrow().clone().unwrap_or_else(|| otherwise.to_string())
}

/// The detail's note in the warning's colour (a reason nothing can be added) or plain.
fn set_warn(note: &gtk::Label, warn: bool) {
    if warn {
        note.add_css_class("add-warn");
    } else {
        note.remove_css_class("add-warn");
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
    /// The scene editor: a camera, a picture, a text and an area go into the scene on the air through it (the
    /// Studio's column, the editor and the preview follow), and a window's borders are cut on its Crop.
    pub editor: Rc<crate::scene_editor::Editor>,
    /// Shows the scene editor's page.
    pub open_editor: Rc<dyn Fn()>,
    /// Asks the service which programs play sound.
    pub list_apps: ListApps,
    /// What the recording service is when it is not running (None: it is): an empty list says it, not the compositor.
    pub service_down: Rc<RefCell<Option<String>>>,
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

/// The smallest side of a screen area, px (the engine refuses an empty crop; a sliver is nothing to show).
const MIN_AREA: u32 = 16;

/// The area offered first on a `width` × `height` screen: its middle half.
fn default_area(width: u32, height: u32) -> Rect {
    clamp_area(Rect { x: width / 4, y: height / 4, width: width / 2, height: height / 2 }, width, height, false)
}

/// `r` kept inside a `width` × `height` screen, each side at least [`MIN_AREA`] (or the screen's, when smaller). With
/// `keep_corner` (its size was typed) the size gives way at the screen's edge; else (its corner was typed) the corner.
fn clamp_area(r: Rect, width: u32, height: u32, keep_corner: bool) -> Rect {
    let axis = |pos: u32, len: u32, total: u32| -> (u32, u32) {
        let min = MIN_AREA.min(total);
        let len = len.clamp(min, total.max(1));
        if keep_corner {
            let pos = pos.min(total.saturating_sub(min));
            (pos, len.min(total - pos))
        } else {
            (pos.min(total.saturating_sub(len)), len)
        }
    };
    let (x, w) = axis(r.x, r.width, width);
    let (y, h) = axis(r.y, r.height, height);
    Rect { x, y, width: w, height: h }
}

/// The layer a choice of the dialog makes: a camera (`c:` its node) or a screen (`m:` its connector, for an area)
/// among those on offer.
fn layer_source(key: &str, offered: &SourceList) -> Option<SceneSource> {
    if let Some(node) = key.strip_prefix("c:") {
        let cam = offered.cameras.iter().find(|c| c.node == node)?;
        return Some(SceneSource::Camera { node: cam.node.clone(), name: cam.name.clone() });
    }
    let connector = key.strip_prefix("m:")?;
    offered.monitors.iter().find(|m| m.connector == connector).map(|m| SceneSource::Monitor { connector: m.connector.clone() })
}

/// A monitor's size, px (0 × 0 when it is not on offer).
fn monitor_size(key: &str, offered: &SourceList) -> (u32, u32) {
    key.strip_prefix("m:")
        .and_then(|c| offered.monitors.iter().find(|m| m.connector == c))
        .map(|m| (m.width.clamp(0, i64::from(u32::MAX)) as u32, m.height.clamp(0, i64::from(u32::MAX)) as u32))
        .unwrap_or((0, 0))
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
    b.set_widget_name(&format!("add-kind-{k:?}"));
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

/// A number field of the area's form (its own label above it).
fn area_field(name: &str) -> (gtk::Box, gtk::SpinButton) {
    let b = vbox(2);
    b.append(&label(name, &["t11", "muted"]));
    let s = gtk::SpinButton::with_range(0.0, 1.0, 1.0);
    s.set_digits(0);
    s.set_numeric(true);
    s.set_width_chars(5);
    s.add_css_class("add-num");
    b.append(&s);
    (b, s)
}

/// The area's form: the screen drawn small with the part chosen on it, and its corner and size in px.
struct AreaForm {
    root: gtk::Box,
    drawing: gtk::DrawingArea,
    fields: [gtk::SpinButton; 4],
    /// The screen's size the fields are bound to.
    screen: Rc<Cell<(u32, u32)>>,
    /// Set while the fields are filled from a new screen (their signals are not the person's).
    filling: Rc<Cell<bool>>,
}

impl AreaForm {
    fn new() -> AreaForm {
        let root = vbox(8);
        let screen = Rc::new(Cell::new((0u32, 0u32)));
        let drawing = gtk::DrawingArea::builder().content_width(264).content_height(92).build();
        drawing.add_css_class("accent-fg");
        root.append(&drawing);
        // the corner above, the size below
        let grid = gtk::Grid::builder().column_spacing(8).row_spacing(6).column_homogeneous(true).build();
        let names = [tr("Left"), tr("Top"), tr("Width"), tr("Height")];
        let mut i = 0;
        let fields: [gtk::SpinButton; 4] = names.map(|n| {
            let (b, s) = area_field(n);
            grid.attach(&b, i % 2, i / 2, 1, 1);
            i += 1;
            s
        });
        root.append(&grid);
        let form = AreaForm { root, drawing, fields, screen, filling: Rc::new(Cell::new(false)) };
        {
            let (fields, screen) = (form.fields.clone(), form.screen.clone());
            form.drawing.set_draw_func(move |d, cr, w, h| {
                let (sw, sh) = screen.get();
                if sw == 0 || sh == 0 {
                    return;
                }
                let (w, h) = (f64::from(w), f64::from(h));
                let k = (w / f64::from(sw)).min(h / f64::from(sh));
                let (bw, bh) = (f64::from(sw) * k, f64::from(sh) * k);
                let (ox, oy) = ((w - bw) / 2.0, (h - bh) / 2.0);
                let c = d.color();
                cr.set_source_rgba(f64::from(c.red()), f64::from(c.green()), f64::from(c.blue()), 0.25);
                cr.set_line_width(1.0);
                cr.rectangle(ox + 0.5, oy + 0.5, bw - 1.0, bh - 1.0);
                let _ = cr.stroke();
                let v: Vec<f64> = fields.iter().map(|f| f.value()).collect();
                cr.set_source_rgba(f64::from(c.red()), f64::from(c.green()), f64::from(c.blue()), 0.35);
                cr.rectangle(ox + v[0] * k, oy + v[1] * k, v[2] * k, v[3] * k);
                let _ = cr.fill_preserve();
                cr.set_source_rgba(f64::from(c.red()), f64::from(c.green()), f64::from(c.blue()), 1.0);
                let _ = cr.stroke();
            });
        }
        for (i, f) in form.fields.iter().enumerate() {
            let (fields, screen, filling, drawing) = (form.fields.clone(), form.screen.clone(), form.filling.clone(), form.drawing.clone());
            f.connect_value_changed(move |_| {
                if filling.get() {
                    return;
                }
                // the corner and the size stay inside the screen as they are typed (what was typed stays)
                let (sw, sh) = screen.get();
                let now = clamp_area(AreaForm::read(&fields), sw, sh, i >= 2);
                filling.set(true);
                AreaForm::write(&fields, now);
                filling.set(false);
                drawing.queue_draw();
            });
        }
        form
    }

    fn read(fields: &[gtk::SpinButton; 4]) -> Rect {
        let v = |i: usize| fields[i].value().max(0.0) as u32;
        Rect { x: v(0), y: v(1), width: v(2), height: v(3) }
    }

    fn write(fields: &[gtk::SpinButton; 4], r: Rect) {
        for (f, v) in fields.iter().zip([r.x, r.y, r.width, r.height]) {
            f.set_value(f64::from(v));
        }
    }

    /// The fields bound to a `width` × `height` screen, with its middle half.
    fn set_screen(&self, width: u32, height: u32) {
        self.screen.set((width, height));
        self.filling.set(true);
        for (f, max) in self.fields.iter().zip([width, height, width, height]) {
            f.set_range(0.0, f64::from(max.max(1)));
        }
        AreaForm::write(&self.fields, default_area(width, height));
        self.filling.set(false);
        self.drawing.queue_draw();
    }

    fn area(&self) -> Rect {
        let (w, h) = self.screen.get();
        clamp_area(AreaForm::read(&self.fields), w, h, false)
    }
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
    crate::panic_key::listen(&dialog);
    crate::privacy::listen(&dialog);
    {
        // Esc closes it, as every other dialog of the app
        let keys = gtk::EventControllerKey::new();
        keys.connect_key_pressed(|c, k, _, _| match c.widget().and_downcast::<gtk::Window>() {
            Some(w) if k == gtk::gdk::Key::Escape => {
                w.close();
                gtk::glib::Propagation::Stop
            }
            _ => gtk::glib::Propagation::Proceed,
        });
        dialog.add_controller(keys);
    }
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
    // the search found no kind
    let no_kind = label("", &["t12", "muted"]);
    no_kind.set_widget_name("add-no-kind");
    no_kind.set_xalign(0.0);
    no_kind.set_visible(false);
    left.append(&no_kind);
    let opts_title = label(tr("Options"), &["t13", "semibold"]);
    opts_title.set_margin_top(18);
    left.append(&opts_title);
    let opts = vbox(10);
    opts.set_margin_top(12);
    // the cursor is the engine's; cutting a window's borders opens its layer's Crop in the scene editor
    t.cursor.add_css_class("add-check");
    if let Some(parent) = t.cursor.parent() {
        if let Some(b) = parent.downcast_ref::<gtk::Box>() {
            b.remove(&t.cursor);
        }
    }
    opts.append(&t.cursor);
    let crop_borders = gtk::CheckButton::builder().label(tr("Crop the window's borders")).css_classes(["add-check"]).build();
    crop_borders.set_widget_name("add-crop-borders");
    crop_borders.set_tooltip_text(Some(tr("The window's layer opens in the scene editor, on its Crop, to cut what you do not want shown")));
    opts.append(&crop_borders);
    // (a separate ISO file per video source is not in the engine: not offered)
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
    // an area: the part of the screen picked above
    let area = Rc::new(AreaForm::new());
    detail.append(&area.root);
    // a picture: the file, read before it is offered
    let image_box = vbox(8);
    let pick_image = gtk::Button::builder().css_classes(["add-cancel"]).halign(gtk::Align::Start).build();
    {
        let r = hbox(6);
        r.append(&icon("image", 14, &["text2"]));
        r.append(&label(tr("Choose a picture…"), &["t12"]));
        pick_image.set_child(Some(&r));
    }
    pick_image.set_widget_name("add-pick-image");
    image_box.append(&pick_image);
    let image_name = label("", &["t12", "medium"]);
    image_name.set_ellipsize(gtk::pango::EllipsizeMode::Middle);
    image_name.set_max_width_chars(1);
    image_name.set_hexpand(true);
    image_box.append(&image_name);
    detail.append(&image_box);
    // a text: the lower third's two lines
    let text_box = vbox(6);
    text_box.append(&label(tr("Name"), &["t11", "muted"]));
    let text_name = gtk::Entry::builder().max_length(80).build();
    text_name.set_widget_name("add-text-name");
    text_box.append(&text_name);
    text_box.append(&label(tr("Subtitle"), &["t11", "muted"]));
    let text_sub = gtk::Entry::builder().max_length(120).build();
    text_sub.set_widget_name("add-text-subtitle");
    text_box.append(&text_sub);
    detail.append(&text_box);
    let detail_note = label("", &["t11", "muted"]);
    detail_note.set_widget_name("add-note");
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
    act.set_widget_name("add-act");
    foot.append(&act);
    root.append(&foot);
    dialog.set_child(Some(&root));

    // what the chosen kind shows on the right and does
    // the media file picked, and whether it plays in a loop
    let media: Rc<RefCell<Option<String>>> = Rc::default();
    let looped = gtk::CheckButton::builder().label(tr("Play in a loop")).active(true).css_classes(["add-check"]).build();
    // the programs playing sound, as last listed (a row's number is its place here)
    let listed: Rc<RefCell<Vec<cast_capture::AppSound>>> = Rc::default();
    // which ask for that list is the last one (an answer to an older one is dropped)
    let asked: Rc<std::cell::Cell<u64>> = Rc::default();
    // the colour a colour layer is added with
    let (colour, picked_colour) = crate::colour::button(DEFAULT_COLOUR);
    let current: Rc<Cell<Kind>> = Rc::new(Cell::new(Kind::Screen));
    // the picture chosen and read (None: none yet)
    let image: Rc<RefCell<Option<PathBuf>>> = Rc::new(RefCell::new(None));
    // whether the action can go now, for the kinds whose fields decide it
    let ready: Rc<dyn Fn()> = {
        let (act, current, image, text_name, choices) = (act.clone(), current.clone(), image.clone(), text_name.clone(), choices.clone());
        let (t, media, listed) = (t.clone(), media.clone(), listed.clone());
        Rc::new(move || {
            let k = current.get();
            let on = match k {
                Kind::Image => image.borrow().is_some(),
                Kind::Text => !text_name.text().trim().is_empty(),
                Kind::Screen | Kind::Window | Kind::Camera | Kind::Area => choices.selected_row().is_some(),
                Kind::AppSound => !listed.borrow().is_empty() && t.editor.app_sounds_room(),
                Kind::Media => media.borrow().is_some() && t.editor.scene_for_more().1,
                Kind::Colour => choices.selected_row().is_some() && t.editor.scene_for_more().1,
                _ => true,
            };
            // nothing to add (none offered, no room): no action at all, the note says why; a form still to fill
            // (a name, a picture, a file) keeps it, off until it is
            let offered = (!k.is_layer() || t.editor.scene_for_more().1)
                && match k {
                    Kind::Screen | Kind::Window | Kind::Camera | Kind::Area => choices.row_at_index(0).is_some(),
                    Kind::AppSound => !listed.borrow().is_empty() && t.editor.app_sounds_room(),
                    _ => true,
                };
            act.set_visible(offered);
            act.set_sensitive(on);
        })
    };
    let show = {
        let t = t.clone();
        let (choices, scroll, detail_title, detail_note, act, current, to) =
            (choices.clone(), scroll.clone(), detail_title.clone(), detail_note.clone(), act.clone(), current.clone(), to.clone());
        let (area, image_box, text_box, ready, crop_borders) =
            (area.clone(), image_box.clone(), text_box.clone(), ready.clone(), crop_borders.clone());
        let (extra, colour, consent, service_down) = (extra.clone(), colour.clone(), consent.clone(), t.service_down.clone());
        let (focus, focus_note, listed) = (focus.clone(), focus_note.clone(), listed.clone());
        let (media, looped, dialog, asked) = (media.clone(), looped.clone(), dialog.clone(), asked.clone());
        move |k: Kind| {
            let known = k == Kind::Window && crate::scenes::focus_known();
            focus.set_visible(known);
            focus_note.set_visible(k == Kind::Window && !known);
            current.set(k);
            while let Some(r) = choices.row_at_index(0) {
                choices.remove(&r);
            }
            while let Some(c) = extra.first_child() {
                extra.remove(&c);
            }
            detail_note.set_label("");
            scroll.set_visible(matches!(k, Kind::Screen | Kind::Window | Kind::Camera | Kind::Area | Kind::AppSound | Kind::Colour));
            // an area's screens leave room for its form (a whole row always shows, two when they fit; more scroll)
            scroll.set_vexpand(k != Kind::Area);
            scroll.set_propagate_natural_height(k == Kind::Area);
            scroll.set_min_content_height(if k == Kind::Area { AREA_ROW_H } else { -1 });
            scroll.set_max_content_height(if k == Kind::Area { 2 * AREA_ROW_H } else { -1 });
            // the system's approval is for what is captured (screens, windows, cameras, sounds), not for a picture, a
            // text, a colour or a file
            consent.set_visible(k.captures());
            area.root.set_visible(k == Kind::Area);
            image_box.set_visible(k == Kind::Image);
            text_box.set_visible(k == Kind::Text);
            crop_borders.set_visible(k == Kind::Window);
            // a layer goes to the scene on the air (said in the title, as the design)
            let (scene, room) = t.editor.scene_for_more();
            to.set_label(&if k.is_layer() { trf("to the scene “{name}”", &[("name", scene)]) } else { tr("to the Studio").to_string() });
            let offered = t.editor.offered();
            match k {
                Kind::Screen | Kind::Window => {
                    let (prefix, ic) = if k == Kind::Screen { ("m:", "display") } else { ("w:", "window") };
                    detail_title.set_label(if k == Kind::Screen { tr("Which screen?") } else { tr("Which window?") });
                    let rows = rows_of(&t.sources, prefix);
                    if rows.is_empty() {
                        detail_note.set_label(&none_why(&service_down, tr("The compositor offers none right now.")));
                    }
                    for (key, title, what) in rows {
                        choices.append(&choice_row(&title, &what, &key, ic));
                    }
                    act.set_label(if k == Kind::Screen { tr("Use this screen") } else { tr("Use this window") });
                }
                Kind::Camera => {
                    detail_title.set_label(tr("Which camera?"));
                    for c in &offered.cameras {
                        let what = if c.width > 0 && c.height > 0 { format!("{} × {}", c.width, c.height) } else { String::new() };
                        choices.append(&choice_row(&c.label(), &what, &format!("c:{}", c.node), "camera"));
                    }
                    if offered.cameras.is_empty() {
                        detail_note.set_label(&none_why(&service_down, tr("No camera is offered right now.")));
                    }
                    act.set_label(tr("Add this camera"));
                }
                Kind::Area => {
                    detail_title.set_label(tr("Which screen, and which part of it?"));
                    for m in &offered.monitors {
                        let name = trf("Screen {name}", &[("name", cast_core::text::escape_unsafe(&m.connector))]);
                        choices.append(&choice_row(&name, &format!("{} × {}", m.width, m.height), &format!("m:{}", m.connector), "crop"));
                    }
                    if offered.monitors.is_empty() {
                        detail_note.set_label(&none_why(&service_down, tr("The compositor offers none right now.")));
                    }
                    act.set_label(tr("Add this area"));
                }
                Kind::Image => {
                    detail_title.set_label(tr("Picture"));
                    detail_note.set_label(tr("It goes under the other layers, filling the scene: move it in the scene editor."));
                    act.set_label(tr("Add the picture"));
                }
                Kind::Text => {
                    detail_title.set_label(tr("Lower third"));
                    detail_note.set_label(tr("A name and, under it, a subtitle, at the bottom left of the scene."));
                    act.set_label(tr("Add the text"));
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
                }
                Kind::AppSound => {
                    detail_title.set_label(tr("Which program?"));
                    detail_note.set_label(tr("Looking for the programs playing sound…"));
                    act.set_label(tr("Add the program's sound"));
                    let ask = t.list_apps.borrow().clone();
                    let (choices, detail_note, current, ready) = (choices.clone(), detail_note.clone(), current.clone(), ready.clone());
                    let listed = listed.clone();
                    listed.borrow_mut().clear();
                    let room = t.editor.app_sounds_room();
                    asked.set(asked.get() + 1);
                    let (asked, this) = (asked.clone(), asked.get());
                    match ask {
                        None => detail_note.set_label(tr("The recording service is not ready yet.")),
                        Some(ask) => ask(Box::new(move |r| {
                            // (the person may have picked another kind meanwhile, or asked again)
                            if current.get() != Kind::AppSound || asked.get() != this {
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
                                }
                                Err(why) => detail_note.set_label(&why),
                            }
                            ready();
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
            if let Some(first) = choices.row_at_index(0) {
                choices.select_row(Some(&first));
            }
            // a layer the scene on the air cannot take: why, in the warning's colour (and no action to press)
            let why = if k.is_layer() { t.editor.no_room_why() } else { None };
            if let Some(why) = &why {
                detail_note.set_label(why);
            }
            set_warn(&detail_note, why.is_some());
            ready();
        }
    };
    let show = Rc::new(show);
    {
        // a screen picked for an area: the form is bound to its size
        let (t, area, current, ready) = (t.clone(), area.clone(), current.clone(), ready.clone());
        choices.connect_row_selected(move |_, row| {
            if let (Kind::Area, Some(row)) = (current.get(), row) {
                let (w, h) = monitor_size(&row.widget_name(), &t.editor.offered());
                area.set_screen(w, h);
            }
            ready();
        });
    }
    {
        let ready = ready.clone();
        text_name.connect_changed(move |_| ready());
    }
    {
        let (dialog, image, image_name, detail_note, ready) = (dialog.clone(), image.clone(), image_name.clone(), detail_note.clone(), ready.clone());
        pick_image.connect_clicked(move |_| {
            let (image, image_name, detail_note, ready) = (image.clone(), image_name.clone(), detail_note.clone(), ready.clone());
            crate::scene_editor::pick_picture(Some(&dialog), move |path| {
                // read now (off the window's thread): a bad or too large file says so here, not when recording
                *image.borrow_mut() = None;
                image_name.set_label(&crate::layer_images::file_name(&path.to_string_lossy()));
                detail_note.set_label(tr("Reading the picture…"));
                ready();
                let (image, detail_note, ready) = (image.clone(), detail_note.clone(), ready.clone());
                crate::layer_images::prepare(path.clone(), move |r| {
                    match r {
                        Ok(_) => {
                            *image.borrow_mut() = Some(path);
                            detail_note.set_label(tr("It goes under the other layers, filling the scene: move it in the scene editor."));
                        }
                        Err(why) => detail_note.set_label(&why),
                    }
                    ready();
                });
            });
        });
    }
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
        let (cards, right, no_kind, act, ready) = (cards.clone(), right.clone(), no_kind.clone(), act.clone(), ready.clone());
        entry.connect_changed(move |e| {
            let q = e.text().to_lowercase();
            for (k, c) in &cards {
                let hit = q.is_empty() || k.title().to_lowercase().contains(&q) || k.what().to_lowercase().contains(&q);
                c.set_visible(hit);
            }
            // the panel follows: the chosen kind hidden, the first one shown is chosen; none shown, nothing to add
            let shown: Vec<&gtk::ToggleButton> = cards.iter().map(|(_, c)| c).filter(|c| c.is_visible()).collect();
            if !shown.iter().any(|c| c.is_active()) {
                if let Some(first) = shown.first() {
                    first.set_active(true);
                }
            }
            right.set_visible(!shown.is_empty());
            no_kind.set_visible(shown.is_empty());
            no_kind.set_label(&trf("No kind of source matches “{q}”.", &[("q", e.text().to_string())]));
            if shown.is_empty() {
                act.set_visible(false);
            } else {
                ready();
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
        let (t, d, choices, current, detail_note) = (t.clone(), dialog.clone(), choices.clone(), current.clone(), detail_note.clone());
        let (area, image, text_name, text_sub, crop_borders) =
            (area.clone(), image.clone(), text_name.clone(), text_sub.clone(), crop_borders.clone());
        let (focus, listed, media, looped) = (focus.clone(), listed.clone(), media.clone(), looped.clone());
        act.connect_clicked(move |_| {
            let key = choices.selected_row().map(|r| r.widget_name().to_string()).unwrap_or_default();
            let offered = t.editor.offered();
            // a scene's layer: added through the editor (it says why not: a recording runs, the scene is full)
            let layer = match current.get() {
                Kind::Camera => layer_source(&key, &offered).map(|s| (s, None)),
                Kind::Area => layer_source(&key, &offered).map(|s| (s, Some(area.area()))),
                Kind::Image => image.borrow().as_ref().map(|p| (SceneSource::Picture { file: p.to_string_lossy().into_owned() }, None)),
                Kind::Media => media.borrow().clone().map(|file| (SceneSource::Media { file, looped: looped.is_active() }, None)),
                Kind::Text => {
                    let name = text_name.text().trim().to_string();
                    (!name.is_empty()).then(|| (SceneSource::NameTag { title: name, subtitle: text_sub.text().trim().to_string() }, None))
                }
                _ => None,
            };
            if current.get() == Kind::Colour {
                let shape = key.strip_prefix("s:").and_then(|i| i.parse::<usize>().ok()).and_then(|i| crate::scenes::Shape::ALL.get(i).copied());
                if let Some(Err(why)) = shape.map(|s| t.editor.add_shape_on_air(picked_colour.value(), s)) {
                    detail_note.set_label(&why);
                    return;
                }
                d.close();
                return;
            }
            if current.get().is_layer() {
                let Some((source, crop)) = layer else {
                    detail_note.set_label(tr("It is not on offer any more: choose again."));
                    return;
                };
                if let Err(why) = t.editor.add_to_scene_on_air(source, crop) {
                    detail_note.set_label(&why);
                    return;
                }
                d.close();
                return;
            }
            match current.get() {
                Kind::Screen | Kind::Window => {
                    let mut i = 0;
                    while let Some(row) = t.sources.row_at_index(i) {
                        i += 1;
                        if row.widget_name() == key.as_str() {
                            t.sources.select_row(Some(&row));
                            break;
                        }
                    }
                    // (the source picked is now the scene's bottom layer: a window, shown only with the focus if asked)
                    if current.get() == Kind::Window && focus.is_visible() {
                        t.editor.set_base_focus(focus.is_active());
                    }
                    // its borders are cut on its layer's Crop, in the scene editor
                    if current.get() == Kind::Window && crop_borders.is_active() {
                        d.close();
                        (t.open_editor)();
                        t.editor.show_base_layer();
                        return;
                    }
                }
                Kind::Microphone => t.mic.set_active(true),
                Kind::SystemSound => t.desktop.set_active(true),
                Kind::AppSound => {
                    let picked = choices.selected_row().and_then(|r| r.widget_name().strip_prefix("a:").and_then(|i| i.parse::<usize>().ok()));
                    if let Some(app) = picked.and_then(|i| listed.borrow().get(i).cloned()) {
                        t.editor.add_app_sound(app);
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
spinbutton.add-num { min-height: 28px; font-size: 12px; }
.add-line { min-height: 1px; background: @k_border; margin: 0 -24px; }
.add-root button.first-primary:disabled { opacity: 0.45; }
button.add-cancel { min-height: 32px; padding: 0 12px; border-radius: 4px; background: @k_surface2; border: 1px solid @k_border; box-shadow: none; color: @k_text; font-size: 12px; }
.add-detail label.add-warn { color: @k_gold; }
"#;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{CameraInfo, MonitorInfo, Profile};
    use crate::scenes::{Scenes, MAX_LAYERS};

    fn offered() -> SourceList {
        SourceList {
            monitors: vec![MonitorInfo { connector: "DP-1".into(), name: "Lab".into(), width: 2560, height: 1440, refresh_hz: 60.0 }],
            windows: Vec::new(),
            cameras: vec![CameraInfo { node: "cam-1".into(), name: "Webcam".into(), width: 1280, height: 720, program: false }],
        }
    }

    #[test]
    fn an_area_stays_inside_its_screen() {
        assert_eq!(default_area(2560, 1440), Rect { x: 640, y: 360, width: 1280, height: 720 });
        // a corner typed too far: the corner gives way (the size stays)
        assert_eq!(clamp_area(Rect { x: 2000, y: 10, width: 5000, height: 100 }, 2560, 1440, false), Rect { x: 0, y: 10, width: 2560, height: 100 });
        assert_eq!(
            clamp_area(Rect { x: 2500, y: 1400, width: 300, height: 300 }, 2560, 1440, false),
            Rect { x: 2260, y: 1140, width: 300, height: 300 }
        );
        // a size typed too large: the size gives way at the edge (the corner stays)
        assert_eq!(clamp_area(Rect { x: 100, y: 50, width: 9000, height: 450 }, 2560, 1440, true), Rect { x: 100, y: 50, width: 2460, height: 450 });
        assert_eq!(
            clamp_area(Rect { x: 2555, y: 0, width: 300, height: 9 }, 2560, 1440, true),
            Rect { x: 2560 - MIN_AREA, y: 0, width: MIN_AREA, height: MIN_AREA }
        );
        // never a sliver (the engine refuses an empty crop)
        assert_eq!(clamp_area(Rect { x: 0, y: 0, width: 0, height: 3 }, 2560, 1440, false), Rect { x: 0, y: 0, width: MIN_AREA, height: MIN_AREA });
        // a screen smaller than the smallest area: the whole screen
        assert_eq!(clamp_area(Rect { x: 5, y: 5, width: 1, height: 1 }, 8, 6, false), Rect { x: 0, y: 0, width: 8, height: 6 });
    }

    #[test]
    fn a_choice_is_the_source_on_offer_or_none() {
        let o = offered();
        assert_eq!(layer_source("c:cam-1", &o), Some(SceneSource::Camera { node: "cam-1".into(), name: "Webcam".into() }));
        assert_eq!(layer_source("m:DP-1", &o), Some(SceneSource::Monitor { connector: "DP-1".into() }));
        assert_eq!(layer_source("c:gone", &o), None, "a camera unplugged meanwhile");
        assert_eq!(layer_source("w:7", &o), None, "a window is the Studio's source, not a layer here");
        assert_eq!(monitor_size("m:DP-1", &o), (2560, 1440));
        assert_eq!(monitor_size("m:HDMI-9", &o), (0, 0));
    }

    fn find(w: &gtk::Widget, name: &str) -> Option<gtk::Widget> {
        if w.widget_name() == name {
            return Some(w.clone());
        }
        let mut c = w.first_child();
        while let Some(x) = c {
            if let Some(f) = find(&x, name) {
                return Some(f);
            }
            c = x.next_sibling();
        }
        None
    }

    fn spins(w: &gtk::Widget, v: &mut Vec<gtk::SpinButton>) {
        if let Some(s) = w.downcast_ref::<gtk::SpinButton>() {
            v.push(s.clone());
            return;
        }
        let mut c = w.first_child();
        while let Some(x) = c {
            spins(&x, v);
            c = x.next_sibling();
        }
    }

    fn dialog() -> Option<gtk::Window> {
        gtk::Window::list_toplevels()
            .into_iter()
            .filter_map(|w| w.downcast::<gtk::Window>().ok())
            .find(|w| w.has_css_class("add-dialog") && w.is_visible())
    }

    fn spin(secs: f64) {
        let ctx = gtk::glib::MainContext::default();
        let t0 = std::time::Instant::now();
        while t0.elapsed().as_secs_f64() < secs {
            ctx.iteration(false);
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
    }

    /// Each kind of layer, chosen and added in the dialog itself, is in the scene on the air: a camera, a lower third, an
    /// area of a screen (its crop, its place of the crop's shape); while recording or with the scene full, nothing is
    /// added and the dialog says why; a window with "Crop the window's borders" becomes the Studio's source and opens
    /// the scene editor.
    #[test]
    #[ignore = "needs a display (headless: xvfb-run -a)"]
    fn each_kind_adds_its_layer_to_the_scene_on_the_air() {
        crate::on_gtk(|| {
            let dir = cast_core::testing::path("kalango-cast-add-source");
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::create_dir_all(&dir).unwrap();
            let mut scenes = Scenes::default();
            scenes.collection(Profile::Work, || Some(SceneSource::Monitor { connector: "DP-1".into() }));
            let state = Rc::new(RefCell::new(scenes));
            let saver = crate::scenes::Saver::new(state.clone(), dir.join("cenas.json"), true);
            let (_page, ed) = crate::scene_editor::page(state.clone(), saver);
            ed.set_context(Profile::Work, &offered(), true);
            let sources = gtk::ListBox::new();
            let row = gtk::ListBoxRow::builder().child(&label("Editor", &[])).tooltip_text("Editor de texto").build();
            row.set_widget_name("w:7");
            sources.append(&row);
            let opened = Rc::new(Cell::new(false));
            let t = Rc::new(Targets {
                window: gtk::ApplicationWindow::builder().build(),
                sources: sources.clone(),
                mic: gtk::Switch::new(),
                desktop: gtk::Switch::new(),
                cursor: gtk::CheckButton::new(),
                scrim: hbox(0),
                editor: ed.clone(),
                list_apps: Rc::default(),
                service_down: Rc::default(),
                open_editor: {
                    let opened = opened.clone();
                    Rc::new(move || opened.set(true))
                },
            });
            let layers = || state.borrow().collections["work"].scenes[0].layers.clone();
            let pick = |d: &gtk::Window, kind: &str| {
                find(d.upcast_ref(), &format!("add-kind-{kind}")).and_downcast::<gtk::ToggleButton>().unwrap().set_active(true);
            };
            let act = |d: &gtk::Window| {
                let b = find(d.upcast_ref(), "add-act").and_downcast::<gtk::Button>().unwrap();
                assert!(b.is_sensitive(), "the action is on");
                b.emit_clicked();
                spin(0.1);
            };
            let note = |d: &gtk::Window| find(d.upcast_ref(), "add-note").and_downcast::<gtk::Label>().unwrap().label().to_string();

            // a camera
            open(&t);
            let d = dialog().expect("the dialog");
            pick(&d, "Camera");
            act(&d);
            assert!(dialog().is_none(), "closed once added");
            let l = layers();
            assert_eq!(l.len(), 2);
            assert_eq!(l[1].source, SceneSource::Camera { node: "cam-1".into(), name: "Webcam".into() });

            // a lower third: its two lines
            open(&t);
            let d = dialog().unwrap();
            pick(&d, "Text");
            let b = find(d.upcast_ref(), "add-act").and_downcast::<gtk::Button>().unwrap();
            assert!(!b.is_sensitive(), "no name yet: nothing to add");
            find(d.upcast_ref(), "add-text-name").and_downcast::<gtk::Entry>().unwrap().set_text("Marina Duarte");
            find(d.upcast_ref(), "add-text-subtitle").and_downcast::<gtk::Entry>().unwrap().set_text("Oficina de Rust");
            act(&d);
            assert_eq!(layers()[2].source, SceneSource::NameTag { title: "Marina Duarte".into(), subtitle: "Oficina de Rust".into() });

            // an area of a screen: the part typed, kept inside the screen; its place has the crop's shape
            open(&t);
            let d = dialog().unwrap();
            pick(&d, "Area");
            let mut s = Vec::new();
            spins(d.upcast_ref(), &mut s);
            assert_eq!(s.len(), 4);
            assert_eq!(s.iter().map(|s| s.value() as u32).collect::<Vec<_>>(), vec![640, 360, 1280, 720], "the screen's middle half first");
            for (s, v) in s.iter().zip([100.0, 50.0, 800.0, 450.0]) {
                s.set_value(v);
            }
            s[2].set_value(9000.0);
            assert_eq!(s[2].value() as u32, 2560 - 100, "never wider than the screen from its corner");
            s[2].set_value(800.0);
            act(&d);
            let area = layers().into_iter().find(|l| l.crop.is_some()).expect("the area's layer");
            assert_eq!(area.source, SceneSource::Monitor { connector: "DP-1".into() });
            assert_eq!(area.crop, Some(Rect { x: 100, y: 50, width: 800, height: 450 }));
            let p = area.place;
            assert!((f64::from(p.width) / f64::from(p.height) - 800.0 / 450.0).abs() < 0.01, "{p:?}");

            // while recording: nothing added, and why
            ed.set_context(Profile::Work, &offered(), false);
            let before = layers();
            open(&t);
            let d = dialog().unwrap();
            pick(&d, "Camera");
            act(&d);
            assert_eq!(layers(), before);
            assert_eq!(note(&d), tr("The scenes do not change while recording: add it when the recording ends."));
            assert!(dialog().is_some(), "it stays open, saying why");
            d.close();
            spin(0.05);

            // a window whose borders are to be cut: the Studio's source, then the scene editor on its layer
            open(&t);
            let d = dialog().unwrap();
            pick(&d, "Window");
            find(d.upcast_ref(), "add-crop-borders").and_downcast::<gtk::CheckButton>().unwrap().set_active(true);
            act(&d);
            assert_eq!(sources.selected_row().map(|r| r.widget_name().to_string()), Some("w:7".into()));
            assert!(opened.get(), "the scene editor opened");
            assert!(dialog().is_none());

            // the scene full: said, nothing added
            ed.set_context(Profile::Work, &offered(), true);
            while layers().len() < MAX_LAYERS {
                state.borrow_mut().collections.get_mut("work").unwrap().scenes[0]
                    .layers
                    .push(crate::scenes::full(SceneSource::NameTag { title: "x".into(), subtitle: String::new() }));
            }
            open(&t);
            let d = dialog().unwrap();
            pick(&d, "Camera");
            act(&d);
            assert_eq!(layers().len(), MAX_LAYERS);
            assert!(note(&d).contains(&MAX_LAYERS.to_string()), "{}", note(&d));
            d.close();
            spin(0.05);
            let _ = std::fs::remove_dir_all(&dir);
        });
    }
}

#[cfg(test)]
mod more_tests {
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
        crate::on_private_display("add_source::more_tests::the_dialog_adds_a_colour_and_a_programs_sound");
    }

    /// [`the_dialog_shows_only_what_can_be_added`] on every run of the tests, on a private display.
    #[test]
    fn the_dialog_shows_only_what_can_be_added_on_a_private_display() {
        crate::on_private_display("add_source::more_tests::the_dialog_shows_only_what_can_be_added");
    }

    /// Whether `w` and every widget above it are visible.
    fn up_visible(w: &gtk::Widget) -> bool {
        let mut c = Some(w.clone());
        while let Some(x) = c {
            if !x.is_visible() {
                return false;
            }
            c = x.parent();
        }
        true
    }

    /// Esc closes the dialog; the search takes the panel with it (the chosen kind hidden, the first shown is chosen;
    /// none shown, no panel and no action, and why); only what can be added has an action (none offered, a full scene:
    /// the note says why, a full scene in the warning's colour); the system's approval shows only for what is
    /// captured; an area's screen row shows whole above its drawing; without the service an empty list says so.
    #[test]
    #[ignore = "needs a display (headless: xvfb-run -a)"]
    fn the_dialog_shows_only_what_can_be_added() {
        crate::on_gtk(|| {
            let dir = cast_core::testing::path("kalango-cast-app-add-source-shown");
            let _ = std::fs::create_dir_all(&dir);
            let scenes = Rc::new(RefCell::new(crate::scenes::Scenes::default()));
            let saver = crate::scenes::Saver::new(scenes.clone(), dir.join("cenas.json"), true);
            let (_page, editor) = crate::scene_editor::page(scenes.clone(), saver);
            let mut offered = crate::model::SourceList::default();
            offered.monitors.push(crate::model::MonitorInfo {
                connector: "Virtual-1".into(),
                name: String::new(),
                width: 640,
                height: 360,
                refresh_hz: 60.0,
            });
            editor.set_context(crate::model::Profile::Work, &offered, true);
            let window = gtk::ApplicationWindow::builder().build();
            let service_down: Rc<RefCell<Option<String>>> = Rc::default();
            let t = Rc::new(Targets {
                window: window.clone(),
                sources: gtk::ListBox::new(),
                mic: gtk::Switch::new(),
                desktop: gtk::Switch::new(),
                cursor: gtk::CheckButton::new(),
                scrim: gtk::Box::new(gtk::Orientation::Horizontal, 0),
                editor: editor.clone(),
                open_editor: Rc::new(|| ()),
                list_apps: Rc::default(),
                service_down: service_down.clone(),
            });
            let note = |root: &gtk::Widget| all(root).into_iter().find(|w| w.widget_name() == "add-note").and_downcast::<gtk::Label>().unwrap();
            let act = |root: &gtk::Widget| all(root).into_iter().find(|w| w.widget_name() == "add-act").and_downcast::<gtk::Button>().unwrap();
            open(&t);
            settle();
            let d = dialog();
            let root: gtk::Widget = d.clone().upcast();
            // a camera with none offered: why, and no action
            find::<gtk::ToggleButton>(&root, tr("Camera")).set_active(true);
            settle();
            assert_eq!(note(&root).label(), tr("No camera is offered right now."));
            assert!(!act(&root).is_visible(), "no action with nothing to add");
            // a screen with none listed and no service: the service is said, not the compositor
            *service_down.borrow_mut() = Some("serviço parado".into());
            find::<gtk::ToggleButton>(&root, tr("Whole screen")).set_active(true);
            settle();
            assert_eq!(note(&root).label(), "serviço parado");
            assert!(!act(&root).is_visible());
            *service_down.borrow_mut() = None;
            // an area: its screen's row shows whole above the drawing
            find::<gtk::ToggleButton>(&root, tr("Screen area")).set_active(true);
            settle();
            let scroll = all(&root)
                .into_iter()
                .find_map(|w| w.downcast::<gtk::ScrolledWindow>().ok().filter(|s| s.is_visible() && up_visible(s.upcast_ref())))
                .unwrap();
            let row = all(scroll.upcast_ref()).into_iter().find_map(|w| w.downcast::<gtk::ListBoxRow>().ok()).expect("the screen's row");
            assert!(scroll.height() >= row.height(), "the row is cut: {} < {}", scroll.height(), row.height());
            assert!(act(&root).is_visible() && act(&root).is_sensitive());
            // the approval: a capture's, not a text's
            let consent = find::<gtk::Label>(&root, tr("The system approves the capture"));
            assert!(up_visible(consent.upcast_ref()));
            find::<gtk::ToggleButton>(&root, tr("Text")).set_active(true);
            settle();
            assert!(!up_visible(consent.upcast_ref()), "a text is not a capture");
            // the search: the chosen kind hidden, the first shown is chosen and the panel follows it
            let entry = all(&root).into_iter().find_map(|w| w.downcast::<gtk::Entry>().ok()).unwrap();
            entry.set_text(&tr("Microphone").to_lowercase());
            settle();
            let mic = find::<gtk::ToggleButton>(&root, tr("Microphone"));
            assert!(mic.is_active(), "the first kind shown is chosen");
            assert!(texts(&root).iter().any(|x| x == tr("Turn on the microphone")), "the panel is the microphone's");
            entry.set_text("zzzz");
            settle();
            let none = all(&root).into_iter().find(|w| w.widget_name() == "add-no-kind").and_downcast::<gtk::Label>().unwrap();
            assert!(none.is_visible() && none.label().contains("zzzz"));
            assert!(!act(&root).is_visible(), "nothing to add");
            assert!(!up_visible(note(&root).upcast_ref()), "no panel of a hidden kind");
            entry.set_text("");
            settle();
            assert!(!none.is_visible() && up_visible(note(&root).upcast_ref()));
            // Esc closes it
            let keys: Vec<gtk::EventControllerKey> =
                d.observe_controllers().into_iter().flatten().filter_map(|c| c.downcast::<gtk::EventControllerKey>().ok()).collect();
            use gtk::glib::translate::IntoGlib;
            for k in &keys {
                let _: bool = k.emit_by_name("key-pressed", &[&gtk::gdk::Key::Escape.into_glib(), &0u32, &gtk::gdk::ModifierType::empty()]);
            }
            settle();
            assert!(!d.is_visible(), "Esc closes the dialog");
            // a full scene: a picture cannot go in, said in the warning's colour, and no action
            for i in 0..crate::scenes::MAX_LAYERS {
                let _ = editor.add_to_scene_on_air(SceneSource::NameTag { title: format!("n{i}"), subtitle: String::new() }, None);
            }
            open(&t);
            settle();
            let d = dialog();
            let root: gtk::Widget = d.clone().upcast();
            find::<gtk::ToggleButton>(&root, tr("Image")).set_active(true);
            settle();
            assert!(note(&root).label().contains(&crate::scenes::MAX_LAYERS.to_string()), "{}", note(&root).label());
            assert!(note(&root).has_css_class("add-warn"));
            assert!(!act(&root).is_visible());
            d.close();
            window.destroy();
            let _ = std::fs::remove_dir_all(&dir);
        });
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
                open_editor: Rc::new(|| ()),
                list_apps,
                service_down: Rc::default(),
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
