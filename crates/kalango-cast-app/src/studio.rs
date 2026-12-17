//! The window of the Kalango Cast as the Design System draws it (page "34 · Kalango Cast", frame "Estúdio"): the rail and
//! the toolbar of the sibling apps (Mind, Train), the session bar, the scenes column, the preview and the program, the
//! markers, the sources, the mixer, the output health and the Director's strip. Every number here comes from the
//! design (`scripts/arvore.py`); the widgets the app's logic drives (`app.rs`) keep their names, only their place
//! changes. What the engine does not do yet shows the true empty state, never made-up data.

use cast_core::tr;
use gtk::prelude::*;
use gtk::{gdk, glib};

use crate::app::{Widgets, LOGO};
use crate::model::Profile;
use crate::ui::widgets::{hbox, icon, label, line_height, spacer, vbox};

/// The rail's destinations, in the design's order (Ajustes sits apart at the foot).
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Section {
    Studio,
    SceneEditor,
    Audio,
    Recording,
    Broadcast,
    Director,
    Captions,
    AfterRecording,
    Performance,
    Control,
    Settings,
}

impl Section {
    pub const RAIL: [Section; 10] = [
        Section::Studio,
        Section::SceneEditor,
        Section::Audio,
        Section::Recording,
        Section::Broadcast,
        Section::Director,
        Section::Captions,
        Section::AfterRecording,
        Section::Performance,
        Section::Control,
    ];

    pub fn key(self) -> &'static str {
        match self {
            Section::Studio => "studio",
            Section::SceneEditor => "scene-editor",
            Section::Audio => "audio",
            Section::Recording => "recording",
            Section::Broadcast => "broadcast",
            Section::Director => "director",
            Section::Captions => "captions",
            Section::AfterRecording => "after-recording",
            Section::Performance => "performance",
            Section::Control => "control",
            Section::Settings => "settings",
        }
    }

    pub fn title(self) -> &'static str {
        match self {
            Section::Studio => tr("Studio"),
            Section::SceneEditor => tr("Scene editor"),
            Section::Audio => tr("Audio"),
            Section::Recording => tr("Recording session"),
            Section::Broadcast => tr("Broadcast"),
            Section::Director => tr("AI Director"),
            Section::Captions => tr("Captions"),
            Section::AfterRecording => tr("After recording"),
            Section::Performance => tr("Performance"),
            Section::Control => tr("Control"),
            Section::Settings => tr("Settings"),
        }
    }

    /// The icon of the rail (the design's `icon/…`); `None` draws the record mark (two circles in the design).
    fn icon(self) -> Option<&'static str> {
        Some(match self {
            Section::Studio => "video",
            Section::SceneEditor => "crop",
            Section::Audio => "sliders",
            Section::Recording => return None,
            Section::Broadcast => "broadcast",
            Section::Director => "spark",
            Section::Captions => "captions",
            Section::AfterRecording => "timeline",
            Section::Performance => "gauge",
            Section::Control => "keyboard",
            Section::Settings => "gear",
        })
    }
}

/// `(width, height)` of the first window: `$KALANGO_CAST_TAMANHO` (`1792x962`, the design's window) or 1280 × 800.
pub fn initial_size() -> (i32, i32) {
    std::env::var("KALANGO_CAST_TAMANHO")
        .ok()
        .and_then(|s| {
            let (a, b) = s.split_once('x')?;
            Some((a.parse().ok()?, b.parse().ok()?))
        })
        .unwrap_or((1280, 800))
}

fn app_icon(px: i32) -> gtk::Image {
    let img = match gdk::Texture::from_bytes(&glib::Bytes::from_static(LOGO)) {
        Ok(t) => gtk::Image::from_paintable(Some(&t)),
        Err(_) => gtk::Image::new(),
    };
    img.set_pixel_size(px);
    img
}

/// The record mark of the rail: a ring and a dot (the design draws it with two ellipses, not a vector).
fn rec_mark(classes: &[&str]) -> gtk::DrawingArea {
    let d = gtk::DrawingArea::new();
    d.set_content_width(24);
    d.set_content_height(24);
    d.set_can_target(false);
    for c in classes {
        d.add_css_class(c);
    }
    d.set_draw_func(|w, cr, width, height| {
        let c = w.color();
        cr.set_source_rgba(f64::from(c.red()), f64::from(c.green()), f64::from(c.blue()), f64::from(c.alpha()));
        let (cx, cy) = (f64::from(width) / 2.0, f64::from(height) / 2.0);
        cr.set_line_width(1.5);
        cr.arc(cx, cy, 5.25, 0.0, std::f64::consts::TAU);
        let _ = cr.stroke();
        cr.arc(cx, cy, 2.5, 0.0, std::f64::consts::TAU);
        let _ = cr.fill();
    });
    d
}

fn sized(w: &impl IsA<gtk::Widget>, width: i32, height: i32) {
    w.set_size_request(width, height);
}

/// A small caps section title of the design (10 px SemiBold, dim).
fn caps(text: &str) -> gtk::Label {
    let l = label(text, &["caps"]);
    line_height(&l, 12);
    l
}

/// A panel of the second row (radius 8, surface, border) with its 13 px SemiBold title, an optional subtitle and
/// whatever goes on the right of the title.
fn panel(title: &str, subtitle: Option<&str>) -> (gtk::Box, gtk::Box, gtk::Box) {
    let p = vbox(0);
    p.add_css_class("studio-panel");
    let head = hbox(8);
    head.add_css_class("studio-panel-head");
    let t = label(title, &["t13", "semibold"]);
    line_height(&t, 16);
    // the design puts the title 12 px below the panel's top, 2 px above the middle of the head's buttons
    t.set_valign(gtk::Align::Start);
    t.set_margin_top(3);
    head.append(&t);
    if let Some(s) = subtitle {
        let s = label(s, &["t12", "muted"]);
        line_height(&s, 15);
        s.set_valign(gtk::Align::Start);
        s.set_margin_top(4);
        head.append(&s);
    }
    head.append(&spacer());
    p.append(&head);
    let body = vbox(2);
    body.add_css_class("studio-panel-body");
    body.set_vexpand(true);
    p.append(&body);
    (p, head, body)
}

/// A small button of the design that the engine cannot honour yet: drawn, insensitive, with the reason as tooltip.
fn not_yet_button(text: &str, icon_name: Option<&'static str>, why: &str) -> gtk::Button {
    let inner = hbox(6);
    if let Some(i) = icon_name {
        inner.append(&icon(i, 14, &["muted-fg"]));
    }
    if !text.is_empty() {
        inner.append(&label(text, &["t12"]));
    } else {
        // an icon alone sits in the middle of its button, as in the design
        inner.set_halign(gtk::Align::Center);
    }
    let b = gtk::Button::builder().child(&inner).css_classes(["studio-btn"]).sensitive(false).build();
    b.set_tooltip_text(Some(why));
    b
}

/// The empty state of a region whose data the engine does not give yet.
fn empty_state(icon_name: &'static str, title: &str, body: &str) -> gtk::Box {
    let b = vbox(8);
    b.set_valign(gtk::Align::Center);
    b.set_halign(gtk::Align::Center);
    b.set_vexpand(true);
    b.add_css_class("studio-empty");
    let tile = hbox(0);
    tile.add_css_class("studio-empty-tile");
    tile.set_halign(gtk::Align::Center);
    tile.append(&icon(icon_name, 40, &["accent-fg"]));
    b.append(&tile);
    let t = label(title, &["t13", "semibold"]);
    t.set_halign(gtk::Align::Center);
    t.set_xalign(0.5);
    b.append(&t);
    let s = label(body, &["t12", "muted"]);
    s.set_halign(gtk::Align::Center);
    s.set_xalign(0.5);
    s.set_justify(gtk::Justification::Center);
    s.set_wrap(true);
    s.set_max_width_chars(46);
    b.append(&s);
    b
}

/// What the toolbar's menu offers: every entry does something real, with its key where it has one.
#[derive(Clone, Copy, Debug, PartialEq)]
enum MenuItem {
    Settings,
    Folder,
    Shortcuts,
    About,
    Quit,
}

impl MenuItem {
    const ALL: [MenuItem; 5] = [MenuItem::Settings, MenuItem::Folder, MenuItem::Shortcuts, MenuItem::About, MenuItem::Quit];

    fn title(self) -> &'static str {
        match self {
            MenuItem::Settings => tr("Settings"),
            MenuItem::Folder => tr("Open the recordings folder"),
            MenuItem::Shortcuts => tr("Keyboard shortcuts"),
            MenuItem::About => tr("About Kalango Cast"),
            MenuItem::Quit => tr("Quit"),
        }
    }

    /// Its key, as GTK reads it, and as the menu shows it.
    fn key(self) -> Option<(&'static str, &'static str)> {
        match self {
            MenuItem::Settings => Some(("<Control>comma", "Ctrl+,")),
            MenuItem::Shortcuts => Some(("<Control>question", "Ctrl+?")),
            MenuItem::Quit => Some(("<Control>q", "Ctrl+Q")),
            MenuItem::Folder | MenuItem::About => None,
        }
    }
}

/// The toolbar's menu: Settings, the recordings folder, the keyboard shortcuts (on Control), About and quitting (the
/// window closes as its own button closes it: a recording running is finished first); the keys work from anywhere in
/// the window.
fn menu_popover(
    button: &gtk::Button,
    window: &gtk::ApplicationWindow,
    go: std::rc::Rc<dyn Fn(Section)>,
    folder: std::rc::Rc<std::cell::RefCell<std::path::PathBuf>>,
) {
    let pop = gtk::Popover::new();
    pop.set_parent(button);
    pop.add_css_class("app-menu");
    let col = vbox(2);
    let run = {
        let (window, go, folder) = (window.clone(), go.clone(), folder.clone());
        std::rc::Rc::new(move |item: MenuItem| match item {
            MenuItem::Settings => go(Section::Settings),
            MenuItem::Shortcuts => go(Section::Control),
            MenuItem::Folder => {
                let dir = folder.borrow().clone();
                crate::dialogs::reveal(window.upcast_ref(), crate::dialogs::Reveal::Folder(dir));
            }
            MenuItem::About => crate::dialogs::about(window.upcast_ref()),
            MenuItem::Quit => window.close(),
        })
    };
    let keys = gtk::ShortcutController::new();
    keys.set_scope(gtk::ShortcutScope::Global);
    for item in MenuItem::ALL {
        let inner = hbox(16);
        let t = label(item.title(), &["t12"]);
        t.set_hexpand(true);
        t.set_xalign(0.0);
        inner.append(&t);
        if let Some((trigger, shown)) = item.key() {
            inner.append(&label(shown, &["t11", "muted"]));
            let run = run.clone();
            let action = gtk::CallbackAction::new(move |_, _| {
                run(item);
                glib::Propagation::Stop
            });
            if let Some(t) = gtk::ShortcutTrigger::parse_string(trigger) {
                keys.add_shortcut(gtk::Shortcut::new(Some(t), Some(action)));
            }
        }
        let b = gtk::Button::builder().child(&inner).css_classes(["flat", "app-menu-item"]).build();
        b.set_widget_name(&format!("menu-{item:?}").to_lowercase());
        let (pop2, run) = (pop.clone(), run.clone());
        b.connect_clicked(move |_| {
            pop2.popdown();
            run(item);
        });
        col.append(&b);
    }
    window.add_controller(keys);
    pop.set_child(Some(&col));
    button.connect_clicked(move |_| pop.popup());
}

/// A line of text turned 90° (read from top to bottom, as the design's folded Director strip): GTK 4 labels cannot
/// turn, so the label sits in a `Fixed` that rotates its child; [`set_vertical_text`] changes it.
fn vertical_text(text: &str, classes: &[&str]) -> (gtk::Fixed, gtk::Label) {
    let l = label("", classes);
    let fixed = gtk::Fixed::new();
    fixed.set_halign(gtk::Align::Center);
    fixed.put(&l, 0.0, 0.0);
    set_vertical_text(&fixed, &l, text);
    (fixed, l)
}

/// The turned line says `text`: the box takes its new length (measured with the label's own style, once it has one:
/// again when it is shown, so a line measured before its style is never cut).
fn set_vertical_text(fixed: &gtk::Fixed, l: &gtk::Label, text: &str) {
    l.set_label(text);
    let (_, natural_w, _, _) = l.measure(gtk::Orientation::Horizontal, -1);
    let (_, natural_h, _, _) = l.measure(gtk::Orientation::Vertical, -1);
    fixed.set_size_request(natural_h, natural_w);
    let t = gtk::gsk::Transform::new().translate(&gtk::graphene::Point::new(natural_h as f32, 0.0)).rotate(90.0);
    fixed.set_child_transform(l, Some(&t));
}

