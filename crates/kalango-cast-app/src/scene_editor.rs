//! "Editor de cena e fonte": the scenes of the profile's collection, edited. The layers column picks the scene (its
//! name, a new one, removing it) and its layers, top to bottom (adding one from the screens and windows on offer,
//! moving it up or down, removing it); the stage draws the scene on the 16:9 canvas (each layer a box with its name;
//! dragging one moves it); the inspector places the layer picked (a quick placement or its x, y, width, height) and
//! sets its opacity. What is changed is kept at once. A recording uses the scenes as they were when it started.

use std::cell::{Cell, RefCell};
use std::rc::Rc;

use cast_core::{tr, trf, Rect};
use gtk::prelude::*;

use crate::model::{Profile, SourceList};
use crate::planned::{caps, header, page_root, wrap};
use crate::scenes::{full, source_name, Collection, Placement, SceneDef, SceneLayer, SceneSource, Scenes, CANVAS, MAX_LAYERS};
use crate::ui::widgets::{hbox, icon, label, line_height, spacer, vbox};

/// The stage's size, px (the design's 16:9 screen).
const STAGE: (f64, f64) = (760.0, 428.0);

/// The editor's state, shared by its widgets and the app.
pub struct Editor {
    scenes: Rc<RefCell<Scenes>>,
    profile: Cell<Profile>,
    sources: RefCell<SourceList>,
    editable: Cell<bool>,
    /// The scene and the layer edited.
    scene: Cell<usize>,
    layer: Cell<Option<usize>>,
    /// Called after each change (the app redraws the Studio's scenes).
    changed: RefCell<Option<Rc<dyn Fn()>>>,
    /// Set while the widgets are filled from the state (their signals are not the person's).
    filling: Cell<bool>,
    w: Widgets,
}

struct Widgets {
    title: gtk::Label,
    scene_dd: gtk::DropDown,
    name: gtk::Entry,
    remove_scene: gtk::Button,
    layers: gtk::Box,
    add_menu: gtk::MenuButton,
    stage: gtk::DrawingArea,
    inspector: gtk::Box,
    source: gtk::Label,
    placement: gtk::DropDown,
    fields: [gtk::SpinButton; 4],
    opacity: gtk::Scale,
    up: gtk::Button,
    down: gtk::Button,
    remove: gtk::Button,
    note: gtk::Label,
}

impl Editor {
    fn with<T>(&self, f: impl FnOnce(&mut Collection) -> T) -> T {
        let mut s = self.scenes.borrow_mut();
        let c = s.collection(self.profile.get(), || None);
        f(c)
    }

    /// Keeps a change and tells the app.
    fn commit(self: &Rc<Self>) {
        if let Err(e) = crate::scenes::save_to(&crate::scenes::store_path(), &self.scenes.borrow()) {
            eprintln!("{}: {e}", tr("The scenes could not be saved"));
        }
        self.refresh();
        let cb = self.changed.borrow().clone();
        if let Some(cb) = cb {
            cb();
        }
    }

    /// The app's context: the profile (its collection), the sources on offer, and whether scenes may change now.
    pub fn set_context(self: &Rc<Self>, profile: Profile, sources: &SourceList, editable: bool) {
        let changed = self.profile.get() != profile || *self.sources.borrow() != *sources || self.editable.get() != editable;
        if !changed {
            return;
        }
        if self.profile.get() != profile {
            self.scene.set(0);
            self.layer.set(None);
        }
        self.profile.set(profile);
        *self.sources.borrow_mut() = sources.clone();
        self.editable.set(editable);
        self.refresh();
    }

    pub fn on_change(&self, f: impl Fn() + 'static) {
        *self.changed.borrow_mut() = Some(Rc::new(f));
    }

    /// Shows the scene `i` of the collection (the Studio's "+" opens the new one).
    pub fn show_scene(self: &Rc<Self>, i: usize) {
        self.scene.set(i);
        self.layer.set(None);
        self.refresh();
    }

