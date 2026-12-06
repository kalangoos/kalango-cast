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

    /// What the page needs from the engine that it does not have yet (said on the page, never hidden).
    pub fn missing(self) -> &'static str {
        match self {
            Section::Studio | Section::Recording => "",
            Section::Settings => tr(
                "This page is not built yet. Meanwhile each setting is where it acts: the output folder, the profile, the sound and the cursor on the Studio; the keys on Control; the recording service's consent in ~/.config/kalango/cast.toml.",
            ),
            Section::SceneEditor => tr("The engine has no scenes yet: a scene with its sources and their places comes with the scene editor."),
            Section::Audio => {
                tr("The engine records the computer's sound and the microphone, but has no live mixer yet (levels, voice isolation, tracks).")
            }
            Section::Broadcast => "",
            Section::Director => {
                tr("Asking the Director in your own words is not there yet: its page proposes chapters from what the captions hear.")
            }
            Section::Captions => "",
            Section::AfterRecording => tr("The list of the past recordings and their chapters is not in the engine yet."),
            Section::Performance => tr("The numbers of the running recording are on the Studio; the history and the test of the machine come later."),
            Section::Control => tr("Keyboard shortcuts, the phone and the control by code are not in the engine yet."),
        }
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
    head.append(&t);
    if let Some(s) = subtitle {
        let s = label(s, &["t12", "muted"]);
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

/// What the toolbar's menu offers: every entry does something real.
#[derive(Clone, Copy, Debug, PartialEq)]
enum MenuItem {
    Settings,
    Folder,
    Keys,
    About,
    Close,
}

impl MenuItem {
    const ALL: [MenuItem; 5] = [MenuItem::Settings, MenuItem::Folder, MenuItem::Keys, MenuItem::About, MenuItem::Close];

    fn title(self) -> &'static str {
        match self {
            MenuItem::Settings => tr("Settings"),
            MenuItem::Folder => tr("Open the recordings folder"),
            MenuItem::Keys => tr("Keys and control"),
            MenuItem::About => tr("About Kalango Cast"),
            MenuItem::Close => tr("Close the window"),
        }
    }
}

/// The toolbar's menu: Settings, the recordings folder, the keys (Control), About and closing the window.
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
    for item in MenuItem::ALL {
        let b = gtk::Button::builder().label(item.title()).css_classes(["flat", "app-menu-item"]).build();
        if let Some(l) = b.child().and_downcast::<gtk::Label>() {
            l.set_xalign(0.0);
        }
        let (pop2, window, go, folder) = (pop.clone(), window.clone(), go.clone(), folder.clone());
        b.connect_clicked(move |_| {
            pop2.popdown();
            match item {
                MenuItem::Settings => go(Section::Settings),
                MenuItem::Keys => go(Section::Control),
                MenuItem::Folder => {
                    let dir = folder.borrow().clone();
                    gtk::FileLauncher::new(Some(&gtk::gio::File::for_path(&dir))).launch(Some(&window), gtk::gio::Cancellable::NONE, |_| {});
                }
                MenuItem::About => about(&window),
                MenuItem::Close => window.close(),
            }
        });
        col.append(&b);
    }
    pop.set_child(Some(&col));
    button.connect_clicked(move |_| pop.popup());
}

/// "Sobre o Kalango Cast": the name, the version, the licence and where the code is.
fn about(window: &gtk::ApplicationWindow) {
    let logo = gdk::Texture::from_bytes(&glib::Bytes::from_static(LOGO)).ok();
    let d = gtk::AboutDialog::builder()
        .transient_for(window)
        .modal(true)
        .program_name(tr("Kalango Cast"))
        .version(env!("CARGO_PKG_VERSION"))
        .comments(tr("Screen recording and streaming studio of KalangoOS."))
        .license_type(gtk::License::Gpl30)
        .website(env!("CARGO_PKG_REPOSITORY"))
        .build();
    if let Some(t) = logo {
        d.set_logo(Some(&t));
    }
    d.present();
}