/// With `$KALANGO_CAST_GEOMETRIA=<file>`: once the window is drawn, writes the box of every widget that has a name or a
/// class of the Studio (`x y w h`, window coordinates) so a capture can be measured against the design.
fn write_geometry_later(window: &gtk::ApplicationWindow) {
    let Some(path) = std::env::var_os("KALANGO_CAST_GEOMETRIA") else { return };
    let win = window.clone();
    glib::timeout_add_local_once(std::time::Duration::from_millis(2500), move || {
        let root: gtk::Widget = win.clone().upcast();
        let mut out = String::new();
        fn walk(w: &gtk::Widget, root: &gtk::Widget, out: &mut String, depth: usize) {
            let name = w.widget_name();
            let classes: Vec<String> = w.css_classes().iter().map(|c| c.to_string()).collect();
            let named = !name.starts_with("Gtk") && !name.is_empty();
            if named || !classes.is_empty() || depth < 6 {
                if let Some(r) = w.compute_bounds(root) {
                    let tag = if named { name.to_string() } else { classes.join(".") };
                    let text = w.downcast_ref::<gtk::Label>().map(|l| format!(" \"{}\"", l.label())).unwrap_or_default();
                    #[allow(deprecated)]
                    let (m, p) = (w.style_context().margin(), w.style_context().padding());
                    let text = if (m.top(), m.bottom(), m.left(), m.right(), p.top(), p.left()) != (0, 0, 0, 0, 0, 0) {
                        format!(
                            "{text} m[{} {} {} {}] p[{} {} {} {}]",
                            m.top(),
                            m.right(),
                            m.bottom(),
                            m.left(),
                            p.top(),
                            p.right(),
                            p.bottom(),
                            p.left()
                        )
                    } else {
                        text
                    };
                    // the widget's minimum width too: what holds a window wide
                    let (min_w, _, _, _) = w.measure(gtk::Orientation::Horizontal, -1);
                    out.push_str(&format!(
                        "{}{} {:.0} {:.0} {:.0} {:.0}{} min={min_w}\n",
                        "  ".repeat(depth.min(12)),
                        tag,
                        r.x(),
                        r.y(),
                        r.width(),
                        r.height(),
                        text
                    ));
                }
            }
            let mut c = w.first_child();
            while let Some(ch) = c {
                if ch.is_visible() {
                    walk(&ch, root, out, depth + 1);
                }
                c = ch.next_sibling();
            }
        }
        walk(&root, &root, &mut out, 0);
        let _ = std::fs::write(&path, out);
    });
}

fn divider_h() -> gtk::Box {
    let d = hbox(0);
    d.add_css_class("hline");
    d
}

/// The Studio's breakpoints (the design's "Janela estreita · como a tela cede"): ≥ 1600 px the design's layout; below
/// 1600 the second row's side panels narrow; below 1280 the scenes column becomes a strip above the rows; below 1100 the
/// preview becomes a tab beside the program ("Programa | Prévia"), the transitions a row under them, and the session bar
/// keeps only what records (no service badge, no studio mode); below 1024 the second row and the Director become tabs
/// (Mixer open). Nothing disappears, nothing scrolls sideways; recording stays on top.
pub struct Responsive {
    sidebar: gtk::ScrolledWindow,
    scene_strip: gtk::Box,
    row1: gtk::Box,
    left_col: gtk::Box,
    top_left: gtk::Box,
    preview_col: gtk::Box,
    program_col: gtk::Box,
    program_box: gtk::Box,
    /// The headers of the preview and the program ("PRÉVIA", "NO AR"): replaced by the tabs below 1100 px.
    heads: [gtk::Box; 2],
    /// "Programa | Prévia" and the ON AIR badge (below 1100 px); `view_seg` holds the two tabs.
    view_tabs: gtk::Box,
    view_seg: gtk::Box,
    transitions: gtk::Box,
    /// Pushes "Switch" to the end of the transitions' row (below 1100 px).
    transitions_gap: gtk::Box,
    markers: gtk::Box,
    /// Where the markers go below 1100 px: after the second row (the design puts the tabs right under the transitions).
    center: gtk::Box,
    row2: gtk::Box,
    row2_tabs: gtk::Box,
    /// Sources, mixer, output health, and the Director's panel (a tab below 1024 px, the strip at the right above).
    panels: [gtk::Box; 4],
    director_strip: gtk::Box,
    /// The session bar's "Studio mode" and service badge: they leave narrow windows, as in the design.
    studio_mode: gtk::Box,
    /// Studio mode on: the Preview and the transitions beside the Program (off: the Program alone).
    studio: std::cell::Cell<bool>,
    /// The Preview's empty state (what the capture is, "Show the preview") and where it goes with studio mode off: the
    /// Program's empty place, in place of the Program's own empty state.
    preview_empty: gtk::Box,
    preview_slot: gtk::Box,
    program_slot: gtk::Box,
    program_empty: gtk::Box,
    /// The mixer's "Isolar voz" (it opens Kalango Audio): only at the widest level.
    mixer_extras: Vec<gtk::Widget>,
    service_chip: gtk::Label,
    /// The session bar: record, broadcast, pause and mark sit in its middle, and at its end in a narrow window (as the
    /// design), where the service badge and the studio mode leave.
    session: gtk::CenterBox,
    session_actions: gtk::Box,
    session_end: gtk::Box,
    /// The open tab of the second row below 1024 px (0 Mixer, 1 Sources, 2 Health, 3 Director: the design's order).
    tab: std::cell::Cell<usize>,
    /// The open view below 1100 px (0 Program, 1 Preview).
    view: std::cell::Cell<usize>,
    level: std::cell::Cell<i32>,
}

/// The least height of the markers panel and of the Program: what the design gives them (153 px, 439 px) is what the
/// first row stretches them to at its size; a banner (one line: 70 px, two: 85 px) takes its height from them, never
/// from the second row, which would be cut at the window's bottom.
const MARKERS_MIN_H: i32 = 56;
const PROGRAM_MIN_H: i32 = 300;
/// What the Studio shows at a breakpoint level ([`level_of`]).
#[derive(Clone, Copy, Debug, PartialEq)]
struct Layout {
    scenes_column: bool,
    scene_strip: bool,
    /// "Programa | Prévia" tabs (one view at a time), the transitions as a row under it.
    view_tabs: bool,
    /// The service badge and the studio mode in the session bar.
    bar_extras: bool,
    /// The second row and the Director as tabs (and no Director strip).
    panel_tabs: bool,
}

fn layout(level: i32) -> Layout {
    Layout { scenes_column: level <= 1, scene_strip: level >= 2, view_tabs: level >= 3, bar_extras: level <= 2, panel_tabs: level >= 4 }
}

/// The second row's tabs in the design's order, and the panel each opens (an index into `Responsive::panels`).
const PANEL_TABS: [usize; 4] = [1, 0, 2, 3];

/// Moves `w` to the end of `to` (from whatever box holds it).
fn move_to(w: &gtk::Box, to: &gtk::Box) {
    if w.parent().as_ref() == Some(to.upcast_ref()) {
        return;
    }
    if let Some(from) = w.parent().and_downcast::<gtk::Box>() {
        from.remove(w);
    }
    to.append(w);
}

/// The breakpoint level of a window width.
pub fn level_of(width: i32) -> i32 {
    match width {
        w if w >= 1600 => 0,
        w if w >= 1280 => 1,
        w if w >= 1100 => 2,
        w if w >= 1024 => 3,
        _ => 4,
    }
}

impl Responsive {
    /// Lays the Studio out for a window `width` (cheap when the level does not change).
    pub fn adapt(&self, width: i32) {
        self.apply(level_of(width));
    }

    fn apply(&self, level: i32) {
        if level == self.level.get() {
            return;
        }
        self.level.set(level);
        let l = layout(level);
        self.sidebar.set_visible(l.scenes_column);
        self.studio_mode.set_visible(l.bar_extras);
        for x in &self.mixer_extras {
            x.set_visible(level == 0);
        }
        self.service_chip.set_visible(l.bar_extras);
        if l.bar_extras {
            self.session.set_end_widget(Some(&self.session_end));
            self.session.set_center_widget(Some(&self.session_actions));
        } else {
            self.session.set_center_widget(None::<&gtk::Widget>);
            self.session.set_end_widget(Some(&self.session_actions));
        }
        self.scene_strip.set_visible(l.scene_strip);
        // one view at a time under "Programa | Prévia"; the transitions a row under it, the markers after the panels
        self.view_tabs.set_visible(l.view_tabs);
        for h in &self.heads {
            h.set_visible(!l.view_tabs);
        }
        // studio mode off: the Program alone (no Preview, no transitions, no "Programa | Prévia" tabs)
        let studio = self.studio.get();
        self.view_seg.set_visible(studio);
        self.program_col.set_visible(!studio || !l.view_tabs || self.view.get() == 0);
        self.preview_col.set_visible(studio && (!l.view_tabs || self.view.get() == 1));
        self.transitions.set_visible(studio);
        if studio {
            move_to(&self.preview_empty, &self.preview_slot);
        } else {
            move_to(&self.preview_empty, &self.program_slot);
        }
        self.program_empty.set_visible(studio);
        let row = if l.view_tabs { gtk::Orientation::Horizontal } else { gtk::Orientation::Vertical };
        self.transitions.set_orientation(row);
        self.transitions.set_margin_top(if l.view_tabs { 0 } else { 25 });
        self.transitions_gap.set_visible(l.view_tabs);
        self.top_left.set_orientation(if l.view_tabs { gtk::Orientation::Vertical } else { gtk::Orientation::Horizontal });
        self.top_left.set_hexpand(l.view_tabs);
        self.preview_col.set_hexpand(l.view_tabs);
        // studio mode off: the Program takes the first row, the markers under it
        self.left_col.set_visible(studio);
        if l.view_tabs {
            move_to(&self.markers, &self.center);
        } else if !studio {
            move_to(&self.markers, &self.program_col);
        } else {
            move_to(&self.markers, &self.left_col);
        }
        self.markers.set_vexpand(studio);
        for (i, b) in self.view_seg.observe_children().into_iter().flatten().filter_map(|o| o.downcast::<gtk::Widget>().ok()).enumerate() {
            if i == self.view.get() {
                b.add_css_class("on");
            } else {
                b.remove_css_class("on");
            }
        }
        let stacked = level >= 3;
        self.row1.set_orientation(if stacked { gtk::Orientation::Vertical } else { gtk::Orientation::Horizontal });
        if stacked {
            self.row1.reorder_child_after(&self.left_col, Some(&self.program_col));
        } else {
            self.row1.reorder_child_after(&self.program_col, Some(&self.left_col));
        }
        self.left_col.set_hexpand(stacked);
        self.markers.set_hexpand(stacked);
        // side by side, the row takes a banner's height from the markers and the Program; stacked (the narrow window
        // scrolls), each keeps the design's height
        self.markers.set_size_request(if stacked || !studio { -1 } else { 600 }, if stacked || !studio { 153 } else { MARKERS_MIN_H });
        self.program_box.set_size_request(-1, if stacked { 439 } else { PROGRAM_MIN_H });
        let [sources, mixer, health, director] = &self.panels;
        let (sw, hw) = if level == 0 { (360, 320) } else { (300, 280) };
        let tabs = l.panel_tabs;
        self.row2_tabs.set_visible(tabs);
        self.director_strip.set_visible(!tabs);
        let open = PANEL_TABS[self.tab.get()];
        for (i, p) in self.panels.iter().enumerate() {
            // the Director's panel is a tab only; above 1024 px the Director is the strip at the right
            p.set_visible(if tabs { i == open } else { i != 3 });
            p.set_hexpand(tabs || std::ptr::eq(p, mixer));
        }
        sources.set_size_request(if tabs { -1 } else { sw }, 339);
        health.set_size_request(if tabs { -1 } else { hw }, 339);
        mixer.set_size_request(if tabs { -1 } else { 240 }, 339);
        director.set_size_request(-1, 339);
        for (i, b) in self.row2_tabs.observe_children().into_iter().flatten().filter_map(|o| o.downcast::<gtk::Widget>().ok()).enumerate() {
            if i == self.tab.get() {
                b.add_css_class("on");
            } else {
                b.remove_css_class("on");
            }
        }
        let _ = &self.row2;
    }
}

/// A page in a vertical scroll: on short or narrow windows (where columns stack) it scrolls instead of growing the
/// window; never sideways.
/// `w` filling a box whose size never comes from it: a live picture's natural size is its frames' (1920 × 1080),
/// which would otherwise grow the box it is in, and the page with it, while it shows.
pub(crate) fn unmeasured(w: &impl IsA<gtk::Widget>) -> gtk::Overlay {
    let o = gtk::Overlay::new();
    // (an empty box: it asks for no room and wants no more than it gets, so the box around decides)
    o.set_child(Some(&gtk::Box::new(gtk::Orientation::Vertical, 0)));
    o.add_overlay(w);
    o
}

/// The search box's width in a window `w` px wide, and whether the app's name and the Ctrl K chip are shown: the
/// design's 300 px, narrower below 760 px, and only the box below 560 px (the bar never holds the window wide).
fn toolbar_fit(w: i32) -> (i32, bool) {
    if w >= 760 {
        (300, true)
    } else if w >= 560 {
        (200, true)
    } else {
        (140, false)
    }
}

/// The Studio's "Broadcast" block while the live is on, from `live.status`: on the air once a destination is; before
/// that, or while every one that was on reconnects, it says so (never "On air" with nothing on the air).
/// The rule is the Streaming page's own ([`crate::broadcast::Air`]): its chip says the same.
pub(crate) fn live_badge_text(v: &serde_json::Value) -> String {
    use crate::broadcast::Air;
    // a destination on the air over a network slower than the live (it goes out late, or loses frames): said here too
    let slow = v["live"].as_array().is_some_and(|a| a.iter().any(|d| d["state"] == "live" && d["slow"] == true));
    match Air::of(v) {
        Air::Live if slow => tr("On air · slow network"),
        Air::Live => tr("On air"),
        Air::Reconnecting => tr("Reconnecting…"),
        Air::Connecting => tr("Connecting…"),
        Air::Off => tr("Off"),
    }
    .to_string()
}

/// A page in the window: it scrolls both ways where the window is smaller than it, so no page ever widens the window
/// (a window never shrinks back once a page has pushed it).
fn page_scroll(page: &impl IsA<gtk::Widget>) -> gtk::ScrolledWindow {
    gtk::ScrolledWindow::builder().hscrollbar_policy(gtk::PolicyType::Automatic).vexpand(true).hexpand(true).child(page).build()
}