    /// Fills every widget from the state.
    pub fn refresh(self: &Rc<Self>) {
        self.filling.set(true);
        let (names, scene) = self.with(|c| {
            let n = c.scenes.len();
            (c.scenes.iter().map(|s| s.name.clone()).collect::<Vec<_>>(), c.scenes.get(self.scene.get().min(n.saturating_sub(1))).cloned())
        });
        let si = self.scene.get().min(names.len().saturating_sub(1));
        self.scene.set(si);
        let w = &self.w;
        let model = gtk::StringList::new(&names.iter().map(String::as_str).collect::<Vec<_>>());
        w.scene_dd.set_model(Some(&model));
        w.scene_dd.set_selected(si as u32);
        let editable = self.editable.get();
        let name = scene.as_ref().map(|s| s.name.clone()).unwrap_or_default();
        w.title.set_label(&trf("Scene editor · {name}", &[("name", name.clone())]));
        if w.name.text() != name {
            w.name.set_text(&name);
        }
        w.name.set_sensitive(editable);
        w.remove_scene.set_sensitive(editable && names.len() > 1);
        // the layers, top to bottom
        while let Some(c) = w.layers.first_child() {
            w.layers.remove(&c);
        }
        let layers = scene.map(|s| s.layers).unwrap_or_default();
        if self.layer.get().is_some_and(|l| l >= layers.len()) {
            self.layer.set(None);
        }
        let mut group: Option<gtk::ToggleButton> = None;
        for (i, l) in layers.iter().enumerate().rev() {
            let row = hbox(8);
            row.add_css_class("ed-layer");
            row.set_size_request(-1, 36);
            row.append(&icon(if matches!(l.source, SceneSource::Monitor { .. }) { "display" } else { "window" }, 14, &["text2"]));
            let t = label(&source_name(&l.source), &["t12", "text2"]);
            t.set_ellipsize(gtk::pango::EllipsizeMode::End);
            t.set_max_width_chars(1);
            t.set_hexpand(true);
            row.append(&t);
            if l.opacity < 1.0 {
                row.append(&label(&format!("{} %", (l.opacity * 100.0).round() as i32), &["t11", "muted"]));
            }
            let b = gtk::ToggleButton::builder().child(&row).css_classes(["ed-layer-btn"]).build();
            if let Some(g) = &group {
                b.set_group(Some(g));
            } else {
                group = Some(b.clone());
            }
            b.set_active(self.layer.get() == Some(i));
            let me = self.clone();
            b.connect_toggled(move |b| {
                if b.is_active() && !me.filling.get() {
                    me.layer.set(Some(i));
                    me.refresh();
                }
            });
            w.layers.append(&b);
        }
        // the sources that can be added
        let menu = gtk::gio::Menu::new();
        let sources = self.sources.borrow().clone();
        for m in &sources.monitors {
            menu.append(Some(&trf("Screen {name}", &[("name", m.connector.clone())])), Some(&format!("ed.add::m:{}", m.connector)));
        }
        for win in &sources.windows {
            let t = if win.title.is_empty() { win.app_id.clone() } else { format!("{} · {}", win.app_id, win.title) };
            menu.append(Some(&cast_core::text::escape_unsafe(&t)), Some(&format!("ed.add::w:{}", win.id)));
        }
        w.add_menu.set_menu_model(Some(&menu));
        w.add_menu.set_sensitive(editable && layers.len() < MAX_LAYERS && !(sources.monitors.is_empty() && sources.windows.is_empty()));
        // the inspector
        let picked = self.layer.get().and_then(|i| layers.get(i).cloned());
        w.inspector.set_sensitive(editable && picked.is_some());
        if let Some(l) = &picked {
            w.source.set_label(&source_name(&l.source));
            let p = Placement::ALL.iter().position(|p| p.rect() == l.place).unwrap_or(Placement::ALL.len());
            w.placement.set_selected(p as u32);
            for (f, v) in w.fields.iter().zip([l.place.x, l.place.y, l.place.width, l.place.height]) {
                f.set_value(f64::from(v));
            }
            w.opacity.set_value(f64::from(l.opacity) * 100.0);
            let i = self.layer.get().unwrap_or(0);
            w.up.set_sensitive(i + 1 < layers.len());
            w.down.set_sensitive(i > 0);
        } else {
            w.source.set_label(tr("Pick a layer on the left, or add one"));
        }
        w.note.set_label(if editable {
            tr("A recording uses the scenes as they are when it starts. Drag a layer on the stage to move it.")
        } else {
            tr("While recording, the scenes are the ones the recording started with: change them after it.")
        });
        w.stage.queue_draw();
        self.filling.set(false);
    }

