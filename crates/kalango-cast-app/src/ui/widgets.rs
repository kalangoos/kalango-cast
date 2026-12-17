//! Copied from the Kalango Mind app (know-app) to keep the sibling apps identical.
//! The Design System's components as GTK builders: labels, boxes, icons, chips, buttons, the segmented control,
//! the skeleton and the auto-adjusting `flow`. Adapted from kalango-train's `ui/widgets.rs`
//! (crates/kalango-train-app); sizes come from the FigCraft frames, colours only from the tokens.

// The component library of the design: some pieces wait for the slices that use them.
#![allow(dead_code)]

use std::rc::Rc;

use gtk::prelude::*;

use super::chip::Chip;
use super::icon_data::{IconData, ICONS};

pub fn label(text: &str, classes: &[&str]) -> gtk::Label {
    let l = gtk::Label::new(Some(text));
    l.set_xalign(0.0);
    l.set_attributes(Some(&no_hyphens()));
    for c in classes {
        l.add_css_class(c);
    }
    l
}

/// What every label of the app carries: a word broken at the end of a line gets no hyphen ("a-utomático" in the
/// consent's text, a hyphen that is not in a file's name).
pub fn no_hyphens() -> gtk::pango::AttrList {
    let attrs = gtk::pango::AttrList::new();
    attrs.insert(gtk::pango::AttrInt::new_insert_hyphens(false));
    attrs
}

/// Fixes a label's line height in px (the design tool's "auto" height of Inter: 24 for 20 px, 16 for 13 px, 13 for 11 px;
/// Pango would round the font's ascent and descent up and make every line a pixel or two taller).
pub fn line_height(l: &gtk::Label, px: i32) {
    let attrs = l.attributes().unwrap_or_default();
    attrs.insert(gtk::pango::AttrInt::new_line_height_absolute(px * gtk::pango::SCALE));
    l.set_attributes(Some(&attrs));
}

/// A label that wraps at its box's width (never widening it).
pub fn wrapping(text: &str, classes: &[&str]) -> gtk::Label {
    let l = label(text, classes);
    l.set_wrap(true);
    l.set_wrap_mode(gtk::pango::WrapMode::WordChar);
    l.set_max_width_chars(24);
    l.set_hexpand(true);
    l
}

/// A label that ellipsizes at the end and never asks for more than it gets.
pub fn ellipsized(text: &str, classes: &[&str]) -> gtk::Label {
    let l = label(text, classes);
    l.set_ellipsize(gtk::pango::EllipsizeMode::End);
    l.set_max_width_chars(1);
    l.set_hexpand(true);
    l
}

pub fn hbox(spacing: i32) -> gtk::Box {
    gtk::Box::new(gtk::Orientation::Horizontal, spacing)
}

pub fn vbox(spacing: i32) -> gtk::Box {
    gtk::Box::new(gtk::Orientation::Vertical, spacing)
}

pub fn spacer() -> gtk::Box {
    let b = hbox(0);
    b.set_hexpand(true);
    b
}

/// A number as people here write it: a decimal comma, at most one decimal place, none when it is whole (15, 1,5).
pub fn decimal(x: f64) -> String {
    let t = format!("{x:.1}");
    t.strip_suffix(".0").unwrap_or(&t).replace('.', ",")
}

fn icon_data(name: &str) -> Option<&'static IconData> {
    ICONS.iter().find(|i| i.name == name)
}

/// Draws an icon of the Design System at its drawn size, centred in `px`, in the widget's CSS colour.
pub fn icon(name: &'static str, px: i32, classes: &[&str]) -> gtk::DrawingArea {
    icon_at(name, px, 1.0, classes)
}