pub fn build_widgets(application: &gtk::Application) -> Widgets {
    // the pages lay themselves out for the asked width before the first layout (a window never shrinks back)
    crate::ui::widgets::set_window_width(initial_size().0);
    let (w, h) = initial_size();
    let window = gtk::ApplicationWindow::builder()
        .application(application)
        .title("Kalango Cast")
        .default_width(w)
        .default_height(h)
        .css_classes(["cast"])
        .build();
    window.set_size_request(360, 420);
    gtk::Window::set_default_icon_name(crate::app::APP_ID);
    // a titlebar of nothing: the window keeps the client-side frame (resize edges) and draws its own toolbar
    let no_titlebar = hbox(0);
    no_titlebar.set_visible(false);
    window.set_titlebar(Some(&no_titlebar));

    // ---- rail (64 px): icon, divider, the 10 destinations, a gap, Ajustes
    let rail = vbox(4);
    rail.add_css_class("rail");
    rail.set_size_request(64, -1);
    let big = app_icon(36);
    big.set_halign(gtk::Align::Center);
    big.set_margin_top(12);
    rail.append(&big);
    let div = hbox(0);
    div.add_css_class("divider");
    div.set_halign(gtk::Align::Center);
    rail.append(&div);
    let stack = gtk::Stack::new();
    stack.set_transition_type(gtk::StackTransitionType::Crossfade);
    stack.set_transition_duration(160);
    stack.set_hexpand(true);
    // the window takes the size of the page on show, not of the widest page (each page adapts to the width)
    stack.set_hhomogeneous(false);
    stack.set_vhomogeneous(false);
    stack.set_vexpand(true);
    let mut navs: Vec<(Section, gtk::Button, gtk::Box)> = Vec::new();
    let mk_nav = |s: Section| {
        let b = gtk::Button::new();
        b.add_css_class("nav");
        b.set_widget_name(&format!("nav-{}", s.key()));
        b.set_tooltip_text(Some(s.title()));
        b.set_halign(gtk::Align::Center);
        let ov = gtk::Overlay::new();
        let ic: gtk::Widget = match s.icon() {
            Some(i) => icon(i, 24, &[]).upcast(),
            None => rec_mark(&[]).upcast(),
        };
        ic.set_size_request(44, 40);
        ov.set_child(Some(&ic));
        let marker = hbox(0);
        marker.add_css_class("nav-marker");
        marker.set_halign(gtk::Align::Start);
        marker.set_valign(gtk::Align::Center);
        marker.set_visible(false);
        ov.add_overlay(&marker);
        b.set_child(Some(&ov));
        b.update_property(&[gtk::accessible::Property::Label(s.title())]);
        (s, b, marker)
    };
    for s in Section::RAIL {
        let t = mk_nav(s);
        rail.append(&t.1);
        navs.push(t);
    }
    let gap = vbox(0);
    gap.set_vexpand(true);
    rail.append(&gap);
    let settings = mk_nav(Section::Settings);
    settings.1.set_margin_bottom(12);
    rail.append(&settings.1);
    navs.push(settings);
    let rail_handle = gtk::WindowHandle::new();
    // a short window scrolls the rail instead of holding the window tall (Ajustes stays at its foot when there is room)
    let rail_scroll = gtk::ScrolledWindow::builder().hscrollbar_policy(gtk::PolicyType::Never).vexpand(true).child(&rail).build();
    rail_handle.set_child(Some(&rail_scroll));

    // ---- toolbar (48 px): name, search (300 px), menu, window controls
    let toolbar = hbox(0);
    toolbar.add_css_class("toolbar");
    toolbar.set_widget_name("toolbar");
    let brand = label(tr("Kalango Cast"), &["app-title"]);
    brand.set_widget_name("brand");
    brand.set_hexpand(false);
    toolbar.append(&brand);
    // the recording indicator, in the header of every page (a recording of another program the person allowed
    // included): the red dot, what records, and its time
    let header_rec = hbox(6);
    header_rec.add_css_class("header-rec");
    header_rec.set_valign(gtk::Align::Center);
    header_rec.set_margin_start(14);
    let header_dot = gtk::Label::new(Some("●"));
    header_dot.add_css_class("header-rec-dot");
    header_rec.append(&header_dot);
    let header_rec_label = gtk::Label::new(None);
    header_rec_label.add_css_class("header-rec-text");
    header_rec.append(&header_rec_label);
    header_rec.set_visible(false);
    toolbar.append(&header_rec);
    toolbar.append(&spacer());
    let search = hbox(8);
    search.add_css_class("searchbox");
    search.set_widget_name("search");
    search.set_size_request(300, 32);
    search.set_hexpand(false);
    search.set_valign(gtk::Align::Center);
    search.append(&icon("spark", 14, &["accent-fg"]));
    let entry = gtk::Entry::new();
    entry.set_placeholder_text(Some(tr("Search or ask the Director: “cut to the screen”")));
    entry.set_hexpand(true);
    entry.set_width_chars(1);
    entry.set_widget_name("search-entry");
    // (put to work below, once the pages it opens are there: `crate::ask`)
    search.append(&entry);
    let kbd = label("Ctrl K", &["kbd"]);
    // a 17 px chip in the middle of the box, as drawn (not the box's full height)
    kbd.set_valign(gtk::Align::Center);
    line_height(&kbd, 15);
    search.append(&kbd);
    search.set_margin_end(10);
    search.set_margin_start(12);
    toolbar.append(&search);
    // a narrow window keeps the bar whole: the search box narrower, then the app's name and the chip go (the rail
    // has the logo; Ctrl+K still works)
    {
        let (search, brand, kbd) = (search.downgrade(), brand.downgrade(), kbd.downgrade());
        crate::ui::widgets::on_window_width(move |w| {
            let (Some(search), Some(brand), Some(kbd)) = (search.upgrade(), brand.upgrade(), kbd.upgrade()) else { return };
            let (width, whole) = toolbar_fit(w);
            search.set_size_request(width, 32);
            brand.set_visible(whole);
            kbd.set_visible(whole);
        });
    }
    let menu = gtk::Button::new();
    menu.add_css_class("toolbtn");
    menu.set_widget_name("menu");
    menu.set_child(Some(&icon("menu", 30, &["text2"])));
    menu.set_valign(gtk::Align::Center);
    menu.set_size_request(30, 30);
    menu.set_tooltip_text(Some(tr("Menu")));
    toolbar.append(&menu);
    let controls = hbox(8);
    controls.set_widget_name("controls");
    controls.set_margin_start(6);
    controls.set_valign(gtk::Align::Center);
    for (name, what) in [("min", "minimize"), ("max", "maximize"), ("close", "close")] {
        let b = gtk::Button::new();
        b.add_css_class("winctl");
        if name == "close" {
            b.add_css_class("close");
        }
        b.set_child(Some(&icon(name, 8, &[])));
        b.set_tooltip_text(Some(match what {
            "minimize" => tr("Minimize"),
            "maximize" => tr("Maximize"),
            _ => tr("Close"),
        }));
        let win = window.clone();
        b.connect_clicked(move |_| match what {
            "minimize" => win.minimize(),
            "maximize" => {
                if win.is_maximized() {
                    win.unmaximize()
                } else {
                    win.maximize()
                }
            }
            _ => win.close(),
        });
        controls.append(&b);
    }
    toolbar.append(&controls);
    let toolbar_handle = gtk::WindowHandle::new();
    toolbar_handle.set_child(Some(&toolbar));

    // ---- the session bar (64 px): where and what, record and broadcast, studio mode
    let session = hbox(0);
    session.add_css_class("session-bar");
    let where_ = vbox(3);
    where_.set_valign(gtk::Align::Center);
    // never touching the recording block where the window is at its narrowest
    where_.set_margin_end(16);
    let crumb = label(tr("Studio"), &["t11", "muted"]);
    line_height(&crumb, 13);
    where_.append(&crumb);
    let title = label(tr("New recording"), &["t16", "semibold"]);
    line_height(&title, 19);
    where_.append(&title);
    let session_center = gtk::CenterBox::new();
    session_center.set_hexpand(true);
    session_center.set_start_widget(Some(&where_));

    // the recording block (188 × 40): dot, state, timer, the record/stop button (the logic drives them)
    let rec = hbox(8);
    rec.add_css_class("rec-block");
    rec.set_size_request(188, 40);
    let dot = gtk::DrawingArea::builder().content_width(16).content_height(16).valign(gtk::Align::Center).build();
    rec.append(&dot);
    let rec_text = vbox(0);
    rec_text.set_valign(gtk::Align::Center);
    rec_text.set_hexpand(true);
    rec.set_hexpand(false);
    let state_label = label("", &["rec-state"]);
    line_height(&state_label, 12);
    let timer_label = label("00:00", &["rec-timer", "tnum"]);
    line_height(&timer_label, 21);
    rec_text.append(&state_label);
    rec_text.append(&timer_label);
    rec.append(&rec_text);
    let record_btn = gtk::Button::builder().label(tr("Record")).css_classes(["record"]).valign(gtk::Align::Center).build();
    rec.append(&record_btn);
    // the broadcast block (200 × 40): the engine records to a file only
    let live = hbox(8);
    live.add_css_class("live-block");
    live.set_size_request(200, 40);
    let live_text = vbox(0);
    live_text.set_valign(gtk::Align::Center);
    live_text.set_hexpand(true);
    live.set_hexpand(false);
    let lt = label(tr("BROADCAST"), &["rec-state"]);
    line_height(&lt, 12);
    live_text.append(&lt);
    let lv = label(tr("Off"), &["rec-timer", "muted"]);
    line_height(&lv, 21);
    live_text.append(&lv);
    live.append(&live_text);
    live.set_tooltip_text(Some(tr("The destinations and going live are on the Streaming page")));
    crate::broadcast::badge(&lv);
    // pauses the recording with no gap in the file; on while recording
    let pause = not_yet_button("", Some("pause"), tr("Pause (P)"));
    pause.add_css_class("square36");
    // marks this moment of the recording (record.mark); on while recording
    let flag = not_yet_button("", Some("flag"), tr("Mark this moment (M)"));
    flag.add_css_class("square36");
    let actions = hbox(10);
    actions.set_valign(gtk::Align::Center);
    actions.set_hexpand(false);
    actions.append(&rec);
    actions.append(&live);
    actions.append(&pause);
    actions.append(&flag);
    session_center.set_center_widget(Some(&actions));
    let session_end = hbox(0);
    session_end.set_valign(gtk::Align::Center);
    let service_chip = label("", &["chip"]);
    service_chip.set_valign(gtk::Align::Center);
    service_chip.set_margin_end(12);
    session_end.append(&service_chip);
    let studio_mode = hbox(8);
    studio_mode.set_valign(gtk::Align::Center);
    studio_mode.append(&label(tr("Studio mode"), &["t12", "medium", "text2"]));
    // Preview and Program apart (the design's default), or a scene picked goes on the air at once; kept in Ajustes
    let sm = gtk::Switch::builder()
        .active(crate::settings::prefs().studio_mode)
        .valign(gtk::Align::Center)
        .css_classes(["toggle30"])
        .name("studio-mode")
        .build();
    sm.set_tooltip_text(Some(tr("On: the scene you pick goes to the Preview and on the air with Switch. Off: on the air at once.")));
    sm.connect_active_notify(|s| {
        let on = s.is_active();
        crate::settings::change(|p| p.studio_mode = on);
    });
    studio_mode.append(&sm);
    session_end.append(&studio_mode);
    session_center.set_end_widget(Some(&session_end));
    session.append(&session_center);

    // banner: errors and the result of the last action
    // the warning card of the design's "Estados" (560 px, gold border = attention, coral = error)
    let banner_label = label("", &["t12", "semibold"]);
    banner_label.set_hexpand(true);
    banner_label.set_wrap(true);
    banner_label.set_wrap_mode(gtk::pango::WrapMode::WordChar);
    banner_label.set_max_width_chars(1);
    line_height(&banner_label, 15);
    let banner_dismiss = gtk::Button::builder().label(tr("Got it")).css_classes(["banner-ok"]).valign(gtk::Align::Start).build();
    // a source the recording lost: try to capture it again now (it also comes back by itself)
    let banner_relink = gtk::Button::builder().label(tr("Relink")).css_classes(["banner-ok"]).valign(gtk::Align::Start).visible(false).build();
    banner_relink.set_tooltip_text(Some(tr("Capture again now the lost sources that are back (the same monitor, the same window)")));
    let banner_box = hbox(10);
    banner_box.add_css_class("banner");
    let banner_icon = icon("alert", 16, &["banner-icon"]);
    banner_icon.set_valign(gtk::Align::Start);
    banner_box.append(&banner_icon);
    let banner_done = icon("check", 16, &["banner-icon"]);
    banner_done.set_valign(gtk::Align::Start);
    banner_done.set_visible(false);
    banner_box.append(&banner_done);
    banner_box.append(&banner_label);
    // "Saved …": its file in the person's file manager; the panic's: Settings, where its scene is chosen
    let banner_open = gtk::Button::builder().label(tr("Show in folder")).css_classes(["banner-ok"]).valign(gtk::Align::Start).visible(false).build();
    let banner_settings = gtk::Button::builder().label(tr("Settings")).css_classes(["banner-ok"]).valign(gtk::Align::Start).visible(false).build();
    banner_box.append(&banner_open);
    banner_box.append(&banner_settings);
    banner_box.append(&banner_relink);
    banner_box.append(&banner_dismiss);
    // every banner closes (an error's "Got it" is its own)
    let banner_close =
        gtk::Button::builder().child(&icon("close", 14, &["text2"])).css_classes(["flat", "banner-close"]).valign(gtk::Align::Start).build();
    banner_close.set_tooltip_text(Some(tr("Close")));
    banner_box.append(&banner_close);
    // the other banners there at the same time, under the first (one never hides another)
    let banner_more = vbox(0);
    let banner_col = vbox(0);
    banner_col.append(&banner_box);
    banner_col.append(&banner_more);
    let banner = gtk::Revealer::builder().transition_type(gtk::RevealerTransitionType::SlideDown).transition_duration(200).child(&banner_col).build();

    // ---- scenes column (240 px): the collection's scenes; the collection is the profile (its presets)
    let side = vbox(4);
    side.add_css_class("scenes");
    let scenes_head = hbox(0);
    scenes_head.add_css_class("scenes-head");
    scenes_head.append(&caps(tr("SCENES")));
    scenes_head.append(&spacer());
    // the design's "+" is the icon alone (no box): a new scene, opened in the scene editor
    let add_scene = gtk::Button::builder().child(&icon("plus", 14, &["text2"])).css_classes(["studio-btn", "square32"]).build();
    add_scene.set_tooltip_text(Some(tr("New scene")));
    scenes_head.append(&add_scene);
    side.append(&scenes_head);
    // the profiles' toggles hold the choice (the collection's field shows it); they are not drawn
    let mut profile_btns: Vec<(Profile, gtk::ToggleButton)> = Vec::new();
    for p in Profile::ALL {
        let b = gtk::ToggleButton::new();
        if let Some((_, first)) = profile_btns.first() {
            b.set_group(Some(first));
        }
        profile_btns.push((p, b));
    }
    // the scenes, rebuilt by the app from the collection
    let scene_list = vbox(4);
    side.append(&scene_list);
    let side_gap = vbox(0);
    side_gap.set_vexpand(true);
    side.append(&side_gap);
    // the design's line above the collection
    let side_div = divider_h();
    side_div.add_css_class("scenes-div");
    side.append(&side_div);
    side.append(&caps(tr("COLLECTION")));
    let profile_names: Vec<&str> = Profile::ALL.iter().map(|p| tr(p.title())).collect();
    let collection_dd = gtk::DropDown::from_strings(&profile_names);
    collection_dd.add_css_class("studio-dd");
    collection_dd.set_tooltip_text(Some(tr("Each profile has its scenes, its frame rate and its sound")));
    side.append(&collection_dd);
    side.append(&caps(tr("DEFAULT TRANSITION")));
    // the collection's transition and its real length (the app writes them as they are)
    let transition_dd = gtk::DropDown::from_strings(&[]);
    transition_dd.add_css_class("studio-dd");
    side.append(&transition_dd);
    let sidebar = gtk::ScrolledWindow::builder().hscrollbar_policy(gtk::PolicyType::Never).child(&side).css_classes(["scenes-scroll"]).build();
    sidebar.set_size_request(240, -1);
    sidebar.set_hexpand(false);

    // ---- first row: preview (480 × 270) + transitions (104) + program (780 × 439)
    let preview_col = vbox(7);
    preview_col.set_hexpand(false);
    let ph = hbox(12);
    ph.set_size_request(-1, 18);
    ph.append(&label(tr("PREVIEW"), &["caps", "accent-text"]));
    let preview_name = label(tr("Next scene"), &["t12", "medium", "text2"]);
    preview_name.set_valign(gtk::Align::Center);
    ph.append(&preview_name);
    // the formats a recording makes at once (16:9 always; 9:16 and 1:1 each a file of its own, laid out in the editor)
    let formats_pop = gtk::Popover::new();
    let fb = vbox(4);
    fb.set_margin_top(8);
    fb.set_margin_bottom(8);
    fb.set_margin_start(8);
    fb.set_margin_end(8);
    fb.append(&label(tr("Formats recorded at the same time"), &["t12", "semibold"]));
    let format_checks: Vec<gtk::CheckButton> = [tr("16:9 · 1920×1080 (always)"), tr("9:16 · vertical (Shorts, Reels)"), tr("1:1 · square (feed)")]
        .iter()
        .map(|t| gtk::CheckButton::with_label(t))
        .collect();
    format_checks[0].set_active(true);
    format_checks[0].set_sensitive(false);
    for c in &format_checks {
        fb.append(c);
    }
    let fnote = label(tr("Each in a file of its own, from the same sources; lay each out in the scene editor."), &["t11", "muted"]);
    fnote.set_wrap(true);
    fnote.set_max_width_chars(34);
    fb.append(&fnote);
    formats_pop.set_child(Some(&fb));
    let formats_btn = gtk::MenuButton::builder().popover(&formats_pop).css_classes(["flat", "formats-btn"]).build();
    let formats_label = label("16:9", &["t11", "text2"]);
    {
        let r = hbox(4);
        r.append(&icon("display", 12, &["text2"]));
        r.append(&formats_label);
        r.append(&icon("chevdown", 12, &["text2"]));
        formats_btn.set_child(Some(&r));
    }
    formats_btn.set_tooltip_text(Some(tr("The formats a recording makes at the same time")));
    formats_btn.set_hexpand(true);
    formats_btn.set_halign(gtk::Align::End);
    formats_btn.set_valign(gtk::Align::Center);
    // (it never makes the caption's row taller than the design's 18 px)
    formats_btn.set_size_request(-1, 18);
    ph.append(&formats_btn);
    preview_col.append(&ph);
    let preview_box = vbox(0);
    preview_box.add_css_class("preview-box");
    // (a size request counts the border, as the design's sizes do; a CSS min-width/min-height does not)
    sized(&preview_box, 480, 270);
    let preview_title = label("", &["t13", "semibold"]);
    preview_title.set_halign(gtk::Align::Center);
    preview_title.set_xalign(0.5);
    let preview_body = label("", &["t12", "muted"]);
    preview_body.set_halign(gtk::Align::Center);
    preview_body.set_xalign(0.5);
    preview_body.set_justify(gtk::Justification::Center);
    preview_body.set_wrap(true);
    preview_body.set_max_width_chars(48);
    let pv = vbox(6);
    pv.set_valign(gtk::Align::Center);
    pv.set_vexpand(true);
    pv.append(&preview_title);
    pv.append(&preview_body);
    // the source before recording: asked for (the person approves it), then shown here and in the Program
    let preview_btn = {
        let inner = hbox(6);
        inner.append(&icon("eye", 14, &["text2"]));
        inner.append(&label(tr("Show the preview"), &["t12"]));
        inner.set_halign(gtk::Align::Center);
        gtk::Button::builder().child(&inner).css_classes(["studio-btn"]).halign(gtk::Align::Center).build()
    };
    preview_btn.set_margin_top(8);
    pv.append(&preview_btn);
    let preview_stack = gtk::Stack::builder().transition_type(gtk::StackTransitionType::Crossfade).transition_duration(150).build();
    preview_stack.set_vexpand(true);
    // (in a slot of its own: with studio mode off, the Program shows it, its button included)
    let pv_slot = vbox(0);
    pv_slot.set_vexpand(true);
    pv_slot.append(&pv);
    preview_stack.add_named(&pv_slot, Some("empty"));
    let preview_picture = gtk::Picture::builder().content_fit(gtk::ContentFit::Contain).can_shrink(true).hexpand(true).vexpand(true).build();
    preview_picture.add_css_class("program-picture");
    // the vertical format, when it is made, says what it is (the design's caption at the Prévia's foot)
    let live_ov = gtk::Overlay::new();
    live_ov.set_child(Some(&unmeasured(&preview_picture)));
    let preview_caption = label(tr("The same scene, in its vertical layout"), &["t11", "muted"]);
    preview_caption.set_halign(gtk::Align::Start);
    preview_caption.set_valign(gtk::Align::End);
    preview_caption.set_margin_start(12);
    preview_caption.set_margin_bottom(10);
    preview_caption.set_visible(false);
    live_ov.add_overlay(&preview_caption);
    preview_stack.add_named(&live_ov, Some("live"));
    // while recording scenes, the one picked to go next: its layout (what it shows and where)
    let next_scene = gtk::DrawingArea::builder().hexpand(true).vexpand(true).build();
    next_scene.add_css_class("next-scene");
    preview_stack.add_named(&next_scene, Some("next"));
    preview_stack.set_visible_child_name("empty");
    preview_box.append(&preview_stack);
    preview_col.append(&preview_box);
    // markers (600 × 153)
    let (markers, markers_head, markers_body) = panel(tr("Markers"), None);
    // the design's 153 px at its size; at least MARKERS_MIN_H, so a banner over the Studio takes its height from this
    // row (the markers and the Program) instead of pushing the second row off the window
    markers.set_size_request(600, MARKERS_MIN_H);
    markers.set_margin_top(16);
    markers.set_hexpand(false);
    // a taller window gives the markers the height the Program takes (their bottoms stay level, no empty band)
    markers.set_vexpand(true);
    let mk = label(tr("M marks now"), &["t11", "muted"]);
    markers_head.append(&mk);
    let ml =
        label(tr("No markers yet: while recording, M or the flag marks the moment; they become the chapters in After recording."), &["t12", "muted"]);
    ml.set_wrap(true);
    ml.set_valign(gtk::Align::Center);
    ml.set_vexpand(true);
    ml.set_tooltip_text(Some(&ml.text()));
    // in a window of its own that does not ask for its width: a shorter panel (a banner over the Studio) never widens
    // the column to fit the hint on one line
    let hint_box = gtk::ScrolledWindow::builder()
        .hscrollbar_policy(gtk::PolicyType::Never)
        .vscrollbar_policy(gtk::PolicyType::External)
        .propagate_natural_height(true)
        .vexpand(true)
        .child(&ml)
        .build();
    ml.bind_property("visible", &hint_box, "visible").sync_create().build();
    markers_body.append(&hint_box);
    let markers_list = vbox(4);
    let markers_scroll = gtk::ScrolledWindow::builder().hscrollbar_policy(gtk::PolicyType::Never).vexpand(true).child(&markers_list).build();
    markers_scroll.set_visible(false);
    markers_body.append(&markers_scroll);
    let left_col = vbox(0);
    left_col.set_hexpand(false);
    let top_left = hbox(16);
    // the preview keeps the design's 16:9 (480 × 270): a taller window gives its height to the markers below it
    top_left.set_vexpand(false);
    top_left.set_valign(gtk::Align::Start);
    top_left.append(&preview_col);
    let transitions = vbox(8);
    transitions.set_margin_top(25);
    // the transition the switch uses (the collection's), and the switch: the next scene goes on the air
    let mut transition_btns: Vec<(crate::scenes::TransitionKind, gtk::Button)> = Vec::new();
    for (k, i) in
        [(crate::scenes::TransitionKind::Cut, "cut"), (crate::scenes::TransitionKind::Fade, "layers"), (crate::scenes::TransitionKind::Slide, "next")]
    {
        let inner = hbox(6);
        inner.append(&icon(i, 14, &["muted-fg"]));
        inner.append(&label(tr(k.title()), &["t12"]));
        let b = gtk::Button::builder().child(&inner).css_classes(["studio-btn", "transition"]).build();
        b.set_size_request(104, 30);
        transitions.append(&b);
        transition_btns.push((k, b));
    }
    let transitions_gap = hbox(0);
    transitions_gap.set_hexpand(true);
    transitions_gap.set_visible(false);
    transitions.append(&transitions_gap);
    // how the switch moves: the collection's length and its spring (the app writes it)
    let transition_note = label("", &["t11", "muted"]);
    transition_note.set_wrap(true);
    transition_note.set_max_width_chars(1);
    line_height(&transition_note, 13);
    // the design's two lines, whatever the text
    transition_note.set_size_request(104, 26);
    transition_note.set_valign(gtk::Align::Start);
    transitions.append(&transition_note);
    let swap = {
        let inner = hbox(6);
        inner.set_halign(gtk::Align::Center);
        inner.append(&label(tr("Switch"), &["t13", "semibold"]));
        gtk::Button::builder().child(&inner).css_classes(["studio-btn"]).sensitive(false).build()
    };
    swap.set_tooltip_text(Some(tr("While recording, puts the scene picked on the left on the air")));
    swap.add_css_class("swap");
    swap.set_size_request(104, 36);
    transitions.append(&swap);
    top_left.append(&transitions);
    left_col.append(&top_left);
    left_col.append(&markers);
    let program_col = vbox(7);
    program_col.set_hexpand(true);
    let pgh = hbox(12);
    pgh.set_size_request(-1, 18);
    let on_air = label(tr("ON AIR"), &["on-air"]);
    pgh.append(&on_air);
    let program_name = label(tr("Program"), &["t12", "medium", "text2"]);
    program_name.set_valign(gtk::Align::Center);
    on_air.set_valign(gtk::Align::Center);
    pgh.append(&program_name);
    program_col.append(&pgh);
    let program_box = vbox(0);
    program_box.add_css_class("program-box");
    // a taller window grows the Program (the picture); at the design's size there is nothing left over to give it
    program_box.set_vexpand(true);
    program_box.set_hexpand(true);
    // (the design's 439 px at its size, as tall as the preview and the markers beside it; less with a banner)
    program_box.set_size_request(-1, PROGRAM_MIN_H);
    // the live picture of what is recorded, or (none yet) what the Program is
    let program_stack = gtk::Stack::builder().transition_type(gtk::StackTransitionType::Crossfade).transition_duration(150).build();
    program_stack.set_vexpand(true);
    let program_empty =
        empty_state("display", tr("The program is what the recording captures"), tr("While recording, the picture going into the file shows here."));
    let program_slot = vbox(0);
    program_slot.set_vexpand(true);
    program_slot.append(&program_empty);
    program_stack.add_named(&program_slot, Some("empty"));
    let program_picture = gtk::Picture::builder().content_fit(gtk::ContentFit::Contain).can_shrink(true).hexpand(true).vexpand(true).build();
    program_picture.add_css_class("program-picture");
    program_stack.add_named(&unmeasured(&program_picture), Some("live"));
    program_stack.set_visible_child_name("empty");
    program_box.append(&program_stack);
    program_col.append(&program_box);
    let row1 = hbox(28);
    // the first row takes what the window has beyond the design (the Program and the markers grow; the second row stays
    // right under it, never after an empty band)
    row1.set_valign(gtk::Align::Fill);
    row1.set_vexpand(true);
    row1.append(&left_col);
    row1.append(&program_col);
    // below 1100 px: "Programa | Prévia · Próxima cena" (one view at a time) and the ON AIR badge, as the design
    let view_tabs = hbox(2);
    view_tabs.set_visible(false);
    let view_seg = hbox(2);
    view_seg.add_css_class("approve-seg");
    let preview_tab = format!("{} · {}", tr("Preview"), tr("Next scene"));
    let mut view_btns = Vec::new();
    for t in [tr("Program"), preview_tab.as_str()] {
        let b = gtk::Button::builder().label(t).css_classes(["approve-opt"]).build();
        view_seg.append(&b);
        view_btns.push(b);
    }
    view_tabs.append(&view_seg);
    let view_gap = hbox(0);
    view_gap.set_hexpand(true);
    view_tabs.append(&view_gap);
    view_tabs.append(&label(tr("ON AIR"), &["on-air"]));

    // ---- second row: sources (360) + mixer (696) + output health (320)
    let (sources_panel, sources_head, sources_body) = panel(tr("Sources"), Some(tr("What the compositor offers")));
    sources_panel.set_size_request(360, 339);
    let add_inner = hbox(6);
    add_inner.append(&icon("plus", 14, &["text2"]));
    add_inner.append(&label(tr("Add"), &["t12", "medium"]));
    let add = gtk::Button::builder().child(&add_inner).css_classes(["studio-btn"]).build();
    sources_head.append(&add);
    let sources_list = gtk::ListBox::builder().selection_mode(gtk::SelectionMode::Single).css_classes(["sources"]).build();
    let sources_empty = label("", &["t12", "muted"]);
    sources_empty.set_wrap(true);
    let sources_scroll = gtk::ScrolledWindow::builder().hscrollbar_policy(gtk::PolicyType::Never).vexpand(true).child(&sources_list).build();
    sources_body.append(&sources_scroll);
    sources_body.append(&sources_empty);

    let (mixer, mixer_head, mixer_body) = panel(tr("Mixer"), None);
    // the mixer takes the row's room (696 px at the design's width) and gives way first
    mixer.set_size_request(240, 339);
    mixer.set_hexpand(true);
    mixer.set_hexpand(true);
    // the format the sounds are recorded in, beside the title, and the way to the Audio page, at the right
    let mixer_chip = label(tr("48 kHz · stereo"), &["t11", "medium", "muted", "studio-chip"]);
    mixer_chip.set_valign(gtk::Align::Start);
    mixer_chip.set_margin_top(3);
    mixer_head.insert_child_after(&mixer_chip, mixer_head.first_child().as_ref());
    let open_audio = {
        let inner = hbox(6);
        inner.append(&icon("sliders", 14, &["text2"]));
        inner.append(&label(tr("Open Audio"), &["t12"]));
        gtk::Button::builder().child(&inner).css_classes(["studio-btn", "ghost"]).build()
    };
    mixer_head.append(&open_audio);
    let desktop_switch = gtk::Switch::builder().valign(gtk::Align::Center).build();
    let cursor_check = gtk::CheckButton::builder().label(tr("Capture the cursor")).active(true).build();
    // the ISO sound files' choice: the state behind the Audio page's "Own ISO track" column
    let iso_check = gtk::CheckButton::new();
    // the replay buffer's choice: the state behind Performance's switch (the profile sets where it starts)
    let replay_check = gtk::CheckButton::new();
    // the replay card's button and line: the window drives them, F9 presses the button
    let replay = crate::iso::ReplayControls::new();
    // a start made by hand: a real click or key on Record (never the accessibility bus's "click"), or its shortcut
    // (decided from the very event: a plain real click or key on Record, the window active; the click it makes is the
    // person's own only while it runs: see `control::Hand`)
    let hand = crate::control::Hand::default();
    {
        let active = |w: &gtk::Button| w.root().and_downcast::<gtk::Window>().is_some_and(|w| w.is_active());
        // the pointer: ours, before the button's own (the press is claimed, so the button never clicks it a second time)
        let press = gtk::GestureClick::builder().button(gtk::gdk::BUTTON_PRIMARY).propagation_phase(gtk::PropagationPhase::Capture).build();
        press.connect_pressed(|g, _, _, _| {
            g.set_state(gtk::EventSequenceState::Claimed);
        });
        let (h, b) = (hand.clone(), record_btn.clone());
        press.connect_released(move |g, n, x, y| {
            let inside = b.contains(x, y);
            if !inside || !b.is_sensitive() {
                return;
            }
            let real = g.current_event().is_some();
            let state = g.current_event_state();
            if crate::control::by_hand_release(n, real, inside, state, active(&b)) {
                h.click(|| b.emit_clicked());
            } else {
                b.emit_clicked();
            }
        });
        record_btn.add_controller(press);
        let keys = gtk::EventControllerKey::builder().propagation_phase(gtk::PropagationPhase::Capture).build();
        let (h, b) = (hand.clone(), record_btn.clone());
        keys.connect_key_pressed(move |c, k, _, state| {
            use gtk::gdk::Key;
            if !matches!(k, Key::space | Key::Return | Key::KP_Enter) || !b.is_sensitive() {
                return gtk::glib::Propagation::Proceed;
            }
            if crate::control::by_hand_key(k, c.current_event().is_some(), state, active(&b)) {
                h.click(|| b.emit_clicked());
            } else {
                b.emit_clicked();
            }
            gtk::glib::Propagation::Stop
        });
        record_btn.add_controller(keys);
    }
    let grants = crate::control::GrantsPanel::new();
    let mic_switch = gtk::Switch::builder().valign(gtk::Align::Center).build();
    // under each row while a recording runs: whether that recording captures it (the switch is the next recording's)
    let desktop_now = label("", &["t11", "semibold"]);
    let mic_now = label("", &["t11", "semibold"]);
    // the same, on the Audio page
    let audio_now = label("", &["t12", "semibold", "capture-on"]);
    // a channel as drawn (a 44 px row, 48 apart): its name over the left and right bars with the peak line, the level,
    // the switch that puts the sound in the recording, then "Isolar voz", which opens Kalango Audio (it leaves narrower
    // windows)
    let mut mixer_extras: Vec<gtk::Widget> = Vec::new();
    let mut channel_meters = Vec::new();
    let mut mute_now: Vec<gtk::ToggleButton> = Vec::new();
    for (i, (name, ic, sw, now)) in
        [(tr("Computer sound"), "volume", &desktop_switch, &desktop_now), (tr("Microphone"), "mic", &mic_switch, &mic_now)].into_iter().enumerate()
    {
        let ch = hbox(0);
        ch.add_css_class("channel");
        ch.set_size_request(-1, 44);
        ch.set_margin_top(if i == 0 { 6 } else { 4 });
        let ci = icon(ic, 14, &["muted-fg"]);
        ci.set_valign(gtk::Align::Start);
        ci.set_margin_top(5);
        ch.append(&ci);
        let col = vbox(0);
        col.set_hexpand(true);
        col.set_margin_start(6);
        let n = label(name, &["t12", "medium"]);
        line_height(&n, 15);
        n.set_margin_top(4);
        col.append(&n);
        now.set_visible(false);
        col.append(now);
        let meter = crate::levels::Meter::new(crate::levels::Look::Bar);
        meter.root.set_margin_top(7);
        col.append(&meter.root);
        ch.append(&col);
        let db = label("—", &["t11", "mono", "text2"]);
        db.set_xalign(0.0);
        db.set_size_request(54, -1);
        db.set_margin_start(10);
        ch.append(&db);
        sw.add_css_class("toggle30");
        sw.set_margin_start(6);
        ch.append(sw);
        // while a recording takes this sound: silence it now (and bring it back), in the file and on the live
        let mute = gtk::ToggleButton::builder().label(tr("Mute")).css_classes(["mix-btn"]).valign(gtk::Align::Center).build();
        mute.set_widget_name(if i == 0 { "mute-now-desktop" } else { "mute-now-mic" });
        mute.set_tooltip_text(Some(tr("Silence in place of this sound in the recording and on the live, until you turn it back on")));
        mute.set_margin_start(6);
        mute.set_visible(false);
        ch.append(&mute);
        mute_now.push(mute);
        // the voice isolation and the volume are Kalango Audio's: this opens it (or says how to get it)
        let iso = crate::audio::audio_app_button(
            tr("Isolate voice"),
            "mic",
            tr("voice isolation, volume and effects of this sound"),
            if i == 0 { crate::audio::AudioPlace::Computer } else { crate::audio::AudioPlace::Mic },
            &["studio-btn", "mix-row"],
        );
        iso.set_valign(gtk::Align::Center);
        iso.set_margin_start(12);
        // (its box leaves narrower windows; the button inside shows only with Kalango Audio installed)
        let iso_box = hbox(0);
        iso_box.append(&iso);
        ch.append(&iso_box);
        mixer_extras.push(iso_box.upcast());
        mixer_body.append(&ch);
        channel_meters.push((meter, db));
    }
    let mute_now: [gtk::ToggleButton; 2] = [mute_now[0].clone(), mute_now[1].clone()];
    // without Kalango Audio: why there is no "Isolate voice"
    let no_audio_app = crate::audio::without_audio_app_note(tr(
        "Isolating the voice is done in Kalango Audio, which is not installed (on KalangoOS: Central de Apps).",
    ));
    no_audio_app.set_margin_top(6);
    mixer_body.append(&no_audio_app);
    // "Show levels" while the person has not allowed the meters to read the sounds
    let levels_place = hbox(0);
    levels_place.set_margin_top(4);
    mixer_body.append(&levels_place);
    // the programs' sounds the recordings take (the App fills it from the collection)
    let app_sounds_box = vbox(4);
    app_sounds_box.set_margin_top(4);
    mixer_body.append(&app_sounds_box);
    // the levels while the Studio is on screen, for the sounds it takes
    {
        let mut it = channel_meters.into_iter();
        if let (Some(desk), Some(mic_out)) = (it.next(), it.next()) {
            crate::levels::watch(mixer.upcast_ref(), &mic_switch, &desktop_switch, mic_out, desk, &levels_place);
        }
    }

    let (health, health_head, health_body) = panel(tr("Output health"), None);
    health.set_size_request(320, 339);
    health.set_vexpand(false);
    let _ = health_head;
    let grid = gtk::Grid::builder().row_spacing(12).column_spacing(10).build();
    grid.set_margin_top(4);
    let rows = [
        ("video", tr("Frames per second")),
        ("alert", tr("Dropped frames")),
        ("cpu", tr("Encoder")),
        ("broadcast", tr("Bitrate")),
        ("display", tr("Picture size")),
        ("gauge", tr("CPU")),
        ("bolt", tr("GPU")),
    ];
    let mut stat_values = Vec::new();
    for (i, (ic, name)) in rows.iter().enumerate() {
        let n = hbox(4);
        n.append(&icon(ic, 14, &["muted-fg"]));
        let nl = label(name, &["t11", "muted"]);
        line_height(&nl, 13);
        n.append(&nl);
        let v = label("—", &["t11", "medium", "tnum"]);
        line_height(&v, 13);
        v.set_hexpand(true);
        v.set_halign(gtk::Align::End);
        v.set_xalign(1.0);
        grid.attach(&n, 0, i as i32, 1, 1);
        grid.attach(&v, 1, i as i32, 1, 1);
        stat_values.push(v);
    }
    let cpu_bar = gtk::LevelBar::for_interval(0.0, 100.0);
    let gpu_bar = gtk::LevelBar::for_interval(0.0, 100.0);
    health_body.append(&grid);
    // while recording, each other format's file (9:16, 1:1): its own numbers or why it is not recorded (the rows draw
    // closer then, so the panel keeps the design's height)
    let outputs_box = vbox(6);
    outputs_box.set_margin_top(6);
    outputs_box.set_visible(false);
    health_body.append(&outputs_box);
    // the CPU and GPU levels live in their rows' numbers; the bars stay hidden (the design has none)
    cpu_bar.set_visible(false);
    gpu_bar.set_visible(false);
    health_body.append(&cpu_bar);
    health_body.append(&gpu_bar);
    let stats_hint = label("", &["t11", "muted"]);
    stats_hint.set_wrap(true);
    health_body.append(&stats_hint);
    health_body.append(&divider_h());
    let path_row = hbox(8);
    path_row.set_margin_top(8);
    path_row.append(&icon("folder", 12, &["muted-fg"]));
    path_row.append(&label(tr("Save in"), &["t12", "muted"]));
    let folder_label = label("", &["mono", "t11"]);
    folder_label.set_ellipsize(gtk::pango::EllipsizeMode::Start);
    folder_label.set_max_width_chars(1);
    folder_label.set_hexpand(true);
    path_row.append(&folder_label);
    health_body.append(&path_row);
    let folder_btn = gtk::Button::builder().label(tr("Choose folder…")).css_classes(["studio-btn"]).halign(gtk::Align::Start).build();
    health_body.append(&folder_btn);
    let file_label = label("", &["t11", "muted"]);
    // (a scene that cannot be recorded says why here: whole, on as many lines as it takes)
    file_label.set_wrap(true);
    file_label.set_wrap_mode(gtk::pango::WrapMode::WordChar);
    file_label.set_max_width_chars(1);
    health_body.append(&file_label);

    let row2 = hbox(16);
    row2.set_valign(gtk::Align::Start);
    // its height is the design's: what a taller window has beyond it goes to the first row (a list inside asks to grow,
    // which would otherwise split the extra height between the rows and leave an empty band under this one)
    row2.set_vexpand(false);
    row2.append(&sources_panel);
    row2.append(&mixer);
    row2.append(&health);

    // the Director as a tab of the narrow window (above 1024 px it is the strip at the right; its lines are made with it)
    let (director_panel, _, director_body) = panel(tr("AI Director"), None);
    director_panel.set_visible(false);
    row2.append(&director_panel);
    // below 1024 px the second row and the Director become tabs (the design's narrow window: Mixer open)
    let row2_tabs = hbox(2);
    row2_tabs.add_css_class("approve-seg");
    row2_tabs.set_halign(gtk::Align::Start);
    row2_tabs.set_visible(false);
    let mut tab_btns = Vec::new();
    for t in [tr("Mixer"), tr("Sources"), tr("Health"), tr("AI Director")] {
        let b = gtk::Button::builder().label(t).css_classes(["approve-opt"]).build();
        row2_tabs.append(&b);
        tab_btns.push(b);
    }
    let center = vbox(16);
    center.add_css_class("studio-center");
    // the whole height of the window: what is beyond the design goes to the first row (see row1)
    center.set_vexpand(true);
    center.append(&view_tabs);
    center.append(&row1);
    center.append(&row2_tabs);
    center.append(&row2);
    // below 1280 px the scenes column becomes a strip above the rows (the same scenes, the same shortcuts)
    let narrow_slot = vbox(0);
    let scene_strip = hbox(8);
    scene_strip.add_css_class("scene-strip");
    scene_strip.set_visible(false);
    // the scenes' chips (the app draws them: the one on the air, the next), scrolled when they do not fit
    let scene_chips = hbox(6);
    let chips_scroll = gtk::ScrolledWindow::builder()
        .hscrollbar_policy(gtk::PolicyType::Automatic)
        .vscrollbar_policy(gtk::PolicyType::Never)
        .hexpand(true)
        .child(&scene_chips)
        .build();
    scene_strip.append(&chips_scroll);
    // "⋮": what the column has besides its scenes
    let strip_more = gtk::MenuButton::builder().child(&icon("dots", 14, &["text2"])).css_classes(["studio-btn", "square32"]).build();
    strip_more.set_tooltip_text(Some(tr("More")));
    strip_more.set_valign(gtk::Align::Center);
    let more_pop = gtk::Popover::new();
    more_pop.add_css_class("app-menu");
    let more_box = vbox(0);
    let strip_new = gtk::Button::builder().label(tr("New scene")).css_classes(["flat", "app-menu-item"]).build();
    let strip_edit = gtk::Button::builder().label(tr("Scene editor")).css_classes(["flat", "app-menu-item"]).build();
    more_box.append(&strip_new);
    more_box.append(&strip_edit);
    more_pop.set_child(Some(&more_box));
    strip_more.set_popover(Some(&more_pop));
    {
        let (add, pop) = (add_scene.clone(), more_pop.clone());
        strip_new.connect_clicked(move |_| {
            pop.popdown();
            add.emit_clicked();
        });
    }
    scene_strip.append(&strip_more);
    narrow_slot.append(&scene_strip);
    let main_column = vbox(0);
    main_column.set_vexpand(true);
    main_column.append(&narrow_slot);
    main_column.append(&center);
    // External: no sideways scrolling, and the content's width does not hold the window wide (the breakpoints
    // re-lay it out for the width the window gets)
    let main_scroll =
        gtk::ScrolledWindow::builder().hscrollbar_policy(gtk::PolicyType::External).hexpand(true).vexpand(true).child(&main_column).build();

    // the Director's strip (48 px), folded: its button opens the Director's page; the line under it says the level it
    // is at and the proposals waiting (their number on the button too), read from top to bottom as drawn
    let director = vbox(12);
    director.add_css_class("director-strip");
    director.set_size_request(48, -1);
    let open_director = gtk::Button::builder().css_classes(["studio-btn", "square32", "director-open"]).halign(gtk::Align::Center).build();
    open_director.set_widget_name("open-director");
    open_director.set_tooltip_text(Some(tr("Open the AI Director")));
    open_director.update_property(&[gtk::accessible::Property::Label(tr("Open the AI Director"))]);
    let director_badge = label("", &["director-badge", "semibold"]);
    {
        // (centred by the box itself: an expanding icon would make the whole strip expand)
        let tile = gtk::CenterBox::new();
        tile.add_css_class("director-tile");
        let spark = icon("spark", 16, &["accent-fg"]);
        spark.set_valign(gtk::Align::Center);
        tile.set_center_widget(Some(&spark));
        let ov = gtk::Overlay::new();
        ov.set_child(Some(&tile));
        director_badge.set_halign(gtk::Align::Start);
        director_badge.set_valign(gtk::Align::Start);
        director_badge.set_visible(false);
        ov.add_overlay(&director_badge);
        open_director.set_child(Some(&ov));
    }
    director.append(&open_director);
    let (director_line, director_label) =
        vertical_text(&crate::director::state_line(crate::director::Autonomy::Manual, 0), &["t11", "medium", "muted", "vtext"]);
    director.append(&director_line);
    // (measured again once shown: its style is the window's then)
    {
        let (fixed, l) = (director_line.clone(), director_label.clone());
        director_line.connect_map(move |_| set_vertical_text(&fixed, &l, &l.label()));
    }
    // the narrow window's Director tab: the same line, and the way to its page
    let director_tab_line = label("", &["t12", "text2"]);
    director_tab_line.set_wrap(true);
    director_tab_line.set_xalign(0.0);
    let director_tab_open = gtk::Button::builder().label(tr("Open the AI Director")).css_classes(["studio-btn"]).halign(gtk::Align::Start).build();
    director_body.append(&director_tab_line);
    director_body.append(&director_tab_open);
    crate::director::on_state({
        let (fixed, l, badge, tab) = (director_line.clone(), director_label.clone(), director_badge.clone(), director_tab_line.clone());
        move |level, n| {
            let line = crate::director::state_line(level, n);
            set_vertical_text(&fixed, &l, &line);
            tab.set_label(&line);
            badge.set_label(&n.min(99).to_string());
            badge.set_visible(n > 0);
        }
    });

    let responsive = std::rc::Rc::new(Responsive {
        sidebar: sidebar.clone(),
        scene_strip,
        row1: row1.clone(),
        left_col: left_col.clone(),
        top_left: top_left.clone(),
        preview_col: preview_col.clone(),
        program_col: program_col.clone(),
        program_box: program_box.clone(),
        heads: [ph.clone(), pgh.clone()],
        view_tabs: view_tabs.clone(),
        view_seg,
        transitions: transitions.clone(),
        transitions_gap,
        markers: markers.clone(),
        center: center.clone(),
        row2: row2.clone(),
        row2_tabs,
        panels: [sources_panel.clone(), mixer.clone(), health.clone(), director_panel],
        director_strip: director.clone(),
        studio_mode: studio_mode.clone(),
        studio: std::cell::Cell::new(crate::settings::prefs().studio_mode),
        preview_empty: pv.clone(),
        preview_slot: pv_slot.clone(),
        program_slot: program_slot.clone(),
        program_empty: program_empty.clone(),
        mixer_extras,
        service_chip: service_chip.clone(),
        session: session_center.clone(),
        session_actions: actions.clone(),
        session_end: session_end.clone(),
        tab: std::cell::Cell::new(0),
        view: std::cell::Cell::new(0),
        level: std::cell::Cell::new(-1),
    });
    {
        let r = responsive.clone();
        crate::ui::widgets::on_window_width(move |w| r.adapt(w));
    }
    {
        // the studio mode, chosen here or in Ajustes: the switch and the layout follow
        let (r, sm) = (responsive.clone(), sm.clone());
        crate::settings::watch(move |p| {
            if sm.is_active() != p.studio_mode {
                sm.set_active(p.studio_mode);
            }
            if r.studio.replace(p.studio_mode) != p.studio_mode && r.level.get() >= 0 {
                let level = r.level.replace(-1);
                r.apply(level);
            }
        });
    }
    for (i, b) in tab_btns.iter().enumerate() {
        let r = responsive.clone();
        b.connect_clicked(move |_| {
            r.tab.set(i);
            let level = r.level.replace(-1);
            r.apply(level);
        });
    }
    for (i, b) in view_btns.iter().enumerate() {
        let r = responsive.clone();
        b.connect_clicked(move |_| {
            r.view.set(i);
            let level = r.level.replace(-1);
            r.apply(level);
        });
    }
    let studio_body = hbox(0);
    studio_body.append(&sidebar);
    studio_body.append(&main_scroll);
    studio_body.append(&director);
    studio_body.set_vexpand(true);
    let studio = vbox(0);
    studio.append(&session);
    studio.append(&divider_h());
    studio.append(&banner);
    studio.append(&studio_body);
    // like every page: narrower or shorter than the Studio at its smallest, the window scrolls it (never held wide)
    stack.add_named(&page_scroll(&studio), Some(Section::Studio.key()));
    // the folder chosen before, while it can still be used; else the person's videos
    let start_folder = crate::settings::prefs().folder.filter(|d| crate::app::check_folder(d).is_ok()).unwrap_or_else(crate::app::default_folder);
    let out_folder = std::rc::Rc::new(std::cell::RefCell::new(start_folder));
    // what the obs-websocket server asks of the studio (the app answers it)
    let (obs_ask_tx, obs_ask_rx) = async_channel::unbounded::<crate::obsws::Ask>();
    // what a paired phone asks of the studio (the app answers it)
    let (phone_ask_tx, phone_ask_rx) = async_channel::unbounded::<crate::phone::Ask>();
    // going live goes out on the app's registered connection (the app answers it)
    let (live_ask_tx, live_ask_rx) = async_channel::bounded::<crate::broadcast::Ask>(1);
    // every profile's scenes (kept in a private file), shared by the Studio's column and the scene editor
    let loaded = crate::scenes::load(&crate::scenes::store_path());
    let scenes_note = loaded.message();
    let lossless = loaded.kept.is_none();
    let scenes_state = std::rc::Rc::new(std::cell::RefCell::new(loaded.scenes));
    let scene_saver = crate::scenes::Saver::new(scenes_state.clone(), crate::scenes::store_path(), lossless);
    if !lossless {
        // the repaired scenes go in place of the file kept aside (once: the next start finds them whole)
        scene_saver.soon();
    }
    let mut scene_editor: Option<std::rc::Rc<crate::scene_editor::Editor>> = None;
    let mut live_controls: Option<crate::broadcast::LiveControls> = None;
    for s in Section::RAIL.into_iter().chain([Section::Settings]) {
        if s == Section::AfterRecording {
            stack.add_named(&page_scroll(&crate::after_recording::page(&window, out_folder.clone())), Some(s.key()));
        } else if s == Section::Director {
            stack.add_named(&page_scroll(&crate::director::page()), Some(s.key()));
        } else if s == Section::SceneEditor {
            let (page, ed) = crate::scene_editor::page(scenes_state.clone(), scene_saver.clone());
            stack.add_named(&page_scroll(&page), Some(s.key()));
            scene_editor = Some(ed);
        } else if s == Section::Captions {
            stack.add_named(&page_scroll(&crate::captions::page(&mic_switch)), Some(s.key()));
        } else if s == Section::Broadcast {
            let (page, live) = crate::broadcast::page(live_ask_tx.clone());
            stack.add_named(&page_scroll(&page), Some(s.key()));
            live_controls = Some(live);
        } else if s == Section::Control {
            let page = crate::control::page(crate::control::Studio {
                window: window.clone(),
                record: record_btn.clone(),
                flag: flag.clone(),
                pause: pause.clone(),
                obs_ask: obs_ask_tx.clone(),
                phone_ask: phone_ask_tx.clone(),
                mic: mic_switch.clone(),
                desktop: desktop_switch.clone(),
                cursor: cursor_check.clone(),
                profiles: profile_btns.clone(),
                scenes: scene_list.clone(),
                folder: out_folder.clone(),
                folder_label: folder_label.clone(),
                replay: replay.clone(),
                hand: hand.clone(),
                grants: grants.clone(),
                live: live_controls.as_ref().expect("the streaming page comes before").go.clone(),
            });
            stack.add_named(&page_scroll(&page), Some(s.key()));
        } else if s == Section::Audio {
            stack.add_named(
                &page_scroll(&crate::audio::page(desktop_switch.clone(), mic_switch.clone(), iso_check.clone(), audio_now.clone(), mute_now.clone())),
                Some(s.key()),
            );
        } else if s == Section::Performance {
            let page = crate::performance::page(replay_check.clone(), scenes_state.clone(), profile_btns.clone());
            stack.add_named(&page_scroll(&page), Some(s.key()));
        }
    }
    let go = {
        let stack = stack.clone();
        let navs: Vec<(Section, gtk::Button, gtk::Box)> = navs.clone();
        move |s: Section| {
            stack.set_visible_child_name(s.key());
            for (n, b, m) in &navs {
                let on = *n == s;
                m.set_visible(on);
                if on {
                    b.add_css_class("selected");
                } else {
                    b.remove_css_class("selected");
                }
            }
        }
    };
    let go = std::rc::Rc::new(go);
    {
        let navs = navs.clone();
        stack.connect_visible_child_name_notify(move |st| {
            let shown = st.visible_child_name();
            for (n, b, m) in &navs {
                let on = shown.as_deref() == Some(n.key());
                m.set_visible(on);
                if on {
                    b.add_css_class("selected");
                } else {
                    b.remove_css_class("selected");
                }
            }
        });
    }
    {
        let go = go.clone();
        open_audio.connect_clicked(move |_| go(Section::Audio));
    }
    {
        let (go, pop) = (go.clone(), more_pop.clone());
        strip_edit.connect_clicked(move |_| {
            pop.popdown();
            go(Section::SceneEditor);
        });
    }
    for b in [&open_director, &director_tab_open] {
        let go = go.clone();
        b.connect_clicked(move |_| go(Section::Director));
    }
    // a check of the screens against the design: open on this page (its key)
    if let Some(key) = std::env::var("KALANGO_CAST_PAGINA").ok().filter(|k| !k.is_empty()) {
        if let Some(s) = Section::RAIL.into_iter().chain([Section::Settings]).find(|s| s.key() == key) {
            let go = go.clone();
            glib::idle_add_local_once(move || go(s));
        }
    }
    {
        // the Recording page: finishes recordings cut short and brings the person there when it did
        let (to_after, to_here, st) = (go.clone(), go.clone(), stack.clone());
        let page = crate::recovery::page(
            &window,
            out_folder.clone(),
            move || to_after(Section::AfterRecording),
            move || {
                if st.visible_child_name().as_deref() == Some(Section::Studio.key()) {
                    to_here(Section::Recording);
                }
            },
            record_btn.clone(),
            desktop_switch.clone(),
            mic_switch.clone(),
            pause.clone(),
            replay.clone(),
        );
        stack.add_named(&page_scroll(&page), Some(Section::Recording.key()));
    }
    let first_sources = gtk::ListBox::builder().selection_mode(gtk::SelectionMode::None).css_classes(["sources"]).build();
    {
        let go = go.clone();
        let to_editor = go.clone();
        let first = crate::first_use::page(
            crate::first_use::Studio {
                window: window.clone(),
                profiles: profile_btns.clone(),
                desktop: desktop_switch.clone(),
                mic: mic_switch.clone(),
                cursor: cursor_check.clone(),
                folder: out_folder.clone(),
                folder_label: folder_label.clone(),
            },
            &first_sources,
            move || go(Section::Studio),
            move || to_editor(Section::SceneEditor),
        );
        stack.add_named(&page_scroll(&first), Some("first-use"));
    }
    for (s, b, _) in &navs {
        let s = *s;
        let go = go.clone();
        b.connect_clicked(move |_| go(s));
    }
    // Ajustes: the app's own choices, and the way to where every other one is
    stack.add_named(
        &page_scroll(&crate::settings::page(crate::settings::PageDeps {
            window: window.clone(),
            go: go.clone(),
            scenes: scenes_state.clone(),
            profiles: profile_btns.clone(),
        })),
        Some(Section::Settings.key()),
    );
    menu_popover(&menu, &window, go.clone(), out_folder.clone());
    crate::ask::attach(&window, &search, &entry, go.clone());
    // the window opens with the focus nowhere: GTK gives it to the first box that takes it, the search, where the
    // arrows and Space would type (Ctrl+K or a click put it there); with the focus nowhere, an arrow starts at Record
    // (GTK's own walk from nowhere lands in the search too)
    {
        let keys = gtk::EventControllerKey::new();
        keys.set_propagation_phase(gtk::PropagationPhase::Capture);
        let (record_btn, w) = (record_btn.clone(), window.downgrade());
        keys.connect_key_pressed(move |_, key, _, state| {
            let arrow = matches!(key, gdk::Key::Up | gdk::Key::Down | gdk::Key::Left | gdk::Key::Right);
            let Some(w) = w.upgrade() else { return glib::Propagation::Proceed };
            let nowhere = gtk::prelude::RootExt::focus(&w).is_none();
            let plain = !state.intersects(
                gdk::ModifierType::CONTROL_MASK | gdk::ModifierType::SHIFT_MASK | gdk::ModifierType::ALT_MASK | gdk::ModifierType::SUPER_MASK,
            );
            if arrow && nowhere && plain && record_btn.is_mapped() && record_btn.grab_focus() {
                // (shown where it is, as any walk with the keys)
                w.set_focus_visible(true);
                return glib::Propagation::Stop;
            }
            glib::Propagation::Proceed
        });
        window.add_controller(keys);
    }
    {
        // (GTK's pick is the first widget that takes the focus: a rail button, from which an arrow walks into the
        // search; the first use keeps its own, its cards)
        let (stack, first) = (stack.clone(), std::rc::Rc::new(std::cell::Cell::new(true)));
        window.connect_map(move |w| {
            if !first.replace(false) {
                return;
            }
            let (w, stack) = (w.clone(), stack.clone());
            glib::idle_add_local_once(move || {
                if stack.visible_child_name().as_deref() != Some("first-use") {
                    gtk::prelude::RootExt::set_focus(&w, None::<&gtk::Widget>);
                }
            });
        });
    }
    if crate::first_use::needed() {
        stack.set_visible_child_name("first-use");
    } else {
        go(Section::Studio);
    }

    let content = vbox(0);
    content.append(&toolbar_handle);
    content.append(&divider_h());
    content.append(&stack);
    content.set_hexpand(true);
    let root = hbox(0);
    root.append(&rail_handle);
    root.append(&content);
    // how the "Add source" dialog asks the service which programs play sound (the App sets it: it holds the service)
    let list_apps: crate::add_source::ListApps = std::rc::Rc::default();
    let service_down: std::rc::Rc<std::cell::RefCell<Option<String>>> = std::rc::Rc::default();
    // the scrim that dims the window while one of its dialogs is open (the design's "Escurecer")
    let over = gtk::Overlay::new();
    over.set_child(Some(&root));
    let scrim = hbox(0);
    scrim.add_css_class("scrim");
    scrim.set_hexpand(true);
    scrim.set_vexpand(true);
    scrim.set_visible(false);
    crate::dialogs::dims(&scrim);
    over.add_overlay(&scrim);
    window.set_child(Some(&over));
    write_geometry_later(&window);
    {
        let targets = std::rc::Rc::new(crate::add_source::Targets {
            window: window.clone(),
            sources: sources_list.clone(),
            mic: mic_switch.clone(),
            desktop: desktop_switch.clone(),
            cursor: cursor_check.clone(),
            scrim: scrim.clone(),
            editor: scene_editor.clone().expect("the scene editor page"),
            open_editor: {
                let go = go.clone();
                std::rc::Rc::new(move || go(Section::SceneEditor))
            },
            list_apps: list_apps.clone(),
            service_down: service_down.clone(),
        });
        add.connect_clicked(move |_| crate::add_source::open(&targets));
    }

    Widgets {
        app_sounds_box,
        list_apps: list_apps.clone(),
        service_down,
        window,
        dot,
        state_label,
        timer_label,
        service_chip,
        record_btn,
        program_stack,
        program_picture,
        banner,
        banner_box,
        banner_label,
        banner_dismiss,
        banner_relink,
        banner_open,
        banner_settings,
        banner_close,
        banner_more,
        banner_icons: [banner_icon, banner_done],
        profile_btns,
        scene_list,
        scene_chips,
        add_scene: add_scene.clone(),
        collection_dd,
        transition_dd,
        transition_btns,
        transition_note,
        swap_btn: swap.clone(),
        preview_name: preview_name.clone(),
        next_scene,
        scenes: scenes_state.clone(),
        scenes_note,
        scene_saver,
        scene_editor: scene_editor.expect("the scene editor page"),
        sources_list,
        first_sources,
        sources_empty,
        preview_title,
        preview_body,
        preview_btn,
        preview_stack,
        preview_picture,
        preview_caption,
        formats_btn,
        formats_label,
        stats_grid: grid.clone(),
        format_checks,
        outputs_box,
        stat_values,
        cpu_bar,
        gpu_bar,
        stats_hint,
        flag_btn: flag.clone(),
        obs_ask: obs_ask_rx,
        phone_ask: phone_ask_rx,
        live_ask: live_ask_rx,
        pause_btn: pause.clone(),
        markers_list,
        markers_scroll,
        markers_hint: ml,
        folder_label,
        folder_btn,
        desktop_switch,
        mic_switch,
        desktop_now,
        mic_now,
        audio_now,
        header_rec,
        header_rec_label,
        cursor_check,
        iso_check: iso_check.clone(),
        replay_check: replay_check.clone(),
        replay,
        scrim,
        out_folder,
        file_label,
        hand,
        grants,
        live: live_controls.expect("the streaming page"),
        mute_now,
    }
}