    /// Changes the layer picked and keeps it.
    fn edit_layer(self: &Rc<Self>, f: impl FnOnce(&mut SceneLayer)) {
        if self.filling.get() || !self.editable.get() {
            return;
        }
        let (si, li) = (self.scene.get(), self.layer.get());
        let Some(li) = li else { return };
        let done = self.with(|c| c.scenes.get_mut(si).and_then(|s| s.layers.get_mut(li)).map(f).is_some());
        if done {
            self.commit();
        }
    }

    fn edit_scene(self: &Rc<Self>, f: impl FnOnce(&mut SceneDef)) {
        if self.filling.get() || !self.editable.get() {
            return;
        }
        let si = self.scene.get();
        if self.with(|c| c.scenes.get_mut(si).map(f).is_some()) {
            self.commit();
        }
    }

    /// The layer of the scene shown under a point of the stage (the topmost one).
    fn layer_at(&self, x: f64, y: f64) -> Option<usize> {
        let (cx, cy) = stage_to_canvas(x, y);
        let si = self.scene.get();
        self.with(|c| {
            let layers = c.scenes.get(si).map(|s| s.layers.clone()).unwrap_or_default();
            layers.iter().enumerate().rev().find(|(_, l)| contains(l.place, cx, cy)).map(|(i, _)| i)
        })
    }
}

/// Draws a scene's layers in a `width` × `height` box (the canvas scaled): each a tinted box, the picked one outlined;
/// with `text`, each with its source's name. Used by the editor's stage, the Studio's thumbnails and its Prévia.
pub fn draw_layers(cr: &gtk::cairo::Context, width: f64, height: f64, layers: &[SceneLayer], picked: Option<usize>, text: Option<&gtk::gdk::RGBA>) {
    let (sw, sh) = (width / f64::from(CANVAS.0), height / f64::from(CANVAS.1));
    let palette = [(0.557, 0.824, 0.765), (0.647, 0.631, 0.886), (0.898, 0.788, 0.549), (0.878, 0.424, 0.459)];
    cr.save().ok();
    cr.rectangle(0.0, 0.0, width, height);
    cr.clip();
    let line = if text.is_some() { 1.0 } else { 0.75 };
    for (i, l) in layers.iter().enumerate() {
        let (r, g, b) = palette[i % palette.len()];
        let (x, y, w, h) = (f64::from(l.place.x) * sw, f64::from(l.place.y) * sh, f64::from(l.place.width) * sw, f64::from(l.place.height) * sh);
        cr.set_source_rgba(r, g, b, 0.18 + 0.2 * f64::from(l.opacity));
        cr.rectangle(x, y, w, h);
        let _ = cr.fill();
        let on = picked == Some(i);
        cr.set_source_rgba(r, g, b, if on { 1.0 } else { 0.7 });
        cr.set_line_width(if on { 2.5 } else { line });
        cr.rectangle(x + line / 2.0, y + line / 2.0, w - line, h - line);
        let _ = cr.stroke();
        if let Some(t) = text {
            cr.set_source_rgba(f64::from(t.red()), f64::from(t.green()), f64::from(t.blue()), 0.9);
            cr.set_font_size(12.0);
            cr.move_to(x + 8.0, y + 18.0);
            let _ = cr.show_text(&source_name(&l.source));
        }
    }
    cr.restore().ok();
}

/// A stage point in canvas pixels.
pub fn stage_to_canvas(x: f64, y: f64) -> (f64, f64) {
    (x * f64::from(CANVAS.0) / STAGE.0, y * f64::from(CANVAS.1) / STAGE.1)
}