/// [`icon`] drawn `scale` times its drawn size (an empty picture's mark), centred in `px`; a negative `scale` turns it
/// the other way (left to right).
pub fn icon_at(name: &'static str, px: i32, scale: f64, classes: &[&str]) -> gtk::DrawingArea {
    let d = gtk::DrawingArea::new();
    d.set_content_width(px);
    d.set_content_height(px);
    d.set_valign(gtk::Align::Center);
    d.set_halign(gtk::Align::Center);
    d.set_can_target(false);
    for c in classes {
        d.add_css_class(c);
    }
    d.set_draw_func(move |w, cr, width, height| {
        let Some(ic) = icon_data(name) else { return };
        let c = w.color();
        cr.set_source_rgba(f64::from(c.red()), f64::from(c.green()), f64::from(c.blue()), f64::from(c.alpha()));
        let k = scale.abs();
        let ox = ((f64::from(width) - ic.width * k) / 2.0).round();
        let oy = ((f64::from(height) - ic.height * k) / 2.0).round();
        cr.translate(if scale < 0.0 { ox + ic.width * k } else { ox }, oy);
        cr.scale(scale, k);
        let mut last: Option<(f64, f64)> = None;
        for s in ic.segments {
            if last != Some((s[0], s[1])) {
                cr.move_to(s[0], s[1]);
            }
            cr.curve_to(s[2], s[3], s[4], s[5], s[6], s[7]);
            last = Some((s[6], s[7]));
        }
        if ic.fill {
            let _ = cr.fill_preserve();
        }
        if ic.stroke > 0.0 {
            cr.set_line_width(ic.stroke);
            cr.set_line_cap(gtk::cairo::LineCap::Round);
            cr.set_line_join(gtk::cairo::LineJoin::Round);
            let _ = cr.stroke();
        } else {
            cr.new_path();
        }
    });
    d
}

/// A chip (19 px, radius 4, Medium 11) with its optional icon and tooltip.
pub fn chip(c: &Chip) -> gtk::Box {
    let b = hbox(4);
    b.add_css_class("chip");
    b.add_css_class(c.tone.class());
    b.set_valign(gtk::Align::Center);
    b.set_halign(gtk::Align::Start);
    if let Some(i) = c.icon {
        b.append(&icon(i, 8, &[]));
    }
    let l = gtk::Label::new(Some(&c.text));
    b.append(&l);
    if let Some(t) = &c.tooltip {
        b.set_tooltip_text(Some(t));
    }
    b
}

/// Kinds of button of the Design System.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    Primary,
    Secondary,
    Flat,
    Danger,
}

pub fn button(text: &str, kind: Kind) -> gtk::Button {
    let b = gtk::Button::with_label(text);
    b.add_css_class("btn");
    b.add_css_class(match kind {
        Kind::Primary => "primary",
        Kind::Secondary => "secondary",
        Kind::Flat => "flat",
        Kind::Danger => "danger",
    });
    b.set_valign(gtk::Align::Center);
    b
}

/// A segmented control; the first item starts on. `on_pick(index)` runs when the person picks another one.
pub fn segmented(items: &[&str], on_pick: impl Fn(usize) + 'static) -> (gtk::Box, Vec<gtk::ToggleButton>) {
    let b = hbox(2);
    b.add_css_class("segmented");
    b.set_valign(gtk::Align::Center);
    // the buttons share the control's width; the control itself never grows with its row
    b.set_hexpand(false);
    let on_pick = Rc::new(on_pick);
    let mut buttons: Vec<gtk::ToggleButton> = Vec::new();
    for (i, t) in items.iter().enumerate() {
        let tb = gtk::ToggleButton::with_label(t);
        tb.set_hexpand(true);
        if let Some(first) = buttons.first() {
            tb.set_group(Some(first));
        }
        if i == 0 {
            tb.set_active(true);
        }
        let f = on_pick.clone();
        tb.connect_toggled(move |tb| {
            if tb.is_active() {
                f(i);
            }
        });
        b.append(&tb);
        buttons.push(tb);
    }
    (b, buttons)
}

/// Skeleton rows (two bars each, the design's loading state) and the blocks to shimmer.
pub fn skeleton(rows: usize) -> (gtk::Box, Vec<gtk::Widget>) {
    let b = vbox(16);
    b.set_margin_top(12);
    b.set_margin_start(12);
    b.set_margin_end(12);
    let mut blocks = Vec::new();
    for _ in 0..rows {
        let r = vbox(6);
        let a = hbox(0);
        a.add_css_class("skeleton");
        a.set_size_request(-1, 12);
        a.set_hexpand(true);
        let c = hbox(0);
        c.add_css_class("skeleton");
        c.set_size_request(200, 8);
        c.set_halign(gtk::Align::Start);
        r.append(&a);
        r.append(&c);
        blocks.push(a.upcast());
        blocks.push(c.upcast());
        b.append(&r);
    }
    (b, blocks)
}

/// Removes every child of a box.
pub fn clear(b: &gtk::Box) {
    while let Some(c) = b.first_child() {
        b.remove(&c);
    }
}