/// The rules of the Studio on top of the sibling apps' sheet (`ui::style`): sizes and colours of the design.
pub const CSS: &str = r#"
menubutton.formats-btn > button { min-height: 0; min-width: 0; padding: 0 6px; border-radius: 4px; }
.app-menu > contents { padding: 6px; border-radius: 6px; background: @k_surface; border: 1px solid @k_border; }
button.app-menu-item { min-height: 30px; padding: 0 12px; border-radius: 4px; background: transparent; box-shadow: none; }
button.app-menu-item:hover { background: @k_surface2; }
.header-rec { padding: 2px 10px; border-radius: 6px; background: alpha(@k_red, 0.14); }
.header-rec-dot { color: @k_red; font-size: 12px; }
.capture-on { color: @k_red; }
.header-rec-text { color: @k_red; font-size: 12px; font-weight: 600; }
.caps { font-size: 10px; font-weight: 600; color: @k_dim; letter-spacing: 0; }
.accent-text { color: @k_accent_text; }
.accent-fg { color: @k_accent_text; }
.muted-fg { color: @k_muted; }
.text2 { color: @k_text2; }
.t16 { font-size: 16px; }
.hline { min-height: 1px; background: @k_border; }
.vline { min-width: 1px; background: @k_border; }
.session-bar { min-height: 64px; padding: 0 16px; background: @k_bg; }
.studio-later .session-bar { padding: 14px 16px; min-height: 36px; }
.rec-block { padding: 0 6px 0 12px; border-radius: 6px; background: alpha(@k_red, 0.14); }
.rec-state { font-size: 10px; font-weight: 600; color: @k_red; }
.rec-timer { font-size: 17px; font-weight: 600; color: @k_text; }
.live-block { padding: 0 6px 0 12px; border-radius: 6px; background: @k_control2; border: 1px solid @k_border; }
.live-block .rec-state { color: @k_dim; }
button.record { min-height: 28px; padding: 0 10px; border-radius: 4px; background: @k_control; color: @k_text; border: none; box-shadow: none; font-size: 12px; font-weight: 600; }
button.record.stop { color: @k_red; }
button.studio-btn { min-height: 26px; padding: 0 12px 0 10px; border-radius: 4px; background: @k_control2; color: @k_text; border: 1px solid @k_border; box-shadow: none; font-size: 12px; font-weight: 500; }
button.studio-btn:disabled { color: @k_dim; }
button.studio-btn.square36 { min-width: 34px; min-height: 34px; padding: 0; }
button.studio-btn.ghost { background: transparent; border-color: transparent; }
button.studio-btn.transition.on { background: @k_raised; border-color: @k_accent; color: @k_text; }
button.studio-btn.swap:not(:disabled) { background: @k_accent; color: @k_accent_fg; border-color: @k_accent; }
.scenes dropdown { margin: 0 8px; }
.scenes dropdown > button { min-height: 28px; padding: 0 10px; border-radius: 4px; background: @k_field; border: 1px solid @k_border; box-shadow: none; }
.scene-air { font-size: 10px; font-weight: 700; color: @k_coral; }
.scene-out { color: @k_gold; }
.source-tile.lost { opacity: 0.45; }
.ed-layers dropdown > button, .dir-side dropdown > button { min-height: 28px; padding: 0 10px; border-radius: 4px; background: @k_field; border: 1px solid @k_border; box-shadow: none; }
.studio-chip { min-height: 22px; padding: 0 8px; border-radius: 4px; background: @k_control; }
button.studio-btn.square32 { min-width: 32px; min-height: 32px; padding: 0; background: transparent; border: none; }
button.studio-btn.transition { min-height: 28px; padding: 0 8px; }
button.studio-btn.swap { min-height: 36px; background: alpha(@k_accent, 0.35); color: @k_accent_fg; border: none; font-weight: 600; }
.scenes { padding: 6px 8px 10px 8px; background: @k_base; }
.scenes-scroll { background: @k_base; border-right: 1px solid @k_border; }
.scenes-head { padding: 0 8px 8px 8px; }
.scenes .caps { margin: 8px 8px 2px 8px; }
.scenes-head .caps { margin: 0; }
.scenes-div { margin: 0 8px 1px 8px; }
switch.toggle30 { min-width: 0; min-height: 0; padding: 0; border: none; }
switch.toggle30 image { -gtk-icon-size: 1px; opacity: 0; min-width: 0; min-height: 0; margin: 0; padding: 0; }
switch.toggle30 slider { min-width: 13px; min-height: 14px; margin: 2px 1px; border: none; }
button.scene { padding: 8px 10px; border-radius: 6px; background: transparent; border: none; box-shadow: none; color: @k_text; }
button.scene:hover { background: @k_control2; }
button.scene:checked { background: alpha(@k_red, 0.12); box-shadow: inset 3px 0 0 @k_red; }
.scene-strip { margin: 8px 16px 0 16px; }
button.scene-chip { min-height: 30px; padding: 0 10px; border-radius: 4px; background: @k_surface; border: 1px solid @k_border; box-shadow: none; color: @k_text; font-size: 12px; }
button.scene-chip:hover { background: @k_control2; }
button.scene-chip.next { border-color: @k_accent; }
button.scene-chip.air { border-color: @k_red; }
button.scene-chip .air-dot { color: @k_red; }
.scene-thumb { border-radius: 4px; border: 1px solid @k_border; background: @k_panel; }
.studio-field { min-height: 28px; padding: 0 10px; margin: 0 8px 0 8px; border-radius: 4px; background: @k_field; border: 1px solid @k_border; }
.studio-center { padding: 13px 16px 16px 16px; }
.preview-box { border-radius: 6px; border: 2px solid @k_accent; background: @k_panel; }
.program-box { border-radius: 6px; border: 2px solid @k_border; background: @k_panel; }
.on-air { font-size: 10px; font-weight: 700; color: @k_accent_fg; background: @k_dim; border-radius: 4px; padding: 0 6px; min-height: 18px; }
.studio-panel { border-radius: 8px; background: @k_surface; border: 1px solid @k_border; }
.studio-panel-head { min-height: 28px; padding: 8px 12px 8px 13px; }
.studio-panel-body { padding: 4px 13px 14px 13px; }
.channel { min-height: 44px; padding: 0 0 0 0; }
.meter { min-height: 4px; border-radius: 2px; background: @k_control; }
.director-strip { padding: 12px 0; background: @k_base; border-left: 1px solid @k_border; }
button.studio-btn.square32.director-open { min-width: 38px; min-height: 38px; padding: 0; background: transparent; border: none; }
.director-tile { min-width: 32px; min-height: 32px; margin: 5px 0 0 5px; border-radius: 6px; background: @k_raised; }
button.studio-btn.director-open:hover .director-tile { background: @k_control2; }
.director-badge { min-width: 15px; min-height: 15px; padding: 0 3px; border-radius: 99px; background: @k_accent; color: @k_accent_fg; font-size: 9px; }
.vtext { margin-top: 8px; }
.studio-empty-tile { min-width: 72px; min-height: 72px; border-radius: 8px; background: @k_control2; border: 1px solid @k_border; }
window.approve-dialog { background: @k_sunken; border: 1px solid @k_border; border-radius: 8px; }
.approve-head { min-height: 72px; padding: 0 16px 0 20px; background: @k_surface; border-radius: 8px 8px 0 0; }
.approve-title { font-size: 15px; font-weight: 600; color: @k_text; }
.approve-seal { border-radius: 6px; background: alpha(@k_gold, 0.14); }
.gold-fg { color: @k_gold; }
.coral-fg { color: @k_coral; }
.approve-line { min-height: 1px; background: @k_border; }
.approve-body { padding: 16px 20px 20px 20px; }
.approve-what { border-radius: 6px; background: @k_surface2; border: 1px solid @k_accent; }
.approve-what .what { padding: 10px 12px; color: @k_text; font-size: 11px; }
.approve-seg { padding: 2px; border-radius: 6px; background: @k_control2; border: 1px solid @k_border; }
button.approve-opt { min-height: 28px; padding: 0 10px; border-radius: 4px; background: transparent; border: none; box-shadow: none; color: @k_muted; font-size: 11px; font-weight: 500; }
button.approve-opt.on { background: @k_raised; color: @k_text; }
.approve-warn { padding: 12px; border-radius: 6px; background: @k_surface2; }
.approve-dot { min-width: 8px; min-height: 8px; border-radius: 99px; background: @k_red; margin-top: 3px; }
.approve-foot { padding: 14px 20px; }
.approve-foot button:focus-visible { outline: 2px solid @k_accent_text; outline-offset: 2px; }
.approve-block-row { padding: 0 20px 14px 20px; }
.allow-now { min-height: 36px; padding: 0 12px; border-radius: 4px; background: @k_accent; color: @k_accent_fg; font-size: 12px; font-weight: 500; }
.allow-now:disabled { opacity: 0.5; }
.allow-now:focus-visible { outline: 2px solid @k_accent_text; outline-offset: 2px; }
.block-now { min-height: 32px; padding: 0 12px; border-radius: 4px; background: @k_surface2; border: 1px solid @k_border; color: @k_text; font-size: 12px; }
.block-now:disabled { opacity: 0.5; }
.block-now:focus-visible { outline: 2px solid @k_accent_text; outline-offset: 2px; }
.scrim { background: alpha(@k_scrim, 0.62); }
.banner { margin: 12px 16px 0 16px; padding: 12px 14px; border-radius: 6px; background: @k_surface2; border: 1px solid @k_gold; }
.banner.error { border-color: @k_coral; }
.banner.done { border-color: @k_teal; }
.banner.done .banner-icon { color: @k_teal; }
.banner .banner-icon { color: @k_gold; }
.banner + .banner, .banner-more .banner { margin-top: 6px; }
button.banner-close { min-width: 24px; min-height: 24px; padding: 0; }
.banner.error .banner-icon { color: @k_coral; }
.banner.done .banner-icon { color: @k_teal; }
button.banner-ok { min-height: 24px; padding: 0 12px; border-radius: 4px; background: transparent; border: none; box-shadow: none; color: @k_text2; font-size: 11px; font-weight: 500; }
button.banner-ok:hover { background: @k_control; }
list.sources { background: transparent; }
list.sources row { min-height: 40px; border-radius: 6px; padding: 0 4px 0 10px; margin: 0 0 2px 0; color: @k_text; }
.source-tile { border-radius: 4px; background: @k_control; }
.dim-fg { color: @k_dim; }
.teal-fg { color: @k_teal; }
list.sources row:selected { background: @k_control2; }
"#;