/// The page of a rail destination the engine does not support yet: its title, what it will do and what is missing.
fn later_page(s: Section) -> gtk::Box {
    let page = vbox(0);
    page.add_css_class("studio-later");
    let bar = vbox(2);
    bar.add_css_class("session-bar");
    let crumb = label(tr("Kalango Cast"), &["t11", "muted"]);
    line_height(&crumb, 13);
    bar.append(&crumb);
    let title = label(s.title(), &["t16", "semibold"]);
    line_height(&title, 19);
    bar.append(&title);
    page.append(&bar);
    page.append(&divider_h());
    page.append(&empty_state(s.icon().unwrap_or("video"), tr("Not available yet"), s.missing()));
    page
}

/// A line of text turned 90° (read from bottom to top, as the design's folded Director strip): GTK 4 labels cannot turn,
/// so the label sits in a `Fixed` that rotates its child.
fn vertical_text(text: &str, classes: &[&str]) -> gtk::Fixed {
    let l = label(text, classes);
    let (_, natural_w, _, _) = l.measure(gtk::Orientation::Horizontal, -1);
    let (_, natural_h, _, _) = l.measure(gtk::Orientation::Vertical, -1);
    let fixed = gtk::Fixed::new();
    fixed.set_halign(gtk::Align::Center);
    fixed.set_size_request(natural_h, natural_w);
    fixed.put(&l, 0.0, 0.0);
    let t = gtk::gsk::Transform::new().translate(&gtk::graphene::Point::new(0.0, natural_w as f32)).rotate(-90.0);
    fixed.set_child_transform(&l, Some(&t));
    fixed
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
    /// The session bar's "Studio mode" (an off placeholder) and service badge: they leave narrow windows, as in the design.
    studio_mode: gtk::Box,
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
        self.program_col.set_visible(!l.view_tabs || self.view.get() == 0);
        self.preview_col.set_visible(!l.view_tabs || self.view.get() == 1);
        let row = if l.view_tabs { gtk::Orientation::Horizontal } else { gtk::Orientation::Vertical };
        self.transitions.set_orientation(row);
        self.transitions.set_margin_top(if l.view_tabs { 0 } else { 25 });
        self.transitions_gap.set_visible(l.view_tabs);
        self.top_left.set_orientation(if l.view_tabs { gtk::Orientation::Vertical } else { gtk::Orientation::Horizontal });
        self.top_left.set_hexpand(l.view_tabs);
        self.preview_col.set_hexpand(l.view_tabs);
        if l.view_tabs {
            move_to(&self.markers, &self.center);
        } else {
            move_to(&self.markers, &self.left_col);
        }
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
        self.markers.set_size_request(if stacked { -1 } else { 600 }, 153);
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
fn page_scroll(page: &impl IsA<gtk::Widget>) -> gtk::ScrolledWindow {
    gtk::ScrolledWindow::builder().hscrollbar_policy(gtk::PolicyType::Never).vexpand(true).hexpand(true).child(page).build()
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
    rail_handle.set_child(Some(&rail));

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
    search.append(&icon("spark", 13, &["accent-fg"]));
    let entry = gtk::Entry::new();
    entry.set_placeholder_text(Some(tr("Search or ask the Director: “cut to the screen”")));
    entry.set_hexpand(true);
    entry.set_width_chars(1);
    entry.set_widget_name("search-entry");
    entry.set_sensitive(false);
    entry.set_tooltip_text(Some(Section::Director.missing()));
    search.append(&entry);
    search.append(&label("Ctrl K", &["kbd"]));
    search.set_margin_end(10);
    toolbar.append(&search);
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
    let sm = gtk::Switch::builder().sensitive(false).valign(gtk::Align::Center).build();
    sm.set_tooltip_text(Some(Section::SceneEditor.missing()));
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
    banner_box.append(&banner_dismiss);
    let banner = gtk::Revealer::builder().transition_type(gtk::RevealerTransitionType::SlideDown).transition_duration(200).child(&banner_box).build();

    // ---- scenes column (240 px): the profiles are the scenes the engine knows
    let side = vbox(4);
    side.add_css_class("scenes");
    let scenes_head = hbox(0);
    scenes_head.add_css_class("scenes-head");
    scenes_head.append(&caps(tr("SCENES")));
    scenes_head.append(&spacer());
    scenes_head.append(&not_yet_button("", Some("plus"), Section::SceneEditor.missing()));
    side.append(&scenes_head);
    let mut profile_btns: Vec<(Profile, gtk::ToggleButton)> = Vec::new();
    for (i, p) in Profile::ALL.into_iter().enumerate() {
        let row = hbox(10);
        let thumb = hbox(0);
        thumb.add_css_class("scene-thumb");
        sized(&thumb, 64, 36);
        thumb.set_valign(gtk::Align::Center);
        row.append(&thumb);
        let texts = vbox(2);
        texts.set_valign(gtk::Align::Center);
        let t = label(tr(p.title()), &["t12", "medium"]);
        line_height(&t, 15);
        texts.append(&t);
        let s = label(&cast_core::trf("Shortcut Alt+{n}", &[("n", (i + 1).to_string())]), &["t11", "muted"]);
        s.set_tooltip_text(Some(tr(p.blurb())));
        line_height(&s, 13);
        texts.append(&s);
        row.append(&texts);
        let b = gtk::ToggleButton::builder().child(&row).css_classes(["scene"]).build();
        if let Some((_, first)) = profile_btns.first() {
            b.set_group(Some(first));
        }
        side.append(&b);
        profile_btns.push((p, b));
    }
    let side_gap = vbox(0);
    side_gap.set_vexpand(true);
    side.append(&side_gap);
    for (caption, value) in [(tr("COLLECTION"), tr("No collection")), (tr("DEFAULT TRANSITION"), tr("Cut"))] {
        side.append(&caps(caption));
        let field = hbox(0);
        field.add_css_class("studio-field");
        field.append(&label(value, &["t12", "muted"]));
        field.append(&spacer());
        field.append(&icon("chevdown", 10, &["muted-fg"]));
        field.set_tooltip_text(Some(Section::SceneEditor.missing()));
        side.append(&field);
    }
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
    preview_col.append(&ph);
    let preview_box = vbox(0);
    preview_box.add_css_class("preview-box");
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
    preview_box.append(&pv);
    preview_col.append(&preview_box);
    // markers (600 × 153)
    let (markers, markers_head, markers_body) = panel(tr("Markers"), None);
    markers.set_size_request(600, 153);
    markers.set_margin_top(16);
    markers.set_hexpand(false);
    let mk = label(tr("M marks now"), &["t11", "muted"]);
    markers_head.append(&mk);
    let ml =
        label(tr("No markers yet: while recording, M or the flag marks the moment; they become the chapters in After recording."), &["t12", "muted"]);
    ml.set_wrap(true);
    ml.set_valign(gtk::Align::Center);
    ml.set_vexpand(true);
    markers_body.append(&ml);
    let markers_list = vbox(4);
    let markers_scroll = gtk::ScrolledWindow::builder().hscrollbar_policy(gtk::PolicyType::Never).vexpand(true).child(&markers_list).build();
    markers_scroll.set_visible(false);
    markers_body.append(&markers_scroll);
    let left_col = vbox(0);
    left_col.set_hexpand(false);
    let top_left = hbox(16);
    top_left.append(&preview_col);
    let transitions = vbox(8);
    transitions.set_margin_top(25);
    for (t, i) in [(tr("Cut"), "cut"), (tr("Fade"), "layers"), (tr("Slide"), "next")] {
        let b = not_yet_button(t, Some(i), Section::SceneEditor.missing());
        b.add_css_class("transition");
        b.set_size_request(104, 30);
        transitions.append(&b);
    }
    let transitions_gap = hbox(0);
    transitions_gap.set_hexpand(true);
    transitions_gap.set_visible(false);
    transitions.append(&transitions_gap);
    let swap = not_yet_button(tr("Switch"), None, Section::SceneEditor.missing());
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
    program_box.set_vexpand(false);
    program_box.set_hexpand(true);
    program_box.set_size_request(-1, 439);
    program_box.append(&empty_state(
        "display",
        tr("The program is what the recording captures"),
        tr("The engine does not send the picture to this window yet: the source chosen on the left is what goes into the file."),
    ));
    program_col.append(&program_box);
    let row1 = hbox(28);
    row1.set_valign(gtk::Align::Start);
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
    let open_audio = not_yet_button(tr("Open Audio"), Some("sliders"), Section::Audio.missing());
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
    for (name, ic, sw, now) in [(tr("Computer sound"), "volume", &desktop_switch, &desktop_now), (tr("Microphone"), "mic", &mic_switch, &mic_now)] {
        let ch = hbox(10);
        ch.add_css_class("channel");
        ch.append(&icon(ic, 14, &["muted-fg"]));
        let col = vbox(6);
        col.set_hexpand(true);
        col.append(&label(name, &["t12", "medium"]));
        now.set_visible(false);
        col.append(now);
        let meter = hbox(0);
        meter.add_css_class("meter");
        meter.set_tooltip_text(Some(Section::Audio.missing()));
        col.append(&meter);
        ch.append(&col);
        ch.append(sw);
        mixer_body.append(&ch);
    }
    let mixer_note = label(Section::Audio.missing(), &["t11", "muted"]);
    mixer_note.set_wrap(true);
    mixer_note.set_margin_top(8);
    mixer_body.append(&mixer_note);

    let (health, health_head, health_body) = panel(tr("Output health"), None);
    health.set_size_request(320, 339);
    health.set_vexpand(false);
    let _ = health_head;
    let grid = gtk::Grid::builder().row_spacing(10).column_spacing(10).build();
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
        let n = hbox(8);
        n.append(&icon(ic, 12, &["muted-fg"]));
        n.append(&label(name, &["t12", "muted"]));
        let v = label("—", &["t12", "tnum"]);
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
    file_label.set_ellipsize(gtk::pango::EllipsizeMode::Start);
    file_label.set_max_width_chars(1);
    health_body.append(&file_label);

    let row2 = hbox(16);
    row2.set_valign(gtk::Align::Start);
    row2.append(&sources_panel);
    row2.append(&mixer);
    row2.append(&health);

    // the Director as a tab of the narrow window (above 1024 px it is the strip at the right)
    let (director_panel, _, director_body) = panel(tr("AI Director"), None);
    let dn = label(Section::Director.missing(), &["t12", "muted"]);
    dn.set_wrap(true);
    director_body.append(&dn);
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
    center.append(&view_tabs);
    center.append(&row1);
    center.append(&row2_tabs);
    center.append(&row2);
    // below 1280 px the scenes column becomes a strip above the rows (the same scenes, the same shortcuts)
    let narrow_slot = vbox(0);
    let scene_strip = hbox(6);
    scene_strip.add_css_class("scene-strip");
    scene_strip.set_visible(false);
    for (p, b) in &profile_btns {
        let s = gtk::Button::builder().label(tr(p.title())).css_classes(["approve-opt"]).build();
        let sync = {
            let s = s.clone();
            move |b: &gtk::ToggleButton| {
                if b.is_active() {
                    s.add_css_class("on");
                } else {
                    s.remove_css_class("on");
                }
            }
        };
        sync(b);
        b.connect_toggled(sync);
        let b = b.clone();
        s.connect_clicked(move |_| b.set_active(true));
        scene_strip.append(&s);
    }
    narrow_slot.append(&scene_strip);
    let main_column = vbox(0);
    main_column.append(&narrow_slot);
    main_column.append(&center);
    // External: no sideways scrolling, and the content's width does not hold the window wide (the breakpoints
    // re-lay it out for the width the window gets)
    let main_scroll =
        gtk::ScrolledWindow::builder().hscrollbar_policy(gtk::PolicyType::External).hexpand(true).vexpand(true).child(&main_column).build();

    // the Director's strip (48 px), folded
    let director = vbox(12);
    director.add_css_class("director-strip");
    director.set_size_request(48, -1);
    let open_director = not_yet_button("", Some("spark"), Section::Director.missing());
    open_director.add_css_class("square32");
    open_director.set_halign(gtk::Align::Center);
    director.append(&open_director);
    director.append(&vertical_text(tr("AI Director · not available yet"), &["t11", "medium", "muted", "vtext"]));

    let responsive = std::rc::Rc::new(Responsive {
        sidebar: sidebar.clone(),
        scene_strip,
        row1: row1.clone(),
        left_col: left_col.clone(),
        top_left: top_left.clone(),
        preview_col: preview_col.clone(),
        program_col: program_col.clone(),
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
    stack.add_named(&studio, Some(Section::Studio.key()));
    let out_folder = std::rc::Rc::new(std::cell::RefCell::new(crate::app::default_folder()));
    // what the obs-websocket server asks of the studio (the app answers it)
    let (obs_ask_tx, obs_ask_rx) = async_channel::unbounded::<crate::obsws::Ask>();
    // going live goes out on the app's registered connection (the app answers it)
    let (live_ask_tx, live_ask_rx) = async_channel::bounded::<crate::broadcast::Ask>(1);
    for s in Section::RAIL.into_iter().chain([Section::Settings]) {
        if s == Section::AfterRecording {
            stack.add_named(&page_scroll(&crate::after_recording::page(&window, out_folder.clone())), Some(s.key()));
        } else if s == Section::Director {
            stack.add_named(&page_scroll(&crate::director::page()), Some(s.key()));
        } else if s == Section::SceneEditor {
            stack.add_named(&page_scroll(&crate::planned::scene_editor(cursor_check.clone())), Some(s.key()));
        } else if s == Section::Captions {
            stack.add_named(&page_scroll(&crate::captions::page()), Some(s.key()));
        } else if s == Section::Broadcast {
            stack.add_named(&page_scroll(&crate::broadcast::page(live_ask_tx.clone())), Some(s.key()));
        } else if s == Section::Control {
            let page = crate::control::page(crate::control::Studio {
                window: window.clone(),
                record: record_btn.clone(),
                flag: flag.clone(),
                pause: pause.clone(),
                obs_ask: obs_ask_tx.clone(),
                mic: mic_switch.clone(),
                desktop: desktop_switch.clone(),
                cursor: cursor_check.clone(),
                profiles: profile_btns.clone(),
                folder: out_folder.clone(),
                folder_label: folder_label.clone(),
                replay: replay.clone(),
                hand: hand.clone(),
                grants: grants.clone(),
            });
            stack.add_named(&page_scroll(&page), Some(s.key()));
        } else if s == Section::Audio {
            stack.add_named(
                &page_scroll(&crate::audio::page(desktop_switch.clone(), mic_switch.clone(), iso_check.clone(), audio_now.clone())),
                Some(s.key()),
            );
        } else if s == Section::Performance {
            stack.add_named(&page_scroll(&crate::performance::page(replay_check.clone())), Some(s.key()));
        } else if s != Section::Studio && s != Section::Recording {
            stack.add_named(&page_scroll(&later_page(s)), Some(s.key()));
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
        let first = crate::first_use::page(profile_btns.clone(), &first_sources, move || go(Section::Studio));
        stack.add_named(&page_scroll(&first), Some("first-use"));
    }
    for (s, b, _) in &navs {
        let s = *s;
        let go = go.clone();
        b.connect_clicked(move |_| go(s));
    }
    menu_popover(&menu, &window, go.clone(), out_folder.clone());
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
    // the scrim that dims the window while one of its dialogs is open (the design's "Escurecer")
    let over = gtk::Overlay::new();
    over.set_child(Some(&root));
    let scrim = hbox(0);
    scrim.add_css_class("scrim");
    scrim.set_hexpand(true);
    scrim.set_vexpand(true);
    scrim.set_visible(false);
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
        });
        add.connect_clicked(move |_| crate::add_source::open(&targets));
    }

    Widgets {
        window,
        dot,
        state_label,
        timer_label,
        service_chip,
        record_btn,
        banner,
        banner_box,
        banner_label,
        banner_dismiss,
        banner_icons: [banner_icon, banner_done],
        profile_btns,
        sources_list,
        first_sources,
        sources_empty,
        preview_title,
        preview_body,
        stat_values,
        cpu_bar,
        gpu_bar,
        stats_hint,
        flag_btn: flag.clone(),
        obs_ask: obs_ask_rx,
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
    }
}

/// The rules of the Studio on top of the sibling apps' sheet (`ui::style`): sizes and colours of the design.
pub const CSS: &str = r#"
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
button.studio-btn { min-height: 28px; padding: 0 12px 0 10px; border-radius: 4px; background: @k_control2; color: @k_text; border: 1px solid @k_border; box-shadow: none; }
button.studio-btn:disabled { color: @k_dim; }
button.studio-btn.square36 { min-width: 36px; min-height: 36px; padding: 0; }
button.studio-btn.square32 { min-width: 32px; min-height: 32px; padding: 0; background: transparent; border: none; }
button.studio-btn.transition { min-height: 30px; padding: 0 8px; }
button.studio-btn.swap { min-height: 36px; background: alpha(@k_accent, 0.35); color: @k_accent_fg; border: none; font-weight: 600; }
.scenes { padding: 6px 8px 10px 8px; background: @k_base; }
.scenes-scroll { background: @k_base; border-right: 1px solid @k_border; }
.scenes-head { padding: 0 8px 8px 8px; }
.scenes .caps { margin: 10px 8px 6px 8px; }
.scenes-head .caps { margin: 0 0 0 8px; }
button.scene { padding: 8px 10px; border-radius: 6px; background: transparent; border: none; box-shadow: none; color: @k_text; }
button.scene:hover { background: @k_control2; }
button.scene:checked { background: alpha(@k_red, 0.12); box-shadow: inset 3px 0 0 @k_red; }
.scene-thumb { border-radius: 4px; border: 1px solid @k_border; background: @k_panel; }
.studio-field { min-height: 30px; padding: 0 10px; margin: 0 8px 6px 8px; border-radius: 4px; background: @k_field; border: 1px solid @k_border; }
.studio-center { padding: 13px 16px 16px 16px; }
.preview-box { border-radius: 6px; border: 2px solid @k_accent; background: @k_panel; }
.program-box { border-radius: 6px; border: 2px solid @k_border; background: @k_panel; }
.on-air { font-size: 10px; font-weight: 700; color: @k_accent_fg; background: @k_dim; border-radius: 4px; padding: 3px 6px; }
.studio-panel { border-radius: 8px; background: @k_surface; border: 1px solid @k_border; }
.studio-panel-head { min-height: 28px; padding: 8px 8px 8px 14px; }
.studio-panel-body { padding: 4px 14px 14px 14px; }
.channel { min-height: 44px; padding: 0 0 0 0; }
.meter { min-height: 4px; border-radius: 2px; background: @k_control; }
.director-strip { padding: 12px 0; background: @k_base; border-left: 1px solid @k_border; }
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
.banner.error .banner-icon { color: @k_coral; }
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

    /// Every destination drawn but not built says what is missing (never "Ainda não disponível" alone).
    #[test]
    fn every_page_not_built_yet_says_what_is_missing() {
        for s in Section::RAIL.into_iter().chain([Section::Settings]) {
            let built = matches!(s, Section::Studio | Section::Recording | Section::Broadcast | Section::Captions);
            assert_eq!(s.missing().is_empty(), built, "{s:?}");
        }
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