fn contains(r: Rect, x: f64, y: f64) -> bool {
    x >= f64::from(r.x) && y >= f64::from(r.y) && x < f64::from(r.x + r.width) && y < f64::from(r.y + r.height)
}

/// `r` moved by (`dx`, `dy`) canvas pixels, kept with at least a quarter of it on the canvas.
pub fn moved(r: Rect, dx: f64, dy: f64) -> Rect {
    let (w, h) = (f64::from(CANVAS.0), f64::from(CANVAS.1));
    let x = (f64::from(r.x) + dx).clamp(-f64::from(r.width) * 0.75, w - f64::from(r.width) * 0.25).max(0.0);
    let y = (f64::from(r.y) + dy).clamp(-f64::from(r.height) * 0.75, h - f64::from(r.height) * 0.25).max(0.0);
    Rect { x: x.round() as u32, y: y.round() as u32, ..r }
}

/// The page, and its state for the app.
pub fn page(scenes: Rc<RefCell<Scenes>>, cursor: gtk::CheckButton) -> (gtk::Box, Rc<Editor>) {
    let root = page_root(header(tr("Scene editor"), tr("The profile's scenes: what each shows and where"), &[]));
    // the header's title follows the scene
    let title = root
        .first_child()
        .and_then(|h| h.first_child())
        .and_then(|t| t.first_child())
        .and_then(|l| l.downcast::<gtk::Label>().ok())
        .unwrap_or_else(|| label("", &[]));
    let main = hbox(0);
    main.set_vexpand(true);

    // ---- layers column (268)
    let col = vbox(0);
    col.add_css_class("ed-layers");
    col.set_size_request(268, -1);
    col.set_hexpand(false);
    let sc = caps(tr("Scene"));
    sc.set_margin_start(8);
    col.append(&sc);
    let scene_row = hbox(6);
    scene_row.set_margin_top(8);
    scene_row.set_margin_start(8);
    scene_row.set_margin_end(8);
    let scene_dd = gtk::DropDown::from_strings(&[]);
    scene_dd.set_hexpand(true);
    scene_dd.add_css_class("studio-dd");
    scene_row.append(&scene_dd);
    let remove_scene = gtk::Button::builder().child(&icon("close", 14, &["text2"])).css_classes(["studio-btn", "square32"]).build();
    remove_scene.set_tooltip_text(Some(tr("Remove this scene")));
    scene_row.append(&remove_scene);
    col.append(&scene_row);
    let name = gtk::Entry::builder().placeholder_text(tr("Scene name")).css_classes(["ed-field"]).build();
    name.set_margin_top(6);
    name.set_margin_start(8);
    name.set_margin_end(8);
    col.append(&name);
    let lc = caps(tr("Layers (top to bottom)"));
    lc.set_margin_start(8);
    lc.set_margin_top(16);
    col.append(&lc);
    let layers = vbox(2);
    layers.set_margin_top(8);
    col.append(&layers);
    let add_menu = gtk::MenuButton::builder().css_classes(["studio-btn"]).build();
    {
        let r = hbox(6);
        r.append(&icon("plus", 14, &["text2"]));
        r.append(&label(tr("Add a layer"), &["t12"]));
        add_menu.set_child(Some(&r));
    }
    add_menu.set_margin_top(8);
    add_menu.set_margin_start(8);
    add_menu.set_halign(gtk::Align::Start);
    col.append(&add_menu);
    let cursor_row = hbox(8);
    cursor_row.set_margin_top(16);
    cursor_row.set_margin_start(8);
    let cursor_box = gtk::CheckButton::with_label(tr("Capture the cursor"));
    cursor.bind_property("active", &cursor_box, "active").bidirectional().sync_create().build();
    cursor_row.append(&cursor_box);
    col.append(&cursor_row);
    main.append(&col);

    // ---- the stage
    let body = vbox(0);
    body.add_css_class("perf-body");
    body.add_css_class("ed-stage");
    body.set_hexpand(true);
    let st = label(tr("16:9 · Program"), &["t12", "medium", "text2"]);
    line_height(&st, 15);
    body.append(&st);
    let stage = gtk::DrawingArea::new();
    stage.add_css_class("plan-canvas");
    stage.set_content_width(STAGE.0 as i32);
    stage.set_content_height(STAGE.1 as i32);
    stage.set_halign(gtk::Align::Start);
    stage.set_margin_top(9);
    body.append(&stage);
    let note = wrap("", &["t11", "muted"]);
    note.set_margin_top(10);
    note.set_size_request(STAGE.0 as i32, -1);
    note.set_hexpand(false);
    body.append(&note);
    main.append(&body);

    // ---- inspector (340)
    let side = vbox(0);
    side.add_css_class("dir-side");
    side.set_size_request(340, -1);
    side.set_hexpand(false);
    let it = label(tr("Layer"), &["t14", "semibold"]);
    line_height(&it, 17);
    side.append(&it);
    let source = label("", &["t11", "muted"]);
    source.set_ellipsize(gtk::pango::EllipsizeMode::End);
    source.set_max_width_chars(1);
    source.set_hexpand(true);
    source.set_margin_top(3);
    side.append(&source);
    let inspector = vbox(0);
    let tc = caps(tr("Transform"));
    tc.set_margin_top(14);
    inspector.append(&tc);
    let mut names: Vec<&str> = Placement::ALL.iter().map(|p| tr(p.title())).collect();
    names.push(tr("Custom"));
    let placement = gtk::DropDown::from_strings(&names);
    placement.add_css_class("studio-dd");
    placement.set_margin_top(8);
    inspector.append(&placement);
    let grid = gtk::Grid::builder().row_spacing(5).column_spacing(8).column_homogeneous(true).margin_top(8).build();
    let make = |max: u32| {
        let s = gtk::SpinButton::with_range(0.0, f64::from(max), 1.0);
        s.add_css_class("ed-field");
        s.set_width_chars(4);
        s
    };
    let fields = [make(CANVAS.0 - 1), make(CANVAS.1 - 1), make(CANVAS.0 * 4), make(CANVAS.1 * 4)];
    for (i, (t, f)) in ["X", "Y", tr("Width"), tr("Height")].iter().zip(&fields).enumerate() {
        let c = vbox(4);
        let l = label(t, &["t11", "muted"]);
        line_height(&l, 13);
        c.append(&l);
        c.append(f);
        grid.attach(&c, (i % 2) as i32, (i / 2) as i32, 1, 1);
    }
    inspector.append(&grid);
    let oc = caps(tr("Opacity"));
    oc.set_margin_top(14);
    inspector.append(&oc);
    let opacity = gtk::Scale::with_range(gtk::Orientation::Horizontal, 0.0, 100.0, 1.0);
    opacity.set_draw_value(true);
    opacity.set_margin_top(4);
    inspector.append(&opacity);
    let actions = hbox(6);
    actions.set_margin_top(16);
    let btn = |t: &str, ic: Option<&'static str>| {
        let r = hbox(6);
        if let Some(i) = ic {
            r.append(&icon(i, 14, &["text2"]));
        }
        r.append(&label(t, &["t12"]));
        gtk::Button::builder().child(&r).css_classes(["studio-btn"]).build()
    };
    let up = btn(tr("Up"), None);
    let down = btn(tr("Down"), None);
    let remove = btn(tr("Remove"), Some("close"));
    actions.append(&up);
    actions.append(&down);
    actions.append(&spacer());
    actions.append(&remove);
    inspector.append(&actions);
    side.append(&inspector);
    main.append(&side);
    crate::ui::widgets::reflow(&main, 1300, vec![(col.clone().upcast(), 268), (side.clone().upcast(), 340)]);
    root.append(&main);

    let ed = Rc::new(Editor {
        scenes,
        profile: Cell::new(Profile::Work),
        sources: RefCell::new(SourceList::default()),
        editable: Cell::new(true),
        scene: Cell::new(0),
        layer: Cell::new(None),
        changed: RefCell::new(None),
        filling: Cell::new(false),
        w: Widgets {
            title,
            scene_dd,
            name,
            remove_scene,
            layers,
            add_menu,
            stage,
            inspector,
            source,
            placement,
            fields,
            opacity,
            up,
            down,
            remove,
            note,
        },
    });
    wire(&ed, &root);
    (root, ed)
}