#[cfg(test)]
mod tests {
    use super::*;

    /// [`a_page_never_widens_the_window_now`] on every run of the tests, on a private display.
    #[test]
    fn a_page_never_widens_the_window() {
        crate::on_private_display("studio::tests::a_page_never_widens_the_window_now");
    }

    /// [`no_page_asks_for_more_than_the_window_now`] on every run of the tests, on a private display.
    #[test]
    fn no_page_asks_for_more_than_the_window() {
        crate::on_private_display("studio::tests::no_page_asks_for_more_than_the_window_now");
    }

    /// Every page fits beside the rail at every window width from 860 px to the design's (1920 px): its columns go
    /// under one another where the window is narrow, it never scrolls sideways. (Narrower, the design's fixed sizes,
    /// the scene editor's 760 px stage, which the snapping is measured on, the Audio page's 176 px strips or the 720 px
    /// card of a recording to finish, may make it scroll.) Measured with the window's style sheet, the Portuguese texts
    /// and Kalango Audio's buttons shown, as on a computer that has it. (Not the Performance page: built, it probes the
    /// machine's encoders, the GPU's included; its breakpoint was measured in the app on a private display.) (The Audio, Recording, Director and scene editor pages kept their
    /// columns side by side down to 1300 px windows, counting the window's width as theirs, and scrolled sideways up to
    /// about 1730 px; Performance between 1100 and 1150 px; Captions down to 1000 px.)
    #[test]
    #[ignore = "needs a display (headless: xvfb-run -a)"]
    fn no_page_asks_for_more_than_the_window_now() {
        // in Portuguese, the longer texts (this test runs alone in its own process: `on_private_display`, which starts it
        // in English; set before the first text is looked up)
        // SAFETY: no other thread reads the environment meanwhile
        unsafe { std::env::set_var("LANGUAGE", "pt_BR") };
        crate::on_gtk(|| {
            let t = crate::gtk_thread::PageTest::new("pages-width");
            // Kalango Audio there, as on a computer that has it: its buttons take their room on the pages
            let bin = t.dir().join("bin");
            std::fs::create_dir_all(&bin).unwrap();
            std::fs::write(bin.join("kalango-audio"), "#!/bin/sh\n").unwrap();
            std::fs::set_permissions(bin.join("kalango-audio"), std::os::unix::fs::PermissionsExt::from_mode(0o755)).unwrap();
            let path = std::env::var_os("PATH").unwrap_or_default();
            let path = std::env::join_paths(std::iter::once(bin).chain(std::env::split_paths(&path))).unwrap();
            // SAFETY: this test runs alone in its own process (`on_private_display`): no other thread reads the
            // environment meanwhile
            unsafe { std::env::set_var("PATH", path) };
            let folder = std::rc::Rc::new(std::cell::RefCell::new(t.dir().join("videos")));
            std::fs::create_dir_all(&*folder.borrow()).unwrap();
            let window = gtk::ApplicationWindow::builder().build();
            let loaded = crate::scenes::load(&t.dir().join("cenas.json"));
            let scenes = std::rc::Rc::new(std::cell::RefCell::new(loaded.scenes));
            let saver = crate::scenes::Saver::new(scenes.clone(), t.dir().join("cenas.json"), true);
            let (tx, _rx) = async_channel::bounded(1);
            let (iso_view, _) = crate::iso::view(
                gtk::Button::new(),
                gtk::Button::new(),
                gtk::Switch::new(),
                gtk::Switch::new(),
                folder.clone(),
                crate::iso::ReplayControls::new(),
            );
            let pages: Vec<(&str, gtk::Widget)> = vec![
                (
                    "audio",
                    crate::audio::page(
                        gtk::Switch::new(),
                        gtk::Switch::new(),
                        gtk::CheckButton::new(),
                        gtk::Label::new(None),
                        [gtk::ToggleButton::new(), gtk::ToggleButton::new()],
                    )
                    .upcast(),
                ),
                ("scene editor", crate::scene_editor::page(scenes.clone(), saver).0.upcast()),
                ("recording", iso_view.upcast()),
                (
                    "recordings to finish",
                    crate::recovery::page(
                        &window,
                        folder.clone(),
                        || {},
                        || {},
                        gtk::Button::new(),
                        gtk::Switch::new(),
                        gtk::Switch::new(),
                        gtk::Button::new(),
                        crate::iso::ReplayControls::new(),
                    )
                    .upcast(),
                ),
                ("broadcast", crate::broadcast::page(tx).0.upcast()),
                ("director", crate::director::page().upcast()),
                // T19: as a recording fills it (who is speaking, the captions' languages, the last line translated): a
                // text on one line held it at 1045 px in a 1000 px window
                ("director while recording", {
                    let page = crate::director::page();
                    all_shown(page.upcast_ref());
                    page.upcast()
                }),
                ("captions", crate::captions::page(&gtk::Switch::new()).upcast()),
                ("after recording", crate::after_recording::page(&window, folder.clone()).upcast()),
            ];
            // with the window's own style sheet, in a window as the app's (its paddings and fonts take their room)
            let provider = gtk::CssProvider::new();
            provider.load_from_string(&crate::app::stylesheet(false));
            gtk::style_context_add_provider_for_display(&gdk::Display::default().unwrap(), &provider, gtk::STYLE_PROVIDER_PRIORITY_USER + 1);
            let windows: Vec<gtk::Window> = pages
                .iter()
                .map(|(_, page)| {
                    let w = gtk::Window::new();
                    w.add_css_class("cast");
                    w.set_child(Some(&page_scroll(page)));
                    w
                })
                .collect();
            let mut over = Vec::new();
            // (every 10 px: each breakpoint's both sides)
            for width in (860..=1920).step_by(10) {
                crate::ui::widgets::set_window_width(width);
                // (the rail beside the pages, and the window's border)
                let room = width - 66;
                for (name, page) in &pages {
                    let (min_w, _, _, _) = page.measure(gtk::Orientation::Horizontal, -1);
                    if min_w > room {
                        over.push(format!("{name}: {min_w} px in a {width} px window"));
                    }
                }
            }
            window.destroy();
            for w in windows {
                w.destroy();
            }
            assert!(over.is_empty(), "pages wider than the window beside the rail:\n{}", over.join("\n"));
        });
    }