/// Opens `pop` (shown from `from`) toward the middle of the window: from `from`'s left edge to the right when it sits in
/// the window's left half, from its right edge to the left in the right half. (Centred on a widget near an edge, a
/// popover wider than it stood out past the page, over the rail, cut where the window or the screen ends.)
pub fn popup_inward(pop: &gtk::Popover, from: &impl IsA<gtk::Widget>) {
    let from: &gtk::Widget = from.upcast_ref();
    if let Some(root) = from.root() {
        let root: &gtk::Widget = root.upcast_ref();
        let middle = gtk::graphene::Point::new(from.width() as f32 / 2.0, 0.0);
        if let Some(p) = from.compute_point(root, &middle) {
            pop.set_halign(if p.x() < root.width() as f32 / 2.0 { gtk::Align::Start } else { gtk::Align::End });
        }
    }
    pop.popup();
}

/// A flow box whose children are at least `min` px wide, as many per line as fit (never a fixed column count).
pub fn flow(min: i32, spacing: u32) -> gtk::FlowBox {
    let f = gtk::FlowBox::new();
    f.set_selection_mode(gtk::SelectionMode::None);
    f.set_homogeneous(true);
    f.set_max_children_per_line(24);
    f.set_min_children_per_line(1);
    f.set_column_spacing(spacing);
    f.set_row_spacing(spacing);
    f.set_valign(gtk::Align::Start);
    f.set_widget_name(&format!("flow-{min}"));
    f
}

/// Adds `w` to a flow box with the minimum width and no default child padding.
pub fn flow_add(f: &gtk::FlowBox, w: &impl IsA<gtk::Widget>, min: i32) {
    let c = gtk::FlowBoxChild::new();
    c.set_child(Some(w));
    c.set_size_request(min, -1);
    c.set_focusable(false);
    f.append(&c);
}

/// A follower of the window's width.
type WidthFollower = Box<dyn Fn(i32)>;

thread_local! {
    /// The window's width, as the surface last laid it out (or as asked before the first layout).
    static WINDOW_WIDTH: std::cell::Cell<i32> = const { std::cell::Cell::new(i32::MAX) };
    /// Who follows it: the pages' breakpoints.
    static WIDTH_FOLLOWERS: std::cell::RefCell<Vec<WidthFollower>> = const { std::cell::RefCell::new(Vec::new()) };
}

/// Tells the pages the window's width (cheap when it did not change).
pub fn set_window_width(width: i32) {
    if WINDOW_WIDTH.with(|w| w.replace(width)) == width {
        return;
    }
    // the followers run outside the borrow: one may register another
    let followers = WIDTH_FOLLOWERS.with(|f| std::mem::take(&mut *f.borrow_mut()));
    for f in &followers {
        f(width);
    }
    WIDTH_FOLLOWERS.with(|f| {
        let mut now = f.borrow_mut();
        let added = std::mem::take(&mut *now);
        *now = followers;
        now.extend(added);
    });
}

/// Runs `f` with the window's width now (when known) and each time it changes.
pub fn on_window_width(f: impl Fn(i32) + 'static) {
    let now = WINDOW_WIDTH.with(std::cell::Cell::get);
    if now != i32::MAX {
        f(now);
    }
    WIDTH_FOLLOWERS.with(|v| v.borrow_mut().push(Box::new(f)));
}

/// Below `below` px of window, the row stacks (vertical) and the widths in `fixed` are let go; above, they come back.
pub fn reflow(row: &gtk::Box, below: i32, fixed: Vec<(gtk::Widget, i32)>) {
    let row = row.clone();
    on_window_width(move |w| {
        let stacked = w < below;
        row.set_orientation(if stacked { gtk::Orientation::Vertical } else { gtk::Orientation::Horizontal });
        for (wd, width) in &fixed {
            let (_, h) = wd.size_request();
            wd.set_size_request(if stacked { -1 } else { *width }, h);
        }
    });
}

/// A header's subtitle: whole, on more lines where the window is narrow (it never holds the window wide).
pub fn subtitle(text: &str) -> gtk::Label {
    let l = label(text, &["t11", "muted"]);
    l.set_wrap(true);
    l.set_wrap_mode(gtk::pango::WrapMode::WordChar);
    l.set_xalign(0.0);
    l.set_max_width_chars(1);
    l.set_hexpand(true);
    l
}