fn wire(ed: &Rc<Editor>, root: &gtk::Box) {
    let w = &ed.w;
    // adding a layer: the source picked from the menu, whole canvas for the first, a corner for the next ones
    let group = gtk::gio::SimpleActionGroup::new();
    let add = gtk::gio::SimpleAction::new("add", Some(glib_str()));
    {
        let ed = ed.clone();
        add.connect_activate(move |_, v| {
            let Some(key) = v.and_then(|v| v.get::<String>()) else { return };
            let sources = ed.sources.borrow().clone();
            let source = if let Some(c) = key.strip_prefix("m:") {
                SceneSource::Monitor { connector: c.to_string() }
            } else if let Some(win) =
                key.strip_prefix("w:").and_then(|i| i.parse::<u64>().ok()).and_then(|id| sources.windows.iter().find(|w| w.id == id))
            {
                SceneSource::Window { app_id: win.app_id.clone(), title: win.title.clone() }
            } else {
                return;
            };
            let si = ed.scene.get();
            let added = ed.with(|c| {
                let s = c.scenes.get_mut(si)?;
                if s.layers.len() >= MAX_LAYERS {
                    return None;
                }
                let place = if s.layers.is_empty() { Placement::Full.rect() } else { Placement::CornerBottomRight.rect() };
                s.layers.push(SceneLayer { place, ..full(source) });
                Some(s.layers.len() - 1)
            });
            if let Some(i) = added {
                ed.layer.set(Some(i));
                ed.commit();
            }
        });
    }
    group.add_action(&add);
    root.insert_action_group("ed", Some(&group));
    {
        let ed = ed.clone();
        w.scene_dd.connect_selected_notify(move |dd| {
            if !ed.filling.get() {
                ed.show_scene(dd.selected() as usize);
            }
        });
    }
    {
        let ed = ed.clone();
        w.name.connect_changed(move |e| {
            let t = e.text().trim().chars().take(60).collect::<String>();
            if !t.is_empty() {
                ed.edit_scene(|s| s.name = t);
            }
        });
    }
    {
        let ed = ed.clone();
        w.remove_scene.connect_clicked(move |_| {
            if !ed.editable.get() {
                return;
            }
            let si = ed.scene.get();
            let removed = ed.with(|c| {
                if c.scenes.len() <= 1 || si >= c.scenes.len() {
                    return false;
                }
                c.scenes.remove(si);
                if c.selected >= c.scenes.len() || c.selected == si {
                    c.selected = 0;
                } else if c.selected > si {
                    c.selected -= 1;
                }
                true
            });
            if removed {
                ed.scene.set(si.saturating_sub(1));
                ed.layer.set(None);
                ed.commit();
            }
        });
    }
    {
        let ed = ed.clone();
        w.placement.connect_selected_notify(move |dd| {
            if let Some(p) = Placement::ALL.get(dd.selected() as usize) {
                let r = p.rect();
                ed.edit_layer(|l| l.place = r);
            }
        });
    }
    for (i, f) in w.fields.iter().enumerate() {
        let ed = ed.clone();
        f.connect_value_changed(move |s| {
            let v = s.value().max(if i >= 2 { 1.0 } else { 0.0 }) as u32;
            ed.edit_layer(|l| match i {
                0 => l.place.x = v,
                1 => l.place.y = v,
                2 => l.place.width = v,
                _ => l.place.height = v,
            });
        });
    }
    {
        let ed = ed.clone();
        w.opacity.connect_value_changed(move |s| {
            let v = (s.value() / 100.0).clamp(0.0, 1.0) as f32;
            ed.edit_layer(|l| l.opacity = v);
        });
    }
    // up = towards the top (later in the stack)
    for (b, delta) in [(&w.up, 1isize), (&w.down, -1)] {
        let ed = ed.clone();
        b.connect_clicked(move |_| {
            let (si, Some(li)) = (ed.scene.get(), ed.layer.get()) else { return };
            let to = li as isize + delta;
            let moved = ed.with(|c| {
                let s = c.scenes.get_mut(si)?;
                (to >= 0 && (to as usize) < s.layers.len()).then(|| s.layers.swap(li, to as usize))
            });
            if moved.is_some() {
                ed.layer.set(Some(to as usize));
                ed.commit();
            }
        });
    }
    {
        let ed = ed.clone();
        w.remove.connect_clicked(move |_| {
            let (si, Some(li)) = (ed.scene.get(), ed.layer.get()) else { return };
            if ed.with(|c| c.scenes.get_mut(si).filter(|s| li < s.layers.len()).map(|s| s.layers.remove(li)).is_some()) {
                ed.layer.set(None);
                ed.commit();
            }
        });
    }
    // the stage: the layers as boxes, the picked one outlined; dragging one moves it
    {
        let ed2 = ed.clone();
        w.stage.set_draw_func(move |area, cr, width, height| {
            let si = ed2.scene.get();
            let layers = ed2.with(|c| c.scenes.get(si).map(|s| s.layers.clone()).unwrap_or_default());
            draw_layers(cr, f64::from(width), f64::from(height), &layers, ed2.layer.get(), Some(&area.color()));
            if layers.is_empty() {
                let text = area.color();
                cr.set_source_rgba(f64::from(text.red()), f64::from(text.green()), f64::from(text.blue()), 0.6);
                cr.set_font_size(13.0);
                cr.move_to(24.0, f64::from(height) / 2.0);
                let _ = cr.show_text(tr("This scene is empty: add a layer on the left"));
            }
        });
        let drag = gtk::GestureDrag::new();
        let start: Rc<Cell<Option<(usize, Rect)>>> = Rc::new(Cell::new(None));
        {
            let (ed, start) = (ed.clone(), start.clone());
            drag.connect_drag_begin(move |_, x, y| {
                let hit = ed.layer_at(x, y);
                ed.layer.set(hit);
                let si = ed.scene.get();
                start.set(hit.and_then(|i| ed.with(|c| c.scenes.get(si).and_then(|s| s.layers.get(i)).map(|l| (i, l.place)))));
                ed.refresh();
            });
        }
        {
            let (ed, start) = (ed.clone(), start.clone());
            drag.connect_drag_update(move |_, dx, dy| {
                let Some((i, r)) = start.get() else { return };
                if !ed.editable.get() {
                    return;
                }
                let (cx, cy) = stage_to_canvas(dx, dy);
                let si = ed.scene.get();
                ed.with(|c| {
                    if let Some(l) = c.scenes.get_mut(si).and_then(|s| s.layers.get_mut(i)) {
                        l.place = moved(r, cx, cy);
                    }
                });
                ed.w.stage.queue_draw();
            });
        }
        {
            let ed = ed.clone();
            drag.connect_drag_end(move |_, _, _| {
                if start.take().is_some() {
                    ed.commit();
                }
            });
        }
        w.stage.add_controller(drag);
    }
}

fn glib_str() -> &'static gtk::glib::VariantTy {
    gtk::glib::VariantTy::STRING
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_stage_maps_to_the_canvas_and_a_moved_layer_stays_on_it() {
        assert_eq!(stage_to_canvas(760.0, 428.0), (1920.0, 1080.0));
        assert_eq!(stage_to_canvas(380.0, 214.0), (960.0, 540.0));
        let r = Rect { x: 100, y: 100, width: 480, height: 270 };
        assert_eq!(moved(r, 50.0, -20.0), Rect { x: 150, y: 80, ..r });
        // far to the left or up: kept at the edge (no negative place)
        assert_eq!(moved(r, -5000.0, -5000.0), Rect { x: 0, y: 0, ..r });
        // far to the right: a quarter of it stays on the canvas
        assert_eq!(moved(r, 5000.0, 5000.0), Rect { x: 1920 - 120, y: (1080.0f64 - 270.0 * 0.25).round() as u32, ..r });
        assert!(contains(r, 100.0, 100.0) && !contains(r, 580.0, 100.0));
    }
}