    /// `w` with everything it may show shown, as a recording fills it: every hidden part shown, every empty text a long
    /// one (a popover stays closed).
    fn all_shown(w: &gtk::Widget) {
        if w.is::<gtk::Popover>() {
            return;
        }
        w.set_visible(true);
        if let Some(l) = w.downcast_ref::<gtk::Label>().filter(|l| l.text().is_empty()) {
            l.set_text("Português → English, Español, Français, Deutsch · LFM3-Audio · atraso 145 ms · 5 faixas de legenda · “Santo bem, isso é ótimo de fofo! O que o bichinho, você idiota?”");
        }
        let mut c = w.first_child();
        while let Some(x) = c {
            all_shown(&x);
            c = x.next_sibling();
        }
    }

    /// A page wider than the window scrolls in it: what the window asks for is not the page's width (it would grow
    /// the window, and a window never shrinks back).
    #[test]
    #[ignore = "needs a display (headless: xvfb-run -a)"]
    fn a_page_never_widens_the_window_now() {
        crate::on_gtk(|| {
            let page = vbox(0);
            page.set_size_request(1800, 900);
            let scroll = page_scroll(&page);
            let (min_w, _, _, _) = scroll.measure(gtk::Orientation::Horizontal, -1);
            let (min_h, _, _, _) = scroll.measure(gtk::Orientation::Vertical, -1);
            assert!(min_w < 100 && min_h < 100, "{min_w}×{min_h}");
        });
    }

    /// The Broadcast block says "On air" only once a destination is on the air: connecting, or every one
    /// reconnecting, is said as it is.
    #[test]
    fn the_broadcast_block_is_on_air_only_with_a_destination_on_the_air() {
        let of = |states: &[&str]| {
            live_badge_text(&serde_json::json!({"live": states.iter().map(|s| serde_json::json!({"state": s})).collect::<Vec<_>>()}))
        };
        assert_eq!(of(&["reconnecting"]), tr("Reconnecting…"));
        assert_eq!(of(&["connecting"]), tr("Connecting…"));
        assert_eq!(of(&["reconnecting", "live"]), tr("On air"));
        assert_eq!(of(&["connecting", "reconnecting"]), tr("Reconnecting…"));
        assert_eq!(of(&[]), tr("Off"));
        // on the air over a network slower than the live: said in the block too
        let slow = serde_json::json!({"live": [{"state": "live", "slow": true}, {"state": "live", "slow": false}]});
        assert_eq!(live_badge_text(&slow), tr("On air · slow network"));
    }

    /// The narrow window as the design draws it (960 px): scenes as a strip, "Programa | Prévia" tabs with the
    /// transitions under them, Mixer/Fontes/Saúde/Diretor IA tabs, no service badge in the bar; the wide one keeps the
    /// design's columns.
    #[test]
    fn the_narrow_window_follows_the_design() {
        let narrow = layout(level_of(960));
        assert_eq!(narrow, Layout { scenes_column: false, scene_strip: true, view_tabs: true, bar_extras: false, panel_tabs: true });
        let wide = layout(level_of(1792));
        assert_eq!(wide, Layout { scenes_column: true, scene_strip: false, view_tabs: false, bar_extras: true, panel_tabs: false });
        let mid = layout(level_of(1050));
        assert!(mid.view_tabs && !mid.panel_tabs && !mid.bar_extras, "{mid:?}");
        assert_eq!(PANEL_TABS[0], 1, "the Mixer (the most used) is the first tab and the one open");
        let mut all = PANEL_TABS;
        all.sort();
        assert_eq!(all, [0, 1, 2, 3], "every panel has a tab");
    }

    /// The toolbar's menu: each entry named, none twice.
    #[test]
    fn the_menu_entries_are_named_and_distinct() {
        let titles: Vec<&str> = MenuItem::ALL.iter().map(|m| m.title()).collect();
        assert!(titles.iter().all(|t| !t.is_empty()));
        let mut dedup = titles.clone();
        dedup.sort();
        dedup.dedup();
        assert_eq!(dedup.len(), titles.len());
    }
}
