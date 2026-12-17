//! "Editor de cena e fonte": the scenes of the profile's collection, edited as the design draws it. The layers column
//! lists the scene's layers top to bottom (dragged to reorder, the eye hides one, the right button renames, moves or
//! removes it, "+" adds a screen or a window on offer); the stage draws the scene on the 16:9 canvas (a click picks a
//! layer, dragging moves it with snapping to the edges, the centre, the safe margin and the other layers, the handles
//! resize it, the keyboard nudges it); the inspector sets the picked layer's place, rotation, crop, mask and filters.
//! Every change is kept at once and can be undone. A recording uses the scenes as they were when it started.
//!
//! The formats: the switch in the header picks which one the stage edits (16:9, 9:16 or 1:1, each its own layout of the
//! same layers: dragging, resizing, snapping, the arrows and the inspector's X/Y/W/H change that format's place only);
//! the two panels beside it show the other two, live with the scene's preview. A recording makes the formats its
//! collection asks for (the Studio's Prévia menu), each a file of its own.

use std::cell::{Cell, RefCell};
use std::rc::Rc;

use cast_core::{tr, trf, Place};
use gtk::prelude::*;
use gtk::{gdk, glib};

use crate::groups::Row;
use crate::model::{Profile, SourceList};
use crate::planned::{caps, page_root, wrap};
use crate::scenes::{
    canvas_of, full, BackgroundBlur, CaptionStyle, ChromaKey, Collection, ColorFix, Mask, Placement, SceneDef, SceneLayer, SceneSource, Scenes,
    BLUR_STRENGTH, CANVAS, MAX_LAYERS,
};
use crate::ui::widgets::{hbox, icon, label, line_height, vbox};
use cast_core::Format;

/// The stage's size, px, and the 9:16 and 1:1 ones: inside their 1 px border, so the boxes are the design's screens
/// (760 × 428, 241 × 428, 260 × 260).
const STAGE: (f64, f64) = (758.0, 426.0);
const VERTICAL: (i32, i32) = (239, 426);
const SQUARE: i32 = 258;
/// From this window width the header's tools stand beside its title (below, under it).
const HEAD_SIDE_BY_SIDE: i32 = 1120;
/// From this window width the 9:16 panel stands beside the 16:9 stage (below, under it).
const FORMATS_SIDE_BY_SIDE: i32 = 1140;
/// From this window width the snapping notes stand beside the 1:1 panel (below, under it).
const SQUARE_SIDE_BY_SIDE: i32 = 880;
/// From this window width the layers and the inspector stand beside the stage (below, under it). These are windows'
/// widths: the rail and the paddings counted, the page fits (the test `no_page_asks_for_more_than_the_window` holds
/// them; the layers and the inspector used to stand beside the stage from 1300 px, and the page scrolled sideways up
/// to 1730).
const COLUMNS_SIDE_BY_SIDE: i32 = 1730;
/// Snapping: within this many stage px of a guide; the safe margin, canvas px.
const SNAP_PX: f64 = 8.0;
const MARGIN: f64 = 24.0;
/// The smallest layer side, canvas px; the undo steps kept.
const MIN_SIDE: f64 = 16.0;
const UNDO_MAX: usize = 50;
/// The steps of one gesture (a slider dragged, a key held) come at most this far apart.
const GESTURE_GAP: std::time::Duration = std::time::Duration::from_millis(800);

/// What a gesture acts on: a layer, or a group (its layers).
type Target = (Option<usize>, Option<u32>);

/// A gesture's last step: what, on which layer or group (profile, scene, target) in which format, when.
type GestureStep = (Gesture, Profile, usize, Target, Format, std::time::Instant);

/// Whether `step` goes on the gesture whose last step was `last` (the same gesture on the same layer or group, in the
/// same format, soon enough).
fn continues(last: Option<GestureStep>, step: Option<GestureStep>) -> bool {
    match (last, step) {
        (Some((g0, p0, s0, l0, f0, t0)), Some((g, p, s, l, f, t))) => {
            (g0, p0, s0, l0, f0) == (g, p, s, l, f) && t.saturating_duration_since(t0) < GESTURE_GAP
        }
        _ => false,
    }
}

/// What a run of small changes comes from (each run is one undo step).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Gesture {
    /// The arrows nudging the layer on the stage.
    Nudge,
    /// A field's ↑/↓ steps (its index: X, Y, width, height, rotation, then the crop's four).
    Field(usize),
    Feather,
    Tolerance,
    Temperature,
    Contrast,
    BlurStrength,
    CaptionSize,
}

/// A guide the layer snapped to, canvas px: a vertical line at x or a horizontal one at y.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Guide {
    V(f64),
    H(f64),
}

/// A selection handle.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Handle {
    TopLeft,
    Top,
    TopRight,
    Left,
    Right,
    BottomLeft,
    Bottom,
    BottomRight,
}

impl Handle {
    pub const ALL: [Handle; 8] =
        [Handle::TopLeft, Handle::Top, Handle::TopRight, Handle::Left, Handle::Right, Handle::BottomLeft, Handle::Bottom, Handle::BottomRight];

    /// Which sides it moves: x (−1 left, 1 right, 0 none) and y (−1 top, 1 bottom, 0 none).
    fn sides(self) -> (i8, i8) {
        match self {
            Handle::TopLeft => (-1, -1),
            Handle::Top => (0, -1),
            Handle::TopRight => (1, -1),
            Handle::Left => (-1, 0),
            Handle::Right => (1, 0),
            Handle::BottomLeft => (-1, 1),
            Handle::Bottom => (0, 1),
            Handle::BottomRight => (1, 1),
        }
    }

    /// Where it is drawn for a box (x, y, w, h).
    fn at(self, (x, y, w, h): (f64, f64, f64, f64)) -> (f64, f64) {
        let (sx, sy) = self.sides();
        (x + w * (f64::from(sx) + 1.0) / 2.0, y + h * (f64::from(sy) + 1.0) / 2.0)
    }
}

/// Where format `f`'s canvas goes in a `width` × `height` box (fitted, centred): (x, y, width, height, box px per
/// canvas px). A box of the canvas' own shape (within 1 %: the 16:9 stage) is filled whole.
pub fn fit_box(width: f64, height: f64, f: Format) -> (f64, f64, f64, f64, f64) {
    let (cw, ch) = (f64::from(canvas_of(f).0), f64::from(canvas_of(f).1));
    let k = (width / cw).min(height / ch);
    if ((width / height) / (cw / ch) - 1.0).abs() < 0.01 {
        return (0.0, 0.0, width, height, k);
    }
    let (w, h) = (cw * k, ch * k);
    ((width - w) / 2.0, (height - h) / 2.0, w, h, k)
}

/// The largest box of the shape `width` × `height` inside `place`, centred in it: a cropped layer keeps its proportions
/// where its kind goes (a shape of nothing leaves `place` as it is).
pub fn fit_shape(place: Place, width: u32, height: u32) -> Place {
    if width == 0 || height == 0 || place.width == 0 || place.height == 0 {
        return place;
    }
    let k = (f64::from(place.width) / f64::from(width)).min(f64::from(place.height) / f64::from(height));
    let w = ((f64::from(width) * k).round() as u32).clamp(1, place.width);
    let h = ((f64::from(height) * k).round() as u32).clamp(1, place.height);
    Place { x: place.x + ((place.width - w) / 2) as i32, y: place.y + ((place.height - h) / 2) as i32, width: w, height: h }
}

/// Stage px to canvas px of format `f`, each axis (the 16:9 stage is filled whole, its axes a hair apart).
fn stage_scale(f: Format) -> (f64, f64) {
    let (_, _, w, h, _) = fit_box(STAGE.0, STAGE.1, f);
    (f64::from(canvas_of(f).0) / w, f64::from(canvas_of(f).1) / h)
}

/// A stage point in canvas pixels of format `f` (its canvas fitted in the stage).
pub fn stage_to_canvas_in(f: Format, x: f64, y: f64) -> (f64, f64) {
    let (ox, oy, w, h, _) = fit_box(STAGE.0, STAGE.1, f);
    let (cw, ch) = canvas_of(f);
    ((x - ox) * f64::from(cw) / w, (y - oy) * f64::from(ch) / h)
}

/// Whether canvas point (x, y) of format `f` falls in the layer (turned with it).
fn hits(l: &SceneLayer, f: Format, x: f64, y: f64) -> bool {
    let r = l.place_in(f);
    let (cx, cy) = (f64::from(r.x) + f64::from(r.width) / 2.0, f64::from(r.y) + f64::from(r.height) / 2.0);
    let a = -f64::from(l.rotation).to_radians();
    let (dx, dy) = (x - cx, y - cy);
    let (u, v) = (dx * a.cos() - dy * a.sin(), dx * a.sin() + dy * a.cos());
    u.abs() <= f64::from(r.width) / 2.0 && v.abs() <= f64::from(r.height) / 2.0
}

/// The lines a layer snaps to: the `canvas`' edges, its centre and its safe margin, and the other layers' edges and
/// centres. (vertical xs, horizontal ys), canvas px.
pub fn snap_lines(others: &[Place], canvas: (u32, u32)) -> (Vec<f64>, Vec<f64>) {
    let (w, h) = (f64::from(canvas.0), f64::from(canvas.1));
    let mut xs = vec![0.0, MARGIN, w / 2.0, w - MARGIN, w];
    let mut ys = vec![0.0, MARGIN, h / 2.0, h - MARGIN, h];
    for r in others {
        let (x, y, rw, rh) = (f64::from(r.x), f64::from(r.y), f64::from(r.width), f64::from(r.height));
        xs.extend([x, x + rw / 2.0, x + rw]);
        ys.extend([y, y + rh / 2.0, y + rh]);
    }
    (xs, ys)
}

/// The smallest shift (at most `thr`) that puts one of `edges` on one of `lines`, and that line.
fn nearest(edges: &[f64], lines: &[f64], thr: f64) -> Option<(f64, f64)> {
    let mut best: Option<(f64, f64)> = None;
    for e in edges {
        for l in lines {
            let d = l - e;
            if d.abs() <= thr && best.is_none_or(|(b, _)| d.abs() < b.abs()) {
                best = Some((d, *l));
            }
        }
    }
    best
}

/// `r` moved by (`dx`, `dy`) canvas px: with `lines`, its edges or its centre caught by a line within `thr` canvas
/// px (the guides it caught come back); kept with at least a quarter of it on the `canvas`, past every edge alike (as
/// [`crate::scenes::on_canvas`] keeps it).
pub fn move_rect(r: Place, dx: f64, dy: f64, lines: Option<&(Vec<f64>, Vec<f64>)>, thr: f64, canvas: (u32, u32)) -> (Place, Vec<Guide>) {
    let (w, h) = (f64::from(r.width), f64::from(r.height));
    let (mut x, mut y) = (f64::from(r.x) + dx, f64::from(r.y) + dy);
    let mut guides = Vec::new();
    if let Some((xs, ys)) = lines {
        if let Some((d, l)) = nearest(&[x, x + w / 2.0, x + w], xs, thr) {
            x += d;
            guides.push(Guide::V(l));
        }
        if let Some((d, l)) = nearest(&[y, y + h / 2.0, y + h], ys, thr) {
            y += d;
            guides.push(Guide::H(l));
        }
    }
    let keep = |l: f64, c: u32| (l / 4.0).floor().clamp(1.0, f64::from(c));
    let (kw, kh) = (keep(w, canvas.0), keep(h, canvas.1));
    let x = x.round().clamp(kw - w, f64::from(canvas.0) - kw);
    let y = y.round().clamp(kh - h, f64::from(canvas.1) - kh);
    (Place { x: x as i32, y: y as i32, ..r }, guides)
}

/// One axis of a resize: the layer starts at `a0` and is `l0` long on a canvas `c` long; `side` is the edge the
/// handle moves (−1 the near one, 1 the far one, 0 neither), `centred` moves both around the middle. The lengths it
/// may take (lo, hi): never past the edge that stays (at least [`MIN_SIDE`]), at least a quarter of the layer on the
/// canvas whichever side it sticks out of (as moving and [`crate::scenes::sanitize`] keep it), the edges it moves no
/// farther out than the canvas or than they already were, the same past the left and top as past the right and
/// bottom, and at most four canvases long (the engine's limit).
fn resize_bounds(a0: f64, l0: f64, side: i8, centred: bool, c: f64) -> (f64, f64) {
    let far = c.max(a0 + l0);
    let near = a0.min(0.0);
    let (lo, hi) = if side == 0 {
        (l0, l0)
    } else if centred {
        // starting at m − l/2 (rounded) and a quarter on the canvas on either side: m − l/2 + ½ ≤ c − l/4, and
        // m + l/2 − ½ ≥ l/4
        let m = a0 + l0 / 2.0;
        (MIN_SIDE.max((4.0 * (m - c) + 2.0).ceil()).max((2.0 - 4.0 * m).ceil()), 2.0 * (m - near).min(far - m))
    } else if side > 0 {
        // starting at a0 with a quarter on the canvas: a0 + l ≥ l/4
        (MIN_SIDE.max((-4.0 * a0 / 3.0).ceil()), far - a0)
    } else {
        // starting at r0 − l with a quarter on the canvas: r0 − l ≤ c − l/4
        let r0 = a0 + l0;
        (MIN_SIDE.max((4.0 * (r0 - c) / 3.0).ceil()), r0 - near)
    };
    let hi = hi.min(4.0 * c);
    (lo.min(hi), hi)
}

/// How one axis of a resize moves: the side that moves (−1 the near one, 1 the far one, 0 neither) and whether both
/// move around the middle.
type Axis = (i8, bool);

/// The axis an edge handle does not drag, when the proportion is kept: it grows or shrinks around its middle, or, where
/// the canvas leaves no room for that (a layer against an edge), from the side that has room — whichever lets it
/// reach length `want` (else the one that comes nearest).
fn other_axis(a0: f64, l0: f64, want: f64, c: f64) -> Axis {
    let reach = |(side, centred): Axis| {
        let (lo, hi) = resize_bounds(a0, l0, side, centred, c);
        if want < lo {
            lo - want
        } else if want > hi {
            want - hi
        } else {
            0.0
        }
    };
    let mut best = (1, true);
    for a in [(1, false), (-1, false)] {
        if reach(a) < reach(best) {
            best = a;
        }
    }
    best
}

/// `r` resized by dragging `handle` by (`dx`, `dy`) canvas px. The proportion is kept from every handle unless `free`
/// (Shift): a corner follows the side that changed more; an edge sets the scale, and the other axis follows it around
/// its middle. Free, a corner changes both sides as dragged and an edge one side only. `centred` (Alt) grows both
/// sides of the dragged axis around the centre; the opposite side stays put otherwise. Whatever the drag, the layer
/// never turns over (a side never passes the one that stays), is never smaller than [`MIN_SIDE`], and the sides it
/// moves stay on the `canvas`: what comes back is always a place the engine takes.
pub fn resize_rect(r: Place, handle: Handle, dx: f64, dy: f64, free: bool, centred: bool, canvas: (u32, u32)) -> Place {
    let (sx, sy) = handle.sides();
    let (x0, y0, w0, h0) = (f64::from(r.x), f64::from(r.y), f64::from(r.width).max(1.0), f64::from(r.height).max(1.0));
    let (cw, ch) = (f64::from(canvas.0), f64::from(canvas.1));
    let k = if centred { 2.0 } else { 1.0 };
    let w = if sx == 0 { w0 } else { w0 + f64::from(sx) * dx * k };
    let h = if sy == 0 { h0 } else { h0 + f64::from(sy) * dy * k };
    // the scale the drag asks for, when the proportion is kept: a corner's side that changed more, an edge's own
    let s = match (sx, sy) {
        (0, _) => h / h0,
        (_, 0) => w / w0,
        _ if (w / w0 - 1.0).abs() >= (h / h0 - 1.0).abs() => w / w0,
        _ => h / h0,
    };
    // (the other axis of an edge is placed for the scale the dragged axis can take)
    let along = |a0: f64, l0: f64, side: i8, c: f64| {
        let (lo, hi) = resize_bounds(a0, l0, side, centred, c);
        s.clamp(lo / l0, hi / l0)
    };
    let (ax, ay): (Axis, Axis) = match (free, sx, sy) {
        (false, 0, _) => (other_axis(x0, w0, w0 * along(y0, h0, sy, ch), cw), (sy, centred)),
        (false, _, 0) => ((sx, centred), other_axis(y0, h0, h0 * along(x0, w0, sx, cw), ch)),
        _ => ((sx, centred), (sy, centred)),
    };
    let (wlo, whi) = resize_bounds(x0, w0, ax.0, ax.1, cw);
    let (hlo, hhi) = resize_bounds(y0, h0, ay.0, ay.1, ch);
    let (w, h) = if free {
        (w, h)
    } else {
        // the proportion kept, as far as both sides may go
        let (lo, hi) = ((wlo / w0).max(hlo / h0), (whi / w0).min(hhi / h0));
        let s = s.clamp(lo.min(hi), hi);
        (w0 * s, h0 * s)
    };
    let (w, h) = (w.clamp(wlo, whi), h.clamp(hlo, hhi));
    // where it starts: the side that stays put stays exactly there
    let place = |a0: f64, l0: f64, l: f64, (side, centred): Axis| -> (i32, u32) {
        let l = l.round();
        if side == 0 {
            (a0 as i32, l0 as u32)
        } else if centred {
            let a = (a0 + (l0 - l) / 2.0).round();
            (a as i32, l as u32)
        } else if side < 0 {
            let r0 = a0 + l0;
            ((r0 - l) as i32, l as u32)
        } else {
            (a0 as i32, l as u32)
        }
    };
    let (x, width) = place(x0, w0, w, ax);
    let (y, height) = place(y0, h0, h, ay);
    Place { x, y, width, height }
}

/// A place of format `f`'s canvas as a box on the stage: (x, y, width, height), stage px.
fn stage_rect(r: Place, f: Format) -> (f64, f64, f64, f64) {
    let (ox, oy, _, _, _) = fit_box(STAGE.0, STAGE.1, f);
    let (sx, sy) = stage_scale(f);
    (ox + f64::from(r.x) / sx, oy + f64::from(r.y) / sy, f64::from(r.width) / sx, f64::from(r.height) / sy)
}

/// The format panel `slot` shows while the stage edits `edited`: the first panel 9:16, the second 1:1, and the one of
/// the edited format shows 16:9 instead (every format is always on screen once).
pub fn side_format(edited: Format, slot: usize) -> Format {
    match (slot, edited) {
        (0, Format::Vertical) | (1, Format::Square) => Format::Landscape,
        (0, _) => Format::Vertical,
        _ => Format::Square,
    }
}

/// A format's title, as the design writes it over its screen.
fn format_title(f: Format) -> &'static str {
    match f {
        Format::Landscape => tr("16:9 · Program"),
        Format::Vertical => tr("9:16 · Vertical (Shorts, Reels)"),
        Format::Square => tr("1:1 · Square (feed)"),
    }
}

/// A number as the design writes it ("1.484").
pub fn grouped(v: i64) -> String {
    let digits = v.unsigned_abs().to_string();
    let mut out = String::new();
    for (i, c) in digits.chars().enumerate() {
        if i > 0 && (digits.len() - i).is_multiple_of(3) {
            out.push('.');
        }
        out.push(c);
    }
    if v < 0 {
        format!("−{out}")
    } else {
        out
    }
}

/// The number in a field's text, as the design writes it and as people type it: "1.484 px" (dots group thousands),
/// "−12°", "24", "1,5" (a decimal comma; a dot not followed by groups of three digits is a decimal point too: "1.5"),
/// with its unit or without. None when it is anything else ("1e3", "1,5,2", "12a"): nothing typed is ever dropped to
/// make a number of it (the field then keeps its value and says why).
fn parse_number(t: &str) -> Option<f64> {
    let mut s = t.trim();
    for unit in ["px", "°", "%"] {
        if let Some(r) = s.strip_suffix(unit) {
            s = r.trim_end();
            break;
        }
    }
    let (neg, body) = match s.chars().next() {
        Some(c @ ('-' | '−' | '+')) => (c != '+', s[c.len_utf8()..].trim_start()),
        _ => (false, s),
    };
    // the decimals: after a comma, or after the one dot that does not group thousands
    let (int, frac) = match body.split_once(',') {
        Some((i, f)) => (i, Some(f)),
        None => match body.split_once('.') {
            Some((i, f)) if !f.split('.').all(|g| g.len() == 3) && !f.contains('.') => (i, Some(f)),
            _ => (body, None),
        },
    };
    let groups: Vec<&str> = int.split('.').collect();
    let digits = |g: &str| !g.is_empty() && g.bytes().all(|b| b.is_ascii_digit());
    if !groups.iter().all(|g| digits(g)) || (groups.len() > 1 && (groups[0].len() > 3 || groups[1..].iter().any(|g| g.len() != 3))) {
        return None;
    }
    let mut v: f64 = groups.concat().parse().ok()?;
    if let Some(f) = frac {
        if !digits(f) {
            return None;
        }
        v += format!("0.{f}").parse::<f64>().ok()?;
    }
    Some(if neg { -v } else { v })
}

/// Text from another app (a window's title), made safe to show.
fn safe(t: &str) -> String {
    cast_core::text::escape_unsafe(t)
}

/// Draws a scene's shown layers in a `width` × `height` box (the canvas scaled): each a tinted box (turned with its
/// rotation, cut as its mask), the picked one outlined; with `text`, each with its name (stacked where two would
/// meet). Used by the Studio's thumbnails and its Prévia.
pub fn draw_layers(cr: &gtk::cairo::Context, width: f64, height: f64, layers: &[SceneLayer], picked: Option<usize>, text: Option<&gdk::RGBA>) {
    draw_boxes(cr, width, height, layers, picked.as_slice(), text.map(|t| (t, Named::All)), true, Format::Landscape);
}

/// Which layers' names a drawing of layers writes.
#[derive(Clone, Copy)]
enum Named<'a> {
    /// Every shown layer's (the Studio's Prévia: no layer picked there).
    All,
    /// These layers' only (the editor's stage: the picked ones and the one under the pointer, as the design shows
    /// no names over the canvas).
    Only(&'a [usize]),
}

/// The height of a layer's name on a drawing of layers (its line and the gap to the next), px.
const NAME_LINE: f64 = 16.0;

/// Where the names of `boxes` (each a layer's box on the drawing: x, y, width, height) go: each in its box's top-left
/// corner, moved down a line at a time while it would meet a name already placed (two full-canvas layers wrote theirs
/// over each other), and never below its box. `widths` are the names' widths; the result is each name's baseline.
fn name_spots<const N: usize>(boxes: &[(f64, f64, f64, f64)], widths: &[f64]) -> [Option<(f64, f64)>; N] {
    let mut out = [None; N];
    let mut placed: [(f64, f64, f64); N] = [(0.0, 0.0, 0.0); N];
    let mut n = 0;
    for (k, (&(x, y, w, h), &tw)) in boxes.iter().zip(widths).enumerate().take(N) {
        let left = x + 8.0;
        let mut top = y + 4.0;
        while placed[..n].iter().any(|&(px, py, pw)| (top - py).abs() < NAME_LINE && left < px + pw && px < left + tw) {
            top += NAME_LINE;
        }
        // a box too short for its name lower down: not written (its box still shows)
        if top + NAME_LINE > y + h.max(NAME_LINE) || w < 24.0 {
            continue;
        }
        placed[n] = (left, top, tw);
        n += 1;
        out[k] = Some((left, top + 13.0));
    }
    out
}

/// As `draw_layers`, each layer where format `format` puts it (the box is that format's canvas scaled); without
/// `tint`, only the outlines (over the live picture). Names are written (with `text`, as `Named` says) over the boxes,
/// level, each where [`name_spots`] puts it.
#[allow(clippy::too_many_arguments)]
fn draw_boxes(
    cr: &gtk::cairo::Context,
    width: f64,
    height: f64,
    layers: &[SceneLayer],
    picked: &[usize],
    text: Option<(&gdk::RGBA, Named<'_>)>,
    tint: bool,
    format: Format,
) {
    let canvas = canvas_of(format);
    let (sw, sh) = (width / f64::from(canvas.0), height / f64::from(canvas.1));
    let palette = [(0.557, 0.824, 0.765), (0.647, 0.631, 0.886), (0.898, 0.788, 0.549), (0.878, 0.424, 0.459)];
    cr.save().ok();
    cr.rectangle(0.0, 0.0, width, height);
    cr.clip();
    let line = if text.is_some() { 1.0 } else { 0.75 };
    for (i, l) in layers.iter().enumerate().filter(|(_, l)| l.visible) {
        let (r, g, b) = palette[i % palette.len()];
        let place = l.place_in(format);
        let (w, h) = (f64::from(place.width) * sw, f64::from(place.height) * sh);
        cr.save().ok();
        cr.translate(f64::from(place.x) * sw + w / 2.0, f64::from(place.y) * sh + h / 2.0);
        cr.rotate(f64::from(l.rotation).to_radians());
        if tint {
            outline(cr, -w / 2.0, -h / 2.0, w, h, l.mask, sw);
            cr.set_source_rgba(r, g, b, 0.18 + 0.2 * f64::from(l.opacity));
            let _ = cr.fill();
        }
        let on = picked.contains(&i);
        cr.set_source_rgba(r, g, b, if on { 1.0 } else { 0.7 });
        cr.set_line_width(if on { 2.0 } else { line });
        outline(cr, -w / 2.0 + line / 2.0, -h / 2.0 + line / 2.0, w - line, h - line, l.mask, sw);
        let _ = cr.stroke();
        cr.restore().ok();
    }
    if let Some((t, named)) = text.filter(|_| tint) {
        // the names, level and stacked, in the layers' order (bottom first)
        const MAX: usize = crate::scenes::MAX_LAYERS;
        cr.set_font_size(12.0);
        let mut boxes = [(0.0, 0.0, 0.0, 0.0); MAX];
        let mut widths = [0.0; MAX];
        let mut which = [0usize; MAX];
        let mut n = 0;
        for (i, l) in layers
            .iter()
            .enumerate()
            .filter(|(i, l)| l.visible && matches!(named, Named::All) || matches!(named, Named::Only(o) if o.contains(i) && l.visible))
        {
            if n == MAX {
                break;
            }
            let p = l.place_in(format);
            boxes[n] = (f64::from(p.x) * sw, f64::from(p.y) * sh, f64::from(p.width) * sw, f64::from(p.height) * sh);
            widths[n] = cr.text_extents(&l.title()).map_or(80.0, |e| e.x_advance());
            which[n] = i;
            n += 1;
        }
        let spots = name_spots::<MAX>(&boxes[..n], &widths[..n]);
        cr.set_source_rgba(f64::from(t.red()), f64::from(t.green()), f64::from(t.blue()), 0.9);
        for (k, spot) in spots.iter().enumerate().take(n) {
            if let Some((x, y)) = spot {
                cr.move_to(x.max(4.0), y.max(13.0));
                let _ = cr.show_text(&layers[which[k]].title());
            }
        }
    }
    cr.restore().ok();
}

/// The path of a layer's box as its mask cuts it (rounded corners, an ellipse; a fade is drawn square).
fn outline(cr: &gtk::cairo::Context, x: f64, y: f64, w: f64, h: f64, mask: Mask, scale: f64) {
    match mask {
        Mask::Ellipse { .. } => {
            cr.save().ok();
            cr.translate(x + w / 2.0, y + h / 2.0);
            cr.scale(w.max(1.0) / 2.0, h.max(1.0) / 2.0);
            cr.new_sub_path();
            cr.arc(0.0, 0.0, 1.0, 0.0, std::f64::consts::TAU);
            cr.restore().ok();
        }
        Mask::Rect { radius, .. } if radius > 0 => {
            let r = (f64::from(radius) * scale).min(w / 2.0).min(h / 2.0);
            let pi = std::f64::consts::PI;
            cr.new_sub_path();
            cr.arc(x + w - r, y + r, r, -pi / 2.0, 0.0);
            cr.arc(x + w - r, y + h - r, r, 0.0, pi / 2.0);
            cr.arc(x + r, y + h - r, r, pi / 2.0, pi);
            cr.arc(x + r, y + r, r, pi, 1.5 * pi);
            cr.close_path();
        }
        _ => cr.rectangle(x, y, w, h),
    }
}

/// What the layers column shows: each layer's name, whether it shows and its group; each group's name, eye and
/// whether it is folded; and whether they may change.
type RowsKey = (Vec<(String, bool, Option<u32>)>, Vec<(u32, String, bool, bool)>, bool);
/// What an action of the page runs.
type OnAction = Box<dyn Fn(Option<&glib::Variant>)>;
/// What the header's format switch runs (set once the editor exists).
type OnFormat = Rc<RefCell<Option<Rc<dyn Fn(Format)>>>>;
/// What a drag on the stage holds: the layer and its place when it began, or the group, its box and its layers'
/// places when it began; the handle (None: moving).
#[derive(Clone, Debug)]
enum DragStart {
    Layer(usize, Place, Option<Handle>),
    Group(u32, Place, Vec<(usize, Place)>, Option<Handle>),
}

/// The editor's state, shared by its widgets and the app.
pub struct Editor {
    scenes: Rc<RefCell<Scenes>>,
    saver: Rc<crate::scenes::Saver>,
    profile: Cell<Profile>,
    sources: RefCell<SourceList>,
    editable: Cell<bool>,
    /// The scene and the layer edited, and the format the stage edits.
    scene: Cell<usize>,
    layer: Cell<Option<usize>>,
    format: Cell<Format>,
    /// The group picked instead of a layer (its layers move, scale, hide and reorder as one), and the layers picked
    /// besides `layer` (Ctrl+click: what "Group" groups).
    group: Cell<Option<u32>>,
    more: RefCell<Vec<usize>>,
    /// The background blur's time per mask of each source blurred now, as the engine says it (its source, ms).
    blur_ms: RefCell<Vec<(serde_json::Value, f64)>>,
    /// Called after each change (the app redraws the Studio's scenes).
    changed: RefCell<Option<Rc<dyn Fn()>>>,
    /// Set while the widgets are filled from the state (their signals are not the person's).
    filling: Cell<bool>,
    /// A refresh asked for after a change (done once the signal that changed it is over).
    refresh_pending: Cell<bool>,
    /// What the layers column shows (rebuilt only when it changes: a click must not destroy its own row).
    rows_key: RefCell<Option<RowsKey>>,
    /// The collections as they were before each change (Desfazer).
    undo: RefCell<Vec<(Profile, Collection)>>,
    /// The collections undone, the last first out (Refazer); a new change drops this profile's.
    redo: RefCell<Vec<(Profile, Collection)>>,
    /// The last change's gesture (a slider, a field's steps, the arrows), on which layer, and when: the changes of one
    /// gesture are one undo step.
    gesture: Cell<Option<GestureStep>>,
    snap: Cell<bool>,
    /// While dragging on the stage: the guides caught.
    guides: RefCell<Vec<Guide>>,
    /// The scene's live preview is on the stage.
    live: Cell<bool>,
    /// The layer under the pointer on the stage (its name is written).
    hovered: Cell<Option<usize>>,
    /// The app's "show the preview".
    preview_asked: RefCell<Option<Rc<dyn Fn()>>>,
    /// The layer the inspector's fields show (profile, scene, layer): another one rewrites every field.
    shown: Cell<Option<(Profile, usize, Target)>>,
    /// The fields are rewritten at the next refresh whatever they show (the collection was replaced: an undo).
    force_fields: Cell<bool>,
    /// The app gave its context once (the first one shows the scene on the air).
    has_context: Cell<bool>,
    w: Widgets,
}

struct Widgets {
    title: gtk::Label,
    subtitle: gtk::Label,
    scene_menu: gtk::MenuButton,
    undo: gtk::Button,
    redo: gtk::Button,
    layers: gtk::Box,
    add_menu: gtk::MenuButton,
    /// Under the layers: how to reorder them, or why no layer can be added (a recording runs, the scene is full).
    layers_note: gtk::Label,
    stage: gtk::DrawingArea,
    picture: gtk::Picture,
    preview_btn: gtk::Button,
    /// Why the scene's preview could not start (over the stage; hidden when there is nothing to say).
    problem: gtk::Label,
    /// The header's formats (16:9, 9:16, 1:1: which one the stage edits), the stage's title and its scale.
    formats: Vec<gtk::ToggleButton>,
    stage_title: gtk::Label,
    zoom: gtk::Label,
    /// The two panels beside the stage, each showing another format (see [`side_format`]): title, boxes, live picture.
    side_titles: [gtk::Label; 2],
    side_areas: [gtk::DrawingArea; 2],
    side_pictures: [gtk::Picture; 2],
    inspector: gtk::Box,
    /// The inspector's sections (Transform, Crop, Mask, Filters): a group has only the first.
    sections: [gtk::Box; 4],
    name: gtk::Label,
    details: gtk::Label,
    /// A window's layer: shown only while the window has the focus (offered where the compositor says which has it),
    /// and why it is not offered where it does not.
    focus_only: gtk::CheckButton,
    focus_note: gtk::Label,
    fields: [NumField; 4],
    rotation: NumField,
    anchor: gtk::DropDown,
    trim: [NumField; 4],
    masks: Vec<gtk::ToggleButton>,
    feather: gtk::Scale,
    filters: gtk::Box,
    add_filter: gtk::MenuButton,
}

impl Editor {
    fn with<T>(&self, f: impl FnOnce(&mut Collection) -> T) -> T {
        let mut s = self.scenes.borrow_mut();
        let c = s.collection(self.profile.get(), || None);
        f(c)
    }

    /// The layers of the scene shown.
    fn layers(&self) -> Vec<SceneLayer> {
        let si = self.scene.get();
        // as drawn: 9:16 and 1:1 in their automatic arrangement where nobody laid them out
        self.with(|c| c.scenes.get(si).map(|s| s.arranged().layers).unwrap_or_default())
    }

    /// The name of the scene the Add source dialog adds a layer to (the one on the air), and whether one may be added now
    /// (it has room, and it can be edited).
    pub(crate) fn scene_for_more(&self) -> (String, bool) {
        let (si, _) = self.scene_on_air();
        let editable = self.editable.get();
        self.with(|c| c.scenes.get(si).map(|s| (s.name.clone(), editable && s.layers.len() < MAX_LAYERS)).unwrap_or_default())
    }

    /// The scene shown, as drawn and recorded (9:16 and 1:1 in their automatic arrangement where nobody laid them
    /// out: [`SceneDef::arranged`]).
    fn scene_def(&self) -> SceneDef {
        let si = self.scene.get();
        self.with(|c| c.scenes.get(si).map(SceneDef::arranged).unwrap_or_default())
    }

    /// Changes the scene shown with `f` (true: it changed) as a step of `gesture` (see [`Editor::change_in`]); its groups
    /// kept right.
    fn edit_scene_in(self: &Rc<Self>, gesture: Option<Gesture>, f: impl FnOnce(&mut SceneDef) -> bool) {
        let si = self.scene.get();
        self.change_in(gesture, |c| {
            let Some(s) = c.scenes.get_mut(si) else { return false };
            let changed = f(s);
            crate::groups::normalize(s);
            changed
        });
    }

    /// Places the picked group's layers in the format the stage edits so their box becomes `to` (moved and scaled
    /// with it), as a step of `gesture`.
    fn edit_group_box(self: &Rc<Self>, gesture: Option<Gesture>, to: impl FnOnce(Place) -> Place) {
        let (Some(g), f) = (self.group.get(), self.format.get()) else { return };
        self.edit_scene_in(gesture, |s| {
            let Some(from) = crate::groups::bounds(s, g, f) else { return false };
            let to = to(from);
            if to == from {
                return false;
            }
            let start: Vec<(usize, Place)> = crate::groups::members(s, g).into_iter().map(|i| (i, s.layers[i].place_in(f))).collect();
            let before: Vec<Place> = start.iter().map(|(_, r)| *r).collect();
            crate::groups::place_members(s, f, &start, from, to);
            start.iter().map(|(i, _)| s.layers[*i].place_in(f)).collect::<Vec<_>>() != before
        });
    }

    /// The picked group's layers moved together by (`dx`, `dy`) px in the format the stage edits (the arrows), as far as
    /// each stays on the canvas.
    fn nudge_group(self: &Rc<Self>, dx: f64, dy: f64) {
        let (Some(g), f) = (self.group.get(), self.format.get()) else { return };
        self.edit_scene_in(Some(Gesture::Nudge), |s| {
            let start: Vec<(usize, Place)> = crate::groups::members(s, g).into_iter().map(|i| (i, s.layers[i].place_in(f))).collect();
            let (dx, dy) = crate::groups::clamp_shift(&start, f, dx, dy);
            let Some(from) = crate::groups::bounds(s, g, f).filter(|_| dx != 0.0 || dy != 0.0) else { return false };
            let to = Place { x: (f64::from(from.x) + dx).round() as i32, y: (f64::from(from.y) + dy).round() as i32, ..from };
            crate::groups::place_members(s, f, &start, from, to);
            true
        });
    }

    /// The captions layer's style: the dark band or an outline, and the text's size.
    fn caption_style(self: &Rc<Self>, style: CaptionStyle, size: u32) -> gtk::Popover {
        let pop = gtk::Popover::new();
        let b = vbox(8);
        b.set_margin_top(8);
        b.set_margin_bottom(8);
        b.set_margin_start(8);
        b.set_margin_end(8);
        b.set_size_request(240, -1);
        let names: Vec<&str> = CaptionStyle::ALL.iter().map(|s| tr(s.title())).collect();
        let me = self.clone();
        let (seg, btns) = crate::ui::widgets::segmented(&names, move |i| {
            let Some(&st) = CaptionStyle::ALL.get(i) else { return };
            me.edit_layer(|l| {
                if let SceneSource::Captions { style, .. } = &mut l.source {
                    *style = st;
                }
            });
            // the Captions page shows it as the style picked
            crate::caption_layer::show_style(st);
        });
        if let Some(k) = CaptionStyle::ALL.iter().position(|s| *s == style) {
            btns[k].set_active(true);
        }
        b.append(&seg);
        b.append(&label(tr("Text size (px on the canvas)"), &["t11", "muted"]));
        let range = crate::scenes::CAPTION_SIZES;
        let sc = gtk::Scale::with_range(gtk::Orientation::Horizontal, f64::from(*range.start()), f64::from(*range.end()), 1.0);
        sc.set_value(f64::from(size));
        sc.set_draw_value(true);
        let me = self.clone();
        sc.connect_value_changed(move |sc| {
            let v = sc.value().round() as u32;
            me.edit_layer_in(Some(Gesture::CaptionSize), |l| {
                if let SceneSource::Captions { size, .. } = &mut l.source {
                    *size = v;
                }
            });
        });
        b.append(&sc);
        let note = wrap(
            tr("At most two lines in the layer's place in each format (at its top with “At the top”); what was said last stays."),
            &["t11", "muted"],
        );
        b.append(&note);
        pop.set_child(Some(&b));
        pop
    }

    /// The layers picked: the one the inspector shows and the others Ctrl+click added (none when a group is picked).
    fn picked(&self) -> Vec<usize> {
        let mut v: Vec<usize> = self.layer.get().into_iter().chain(self.more.borrow().iter().copied()).collect();
        v.sort_unstable();
        v.dedup();
        v
    }

    /// Picks group `g` (its layers move as one).
    fn pick_group(self: &Rc<Self>, g: Option<u32>) {
        self.flush_fields();
        self.layer.set(None);
        self.more.borrow_mut().clear();
        self.group.set(g);
        self.refresh();
    }

    /// Ctrl+click on layer `i`: added to the layers picked, or taken out of them.
    fn toggle_pick(self: &Rc<Self>, i: usize) {
        self.flush_fields();
        self.group.set(None);
        let mut picked = self.picked();
        match picked.iter().position(|j| *j == i) {
            Some(k) => {
                picked.remove(k);
            }
            None => picked.push(i),
        }
        self.layer.set(picked.last().copied());
        *self.more.borrow_mut() = picked[..picked.len().saturating_sub(1)].to_vec();
        self.refresh();
    }

    /// Whether a layer of the scene shown blurs its background (the app asks the preview how long a mask takes).
    pub fn blurs(&self) -> bool {
        self.layers().iter().any(|l| l.background_blur.is_some_and(|b| b.on))
    }

    /// The background blur's time per mask of each source blurred now (`background_blur` of `record.status` or
    /// `preview.status`): the filter's card says it.
    pub fn set_blur_times(self: &Rc<Self>, v: &serde_json::Value) {
        let now: Vec<(serde_json::Value, f64)> = v
            .as_array()
            .map(|a| {
                a.iter()
                    .filter(|b| b["masks"].as_u64().unwrap_or(0) > 0)
                    .filter_map(|b| Some((b["source"].clone(), b["mask_ms"].as_f64().filter(|m| m.is_finite() && *m > 0.0)?)))
                    .collect()
            })
            .unwrap_or_default();
        let changed = {
            let mut held = self.blur_ms.borrow_mut();
            let round = |v: &[(serde_json::Value, f64)]| v.iter().map(|(s, m)| (s.clone(), m.round() as i64)).collect::<Vec<_>>();
            let changed = round(&held) != round(&now);
            *held = now;
            changed
        };
        if changed && !self.filling.get() {
            let l = self.layer.get().and_then(|i| self.layers().get(i).cloned());
            self.fill_filters(l.as_ref(), self.editable.get());
        }
    }

    /// The background blur's time per mask of `l`'s source, when the engine said it.
    fn blur_ms_of(&self, l: &SceneLayer) -> Option<f64> {
        if !l.source.is_video() {
            return None;
        }
        let source = crate::scenes::resolve_source(&l.source, &self.sources.borrow())?;
        self.blur_ms.borrow().iter().find(|(s, _)| *s == source).map(|(_, ms)| *ms)
    }

    /// Changes the collection with `f` (true: it changed), kept as an undo step, saved, shown.
    fn change(self: &Rc<Self>, f: impl FnOnce(&mut Collection) -> bool) {
        self.change_in(None, f);
    }

    /// As [`Editor::change`], as a step of `gesture`: the steps of one gesture on the same layer, each within
    /// [`GESTURE_GAP`] of the one before, are one undo step (the state before its first step).
    fn change_in(self: &Rc<Self>, gesture: Option<Gesture>, f: impl FnOnce(&mut Collection) -> bool) {
        if self.filling.get() || !self.editable.get() {
            return;
        }
        let before = self.with(|c| c.clone());
        // a change in 9:16 or 1:1 starts from what is shown there: the automatic arrangement is written first (the
        // first move of one layer never sends the others back to the 16:9 canvas fitted)
        let (si, format) = (self.scene.get(), self.format.get());
        let changed = self.with(|c| {
            if let Some(s) = c.scenes.get_mut(si) {
                s.arrange(format, false);
            }
            f(c)
        });
        if !changed {
            // nothing changed: nothing written either (the arrangement shown is the same computed or written)
            self.with(|c| *c = before.clone());
            return;
        }
        let now = std::time::Instant::now();
        let step = gesture.map(|g| (g, self.profile.get(), self.scene.get(), (self.layer.get(), self.group.get()), self.format.get(), now));
        let p = self.profile.get();
        self.safe_scene_follows(&before);
        if !continues(self.gesture.replace(step), step) {
            self.push_undo(before);
        }
        // a new change: what was undone cannot be redone any more
        self.redo.borrow_mut().retain(|(q, _)| *q != p);
        self.keep();
    }

    fn push_undo(&self, before: Collection) {
        let mut u = self.undo.borrow_mut();
        u.push((self.profile.get(), before));
        if u.len() > UNDO_MAX {
            u.remove(0);
        }
    }

    /// Saves (a moment after the last change), then (once the current signal is over) shows it and tells the app.
    fn keep(self: &Rc<Self>) {
        self.saver.soon();
        // what the preview said of the scene before is stale now (asked again, it says it again if it still holds)
        self.set_problem(None);
        self.w.stage.queue_draw();
        if self.refresh_pending.replace(true) {
            return;
        }
        let me = self.clone();
        glib::idle_add_local_once(move || {
            me.refresh_pending.set(false);
            me.refresh();
            let cb = me.changed.borrow().clone();
            if let Some(cb) = cb {
                cb();
            }
        });
    }

    /// Back to the collection before the last change of this profile's (it can be redone).
    fn undo(self: &Rc<Self>) {
        self.step_back(true);
    }

    /// The last change undone, done again (Ctrl+Shift+Z, Ctrl+Y).
    fn redo(self: &Rc<Self>) {
        self.step_back(false);
    }

    /// Undoes (`undo`) or redoes the last step of this profile's: the collection now goes to the other list.
    fn step_back(self: &Rc<Self>, undo: bool) {
        if !self.editable.get() {
            return;
        }
        let p = self.profile.get();
        let (from, to) = if undo { (&self.undo, &self.redo) } else { (&self.redo, &self.undo) };
        let last = {
            let mut u = from.borrow_mut();
            let i = u.iter().rposition(|(q, _)| *q == p);
            i.map(|i| u.remove(i).1)
        };
        if let Some(c) = last {
            let now = self.with(|now| std::mem::replace(now, c));
            self.safe_scene_follows(&now);
            let mut t = to.borrow_mut();
            t.push((p, now));
            if t.len() > UNDO_MAX {
                t.remove(0);
            }
            drop(t);
            self.force_fields.set(true);
            self.gesture.set(None);
            self.keep();
        }
    }

    /// What the person typed in a field and did not keep yet is kept on the layer it was typed for (called before the
    /// inspector shows another layer).
    fn flush_fields(&self) {
        let w = &self.w;
        for f in w.fields.iter().chain([&w.rotation]).chain(w.trim.iter()) {
            f.flush();
        }
    }

    /// Changes the picked layer.
    fn edit_layer(self: &Rc<Self>, f: impl FnOnce(&mut SceneLayer)) {
        self.edit_layer_in(None, f);
    }

    /// Changes the picked layer as a step of `gesture` (see [`Editor::change_in`]).
    fn edit_layer_in(self: &Rc<Self>, gesture: Option<Gesture>, f: impl FnOnce(&mut SceneLayer)) {
        let (si, Some(li)) = (self.scene.get(), self.layer.get()) else { return };
        self.change_in(gesture, |c| {
            let Some(l) = c.scenes.get_mut(si).and_then(|s| s.layers.get_mut(li)) else { return false };
            let before = l.clone();
            f(l);
            crate::scenes::sanitize(l);
            *l != before
        });
    }

    /// The style of the first captions layer of this profile's scenes (None: no scene has one).
    pub fn first_caption_style(&self) -> Option<CaptionStyle> {
        self.with(|c| {
            c.scenes.iter().flat_map(|s| &s.layers).find_map(|l| match l.source {
                SceneSource::Captions { style, .. } => Some(style),
                _ => None,
            })
        })
    }

    /// The app's context: the profile (its collection), the sources on offer, and whether scenes may change now.
    pub fn set_context(self: &Rc<Self>, profile: Profile, sources: &SourceList, editable: bool) {
        if self.profile.get() == profile && *self.sources.borrow() == *sources && self.editable.get() == editable && self.has_context.get() {
            return;
        }
        if self.profile.get() != profile || !self.has_context.replace(true) {
            self.flush_fields();
            self.scene.set(self.scenes.borrow_mut().collection(profile, || None).selected);
            self.layer.set(None);
            self.group.set(None);
            self.more.borrow_mut().clear();
        }
        self.profile.set(profile);
        *self.sources.borrow_mut() = sources.clone();
        self.editable.set(editable);
        self.refresh();
    }

    pub fn on_change(&self, f: impl Fn() + 'static) {
        *self.changed.borrow_mut() = Some(Rc::new(f));
    }

    /// Tells the app (what the preview shows may have changed).
    fn notify(&self) {
        let cb = self.changed.borrow().clone();
        if let Some(cb) = cb {
            cb();
        }
    }

    /// `f` runs when the person asks for the live preview on the stage.
    pub fn on_preview(&self, f: impl Fn() + 'static) {
        *self.preview_asked.borrow_mut() = Some(Rc::new(f));
    }

    /// The scene's live picture in each format (by [`Format::index`]; None: none now): the stage shows its format's,
    /// each panel its own, under the boxes.
    pub fn set_pictures(&self, parts: &[Option<gdk::Texture>; 3]) {
        let f = self.format.get();
        let live = parts[f.index()].is_some();
        self.w.picture.set_paintable(parts[f.index()].as_ref());
        for (slot, p) in self.w.side_pictures.iter().enumerate() {
            p.set_paintable(parts[side_format(f, slot).index()].as_ref());
        }
        if self.live.replace(live) != live {
            self.w.preview_btn.set_visible(!live && self.editable.get() && !self.layers().is_empty());
            self.w.stage.queue_draw();
            for a in &self.w.side_areas {
                a.queue_draw();
            }
        }
    }

    /// The stage edits format `f` now (the panels show the other two).
    fn set_format(self: &Rc<Self>, f: Format) {
        if self.format.replace(f) == f {
            return;
        }
        self.flush_fields();
        self.guides.borrow_mut().clear();
        self.force_fields.set(true);
        // what each picture shows changed: the next frame of the preview fills them again (16:9 fills the stage, the
        // others stand in its middle in proportion)
        self.w.picture.set_content_fit(if f == Format::Landscape { gtk::ContentFit::Fill } else { gtk::ContentFit::Contain });
        self.w.picture.set_paintable(gdk::Paintable::NONE);
        for p in &self.w.side_pictures {
            p.set_paintable(gdk::Paintable::NONE);
        }
        self.refresh();
    }

    /// Why the scene's preview could not start, over the stage (None: nothing to say). The Studio's banner is not on
    /// this page, so without it "Show the preview" would seem to do nothing.
    pub fn set_problem(&self, why: Option<&str>) {
        self.w.problem.set_label(why.unwrap_or(""));
        self.w.problem.set_visible(why.is_some());
    }

    /// Whether the stage is on screen (the app keeps the preview's frames coming while it is).
    pub fn is_watching(&self) -> bool {
        self.w.stage.is_mapped()
    }

    /// The scene shown.
    pub fn scene_index(&self) -> usize {
        self.scene.get()
    }

    /// Shows the scene `i` of the collection (the Studio's scenes open theirs).
    pub fn show_scene(self: &Rc<Self>, i: usize) {
        if self.scene.get() != i {
            self.flush_fields();
            self.scene.set(i);
            self.layer.set(None);
            self.group.set(None);
            self.more.borrow_mut().clear();
            self.refresh();
            self.notify();
        } else {
            self.refresh();
        }
    }

    /// Picks the layer `i` (None: none).
    fn pick(self: &Rc<Self>, i: Option<usize>) {
        if self.layer.get() != i || self.group.get().is_some() {
            self.flush_fields();
        }
        self.layer.set(i);
        self.group.set(None);
        self.more.borrow_mut().clear();
        self.refresh();
    }

    /// The topmost shown layer under a stage point.
    fn layer_at(&self, x: f64, y: f64) -> Option<usize> {
        let f = self.format.get();
        let (cx, cy) = stage_to_canvas_in(f, x, y);
        let s = self.scene_def();
        s.layers.iter().enumerate().rev().find(|(i, l)| s.shows(*i) && hits(l, f, cx, cy)).map(|(i, _)| i)
    }

    /// The picked layer's handle under a stage point (the picked group's box's).
    fn handle_at(&self, x: f64, y: f64) -> Option<Handle> {
        let f = self.format.get();
        let s = self.scene_def();
        let b = match (self.group.get(), self.layer.get()) {
            (Some(g), _) => {
                if !s.group(g).is_some_and(|g| g.visible) {
                    return None;
                }
                stage_rect(crate::groups::bounds(&s, g, f)?, f)
            }
            (None, Some(i)) => {
                let l = s.layers.get(i)?;
                if l.rotation != 0.0 || !s.shows(i) {
                    return None;
                }
                stage_rect(l.place_in(f), f)
            }
            _ => return None,
        };
        Handle::ALL.into_iter().find(|h| {
            let (hx, hy) = h.at(b);
            (x - hx).abs() <= 7.0 && (y - hy).abs() <= 7.0
        })
    }

    /// Fills every widget from the state.
    pub fn refresh(self: &Rc<Self>) {
        self.filling.set(true);
        let (names, scene) = self.with(|c| {
            let n = c.scenes.len();
            (
                c.scenes.iter().map(|s| s.name.clone()).collect::<Vec<_>>(),
                c.scenes.get(self.scene.get().min(n.saturating_sub(1))).map(SceneDef::arranged),
            )
        });
        let si = self.scene.get().min(names.len().saturating_sub(1));
        self.scene.set(si);
        let w = &self.w;
        let editable = self.editable.get();
        let name = scene.as_ref().map(|s| s.name.clone()).unwrap_or_default();
        w.title.set_label(&trf("Scene editor · {name}", &[("name", name)]));
        let recorded: Vec<Format> = self.with(|c| Format::ALL.into_iter().filter(|f| c.records(*f)).collect());
        w.subtitle.set_label(&if !editable {
            tr("While recording, the scenes are the ones the recording started with: change them after it.").to_string()
        } else if recorded.len() > 1 {
            trf("{n} screens at the same time · the same scene fitted to each format", &[("n", recorded.len().to_string())])
        } else {
            tr("What the scene shows and where · it records in 16:9").to_string()
        });
        // the format the stage edits, and what each screen shows (and whether a recording makes it)
        let f = self.format.get();
        for (b, g) in w.formats.iter().zip(Format::ALL) {
            if b.is_active() != (g == f) {
                b.set_active(g == f);
            }
        }
        let titled = |g: Format| {
            if recorded.contains(&g) {
                format_title(g).to_string()
            } else {
                trf("{format} · not recorded", &[("format", format_title(g).to_string())])
            }
        };
        w.stage_title.set_label(&titled(f));
        w.zoom.set_label(&trf("{n} %", &[("n", (fit_box(STAGE.0, STAGE.1, f).4 * 100.0).round().to_string())]));
        for (slot, t) in w.side_titles.iter().enumerate() {
            t.set_label(&titled(side_format(f, slot)));
        }
        // the scene menu: the collection's scenes, renaming and removing this one
        let menu = gtk::gio::Menu::new();
        let list = gtk::gio::Menu::new();
        for (i, n) in names.iter().enumerate() {
            list.append(Some(&safe(n)), Some(&format!("ed.scene({i})")));
        }
        menu.append_section(None, &list);
        if editable {
            let actions = gtk::gio::Menu::new();
            actions.append(Some(tr("Rename the scene…")), Some("ed.rename-scene"));
            if names.len() > 1 {
                actions.append(Some(tr("Remove the scene")), Some("ed.remove-scene"));
            }
            menu.append_section(None, &actions);
            // another format than 16:9: its layout can be the 16:9 one (fitted), or its automatic arrangement again
            if f != Format::Landscape {
                let copy = gtk::gio::Menu::new();
                copy.append(Some(&trf("Copy the 16:9 layout to {format}", &[("format", f.name().to_string())])), Some("ed.copy-layout"));
                copy.append(Some(&trf("Arrange {format} automatically", &[("format", f.name().to_string())])), Some("ed.auto-layout"));
                menu.append_section(None, &copy);
            }
        }
        w.scene_menu.set_menu_model(Some(&menu));
        let has_undo = self.undo.borrow().iter().any(|(p, _)| *p == self.profile.get());
        w.undo.set_sensitive(editable && has_undo);
        let has_redo = self.redo.borrow().iter().any(|(p, _)| *p == self.profile.get());
        w.redo.set_sensitive(editable && has_redo);
        // the layers, top to bottom, each group's row over its layers (rebuilt only when they changed)
        let scene = scene.unwrap_or_default();
        let layers = scene.layers.clone();
        if self.layer.get().is_some_and(|l| l >= layers.len()) {
            self.layer.set(None);
        }
        self.more.borrow_mut().retain(|i| *i < layers.len());
        if self.group.get().is_some_and(|g| scene.group(g).is_none()) {
            self.group.set(None);
        }
        let key = (
            layers.iter().map(|l| (l.title(), l.visible, l.group)).collect::<Vec<_>>(),
            scene.groups.iter().map(|g| (g.id, g.name.clone(), g.visible, g.collapsed)).collect::<Vec<_>>(),
            editable,
        );
        if self.rows_key.borrow().as_ref() != Some(&key) {
            crate::ui::widgets::clear(&w.layers);
            for (row, indented) in rows(&scene) {
                match row {
                    Row::Layer(i) => w.layers.append(&self.layer_row(i, &scene, editable, indented)),
                    Row::Group(g) => {
                        if let Some(g) = scene.group(g) {
                            w.layers.append(&self.group_row(g, editable));
                        }
                    }
                }
            }
            *self.rows_key.borrow_mut() = Some(key);
        }
        // the rows picked
        let (picked_rows, group_on) = (self.picked(), self.group.get());
        let mut row = w.layers.first_child();
        while let Some(r) = row {
            let name = r.widget_name();
            let on = match name.split_at(1.min(name.len())) {
                ("l", i) => i.parse::<usize>().is_ok_and(|i| picked_rows.contains(&i)),
                ("g", g) => g.parse::<u32>().ok() == group_on,
                _ => false,
            };
            if on {
                r.add_css_class("on");
            } else {
                r.remove_css_class("on");
            }
            row = r.next_sibling();
        }
        // the sources that can be added
        let menu = gtk::gio::Menu::new();
        let sources = self.sources.borrow().clone();
        for m in &sources.monitors {
            menu.append(Some(&trf("Screen {name}", &[("name", m.connector.clone())])), Some(&format!("ed.add::m:{}", m.connector)));
        }
        for win in &sources.windows {
            let t = if win.title.is_empty() { win.app_id.clone() } else { format!("{} · {}", win.app_id, win.title) };
            menu.append(Some(&safe(&t)), Some(&format!("ed.add::w:{}", win.id)));
        }
        let cams = gtk::gio::Menu::new();
        for c in &sources.cameras {
            cams.append(Some(&c.label()), Some(&format!("ed.add::c:{}", c.node)));
        }
        let others = gtk::gio::Menu::new();
        others.append(Some(tr("Picture…")), Some("ed.add-picture"));
        others.append(Some(tr("Name tag…")), Some("ed.add-tag"));
        others.append(Some(tr("Colour or shape…")), Some("ed.add-colour"));
        others.append(Some(tr("Media file…")), Some("ed.add-media"));
        // one captions layer a scene (the captions are one)
        if !layers.iter().any(|l| matches!(l.source, SceneSource::Captions { .. })) {
            others.append(Some(tr("Live captions")), Some("ed.add-captions"));
        }
        let all = gtk::gio::Menu::new();
        all.append_section(None, &menu);
        all.append_section(None, &cams);
        all.append_section(None, &others);
        w.add_menu.set_menu_model(Some(&all));
        // no "+" that cannot add: the column says why instead
        let no_room = if !editable {
            Some(tr("The scenes do not change while recording: add it when the recording ends.").to_string())
        } else {
            (layers.len() >= MAX_LAYERS).then(|| trf("A scene holds at most {n} layers", &[("n", MAX_LAYERS.to_string())]))
        };
        w.add_menu.set_visible(no_room.is_none());
        w.layers_note.set_label(no_room.as_deref().unwrap_or(tr("Drag to reorder · Ctrl ↑/↓ moves a layer")));
        // the inspector: the layer picked, or the group's box (its other sections are a layer's)
        let picked = self.layer.get().and_then(|i| layers.get(i).cloned());
        let group = self.group.get().and_then(|g| scene.group(g).cloned());
        w.inspector.set_sensitive(editable && (picked.is_some() || group.is_some()));
        for (k, sec) in w.sections.iter().enumerate() {
            sec.set_sensitive(k == 0 || group.is_none());
        }
        w.rotation.entry.set_sensitive(group.is_none());
        // another layer (or scene, or profile) than the fields showed: every field shows it, whatever was typed
        let target = Some((self.profile.get(), si, (self.layer.get(), self.group.get())));
        let force = self.shown.replace(target) != target || self.force_fields.replace(false);
        w.details.set_tooltip_text(None);
        // a window's layer: shown only with the focus, where the compositor says which window has it (one set so in
        // another session keeps its check, to be turned off, with why it cannot work here)
        let window = picked.as_ref().filter(|l| matches!(l.source, SceneSource::Window { .. }) && self.picked().len() == 1);
        let known = window.is_some() && crate::scenes::focus_known();
        w.focus_only.set_visible(window.is_some_and(|l| known || l.only_focused));
        w.focus_only.set_active(window.is_some_and(|l| l.only_focused));
        w.focus_note.set_visible(window.is_some() && !known);
        match &picked {
            Some(l) => {
                w.name.set_label(&l.title());
                let n = self.picked().len();
                w.details.set_label(&if n > 1 {
                    trf("{n} layers picked · Ctrl+G groups them", &[("n", n.to_string())])
                } else {
                    self.details(&l.source)
                });
                // (the line is short: the whole of why a captions layer shows nothing is its tooltip)
                if matches!(l.source, SceneSource::Captions { .. }) && !crate::caption_layer::is_on() {
                    w.details.set_tooltip_text(Some(tr("The captions are off: nothing shows. Turn them on on the Captions page.")));
                }
                let place = l.place_in(f);
                let p = Placement::ALL.iter().position(|p| p.rect_in(canvas_of(f)) == place).unwrap_or(Placement::ALL.len());
                w.anchor.set_selected(p as u32);
                for (field, v) in w.fields.iter().zip([f64::from(place.x), f64::from(place.y), f64::from(place.width), f64::from(place.height)]) {
                    field.set(v, force);
                }
                w.rotation.set(f64::from(l.rotation), force);
                for (f, v) in w.trim.iter().zip([l.trim.top, l.trim.right, l.trim.bottom, l.trim.left]) {
                    f.set(f64::from(v), force);
                }
                let (on, radius, angle) = match l.mask {
                    Mask::Rect { radius, .. } => (0, radius, 90.0),
                    Mask::Ellipse { .. } => (1, 0, 90.0),
                    Mask::Gradient { angle, .. } => (2, 0, angle),
                };
                // the corners' radius always shown, as the design writes it ("Retângulo 6 px")
                w.masks[0].set_label(&trf("Rectangle {n} px", &[("n", radius.to_string())]));
                w.masks[2].set_label(&trf("Gradient {arrow}", &[("arrow", arrow(angle).to_string())]));
                w.masks[on].set_active(true);
                w.feather.set_value(f64::from(l.mask.feather()));
            }
            None => match &group {
                Some(g) => {
                    w.name.set_label(&g.name);
                    let n = crate::groups::members(&scene, g.id).len();
                    // (a group keeps a layer alone once the others leave it)
                    w.details.set_label(&if n == 1 {
                        tr("Group · 1 layer · moves and scales it").to_string()
                    } else {
                        trf("Group · {n} layers · moves and scales them together", &[("n", n.to_string())])
                    });
                    let b = crate::groups::bounds(&scene, g.id, f).unwrap_or(Place { x: 0, y: 0, width: 1, height: 1 });
                    let p = Placement::ALL.iter().position(|p| p.rect_in(canvas_of(f)) == b).unwrap_or(Placement::ALL.len());
                    w.anchor.set_selected(p as u32);
                    for (field, v) in w.fields.iter().zip([f64::from(b.x), f64::from(b.y), f64::from(b.width), f64::from(b.height)]) {
                        field.set(v, force);
                    }
                    for f in [&w.rotation].into_iter().chain(w.trim.iter()) {
                        f.clear();
                    }
                }
                None => {
                    w.name.set_label(tr("No layer picked"));
                    w.details.set_label(tr("Pick a layer in the list or on the stage"));
                    for f in w.fields.iter().chain([&w.rotation]).chain(w.trim.iter()) {
                        f.clear();
                    }
                }
            },
        }
        if let Some(b) = w.anchor.parent().and_downcast::<gtk::Stack>() {
            b.set_visible_child_name(if picked.is_some() || group.is_some() { "anchor" } else { "none" });
        }
        // a layer's mask: none shown for no layer or a group (never the one of the layer picked before)
        if picked.is_none() {
            w.masks[0].set_label(&trf("Rectangle {n} px", &[("n", "0".to_string())]));
            w.masks[2].set_label(&trf("Gradient {arrow}", &[("arrow", arrow(90.0).to_string())]));
            for m in &w.masks {
                m.set_active(false);
            }
            w.feather.set_value(0.0);
        }
        self.fill_filters(picked.as_ref(), editable);
        w.preview_btn.set_visible(!self.live.get() && editable && !layers.is_empty());
        w.stage.queue_draw();
        for a in &w.side_areas {
            a.queue_draw();
        }
        self.filling.set(false);
    }

    /// What the inspector says of a source (a screen: its size and rate; the captions: why they show nothing).
    fn details(&self, s: &SceneSource) -> String {
        match s {
            SceneSource::Monitor { connector } => match self.sources.borrow().monitors.iter().find(|m| &m.connector == connector) {
                Some(m) => trf(
                    "Whole screen · {w}×{h} · {hz} Hz",
                    &[("w", m.width.to_string()), ("h", m.height.to_string()), ("hz", format!("{:.0}", m.refresh_hz))],
                ),
                None => tr("Not connected now").to_string(),
            },
            SceneSource::Window { app_id, .. } => trf("A window of {app}", &[("app", safe(app_id))]),
            SceneSource::Camera { node, .. } => match self.sources.borrow().cameras.iter().find(|c| &c.node == node) {
                Some(c) if c.width > 0 && c.program => {
                    trf("Camera from a program · {w}×{h}", &[("w", c.width.to_string()), ("h", c.height.to_string())])
                }
                Some(c) if c.width > 0 => trf("Camera · {w}×{h}", &[("w", c.width.to_string()), ("h", c.height.to_string())]),
                Some(c) if c.program => tr("Camera from a program").to_string(),
                Some(_) => tr("Camera").to_string(),
                None => tr("Not connected now").to_string(),
            },
            SceneSource::Picture { file } => trf("Picture · {file}", &[("file", safe(&crate::layer_images::file_name(file)))]),
            SceneSource::NameTag { subtitle, .. } => trf("Name tag · {text}", &[("text", safe(subtitle))]),
            SceneSource::Captions { style, size } if crate::caption_layer::is_on() => {
                let line =
                    trf("What is said, burned in · {style} · {size} px", &[("style", tr(style.title()).to_string()), ("size", size.to_string())]);
                // how far behind the speech it comes (the voice model on this computer needs a moment)
                match crate::captions::delay_now() {
                    Some(s) => format!("{line} · {}", trf("up to {s} s after it is said", &[("s", format!("{s:.1}").replace('.', ","))])),
                    None => format!("{line} · {}", tr("a few seconds after it is said")),
                }
            }
            SceneSource::Captions { .. } => tr("Captions off: turn them on on the Captions page").to_string(),
            SceneSource::Colour { rgba } => trf("Colour {colour} · its shape is the mask below", &[("colour", crate::scenes::colour_hex(*rgba))]),
            SceneSource::Media { file, looped } => trf(
                if *looped {
                    cast_core::i18n::n_("Media file · {file} · in a loop")
                } else {
                    cast_core::i18n::n_("Media file · {file} · played once")
                },
                &[("file", safe(&crate::layer_images::file_name(file)))],
            ),
        }
    }

    /// A row of the layers column: drag handle, kind, name, eye (`indented`: a layer of a group, under its row).
    fn layer_row(self: &Rc<Self>, i: usize, scene: &SceneDef, editable: bool, indented: bool) -> gtk::Box {
        let Some(l) = scene.layers.get(i) else { return hbox(0) };
        let row = hbox(0);
        row.add_css_class("ed-row");
        row.set_widget_name(&format!("l{i}"));
        if !scene.shows(i) {
            row.add_css_class("hidden");
        }
        row.set_size_request(252, 36);
        let drag = icon("drag", 14, &["muted"]);
        drag.set_margin_start(5);
        row.append(&drag);
        let kind = icon(kind_icon(&l.source), 14, &["ok-fg"]);
        kind.set_margin_start(if indented { 23 } else { 7 });
        row.append(&kind);
        let t = label(&l.title(), &["t12", "medium"]);
        line_height(&t, 15);
        t.set_ellipsize(gtk::pango::EllipsizeMode::End);
        t.set_max_width_chars(1);
        t.set_hexpand(true);
        t.set_margin_start(8);
        row.append(&t);
        if matches!(l.source, SceneSource::Captions { .. }) && !crate::caption_layer::is_on() {
            row.set_tooltip_text(Some(tr("The captions are off: nothing shows. Turn them on on the Captions page.")));
        }
        let eye = gtk::Button::builder().child(&icon(if l.visible { "eye" } else { "eyeoff" }, 14, &["muted"])).css_classes(["ed-eye"]).build();
        eye.set_tooltip_text(Some(if l.visible { tr("Hide: a hidden layer is not recorded") } else { tr("Show") }));
        eye.set_sensitive(editable);
        eye.set_margin_end(8);
        eye.set_valign(gtk::Align::Center);
        let me = self.clone();
        eye.connect_clicked(move |_| {
            if me.layer.get() != Some(i) || me.group.get().is_some() {
                me.flush_fields();
                me.group.set(None);
                me.more.borrow_mut().clear();
            }
            me.layer.set(Some(i));
            me.edit_layer(|l| l.visible = !l.visible);
        });
        row.append(&eye);
        // a click picks it (Ctrl: one more picked, or one less); the right button offers grouping, renaming, moving
        // and removing
        let click = gtk::GestureClick::new();
        click.set_button(0);
        let me = self.clone();
        let r2 = row.clone();
        click.connect_pressed(move |g, _, x, y| {
            let ctrl = g.current_event_state().contains(gdk::ModifierType::CONTROL_MASK);
            if ctrl && g.current_button() == 1 {
                me.toggle_pick(i);
                return;
            }
            if !me.picked().contains(&i) || g.current_button() == 1 {
                me.pick(Some(i));
            }
            me.w.stage.grab_focus();
            if g.current_button() == 3 && me.editable.get() {
                let menu = gtk::gio::Menu::new();
                let n = me.picked().len();
                let group_label =
                    if n > 1 { trf("Group the {n} layers (Ctrl+G)", &[("n", n.to_string())]) } else { tr("Group (Ctrl+G)").to_string() };
                menu.append(Some(&group_label), Some("ed.group"));
                match me.layers().get(i).map(|l| &l.source) {
                    Some(SceneSource::NameTag { .. }) => menu.append(Some(tr("Edit the name tag…")), Some("ed.edit-tag")),
                    Some(SceneSource::Captions { .. }) => menu.append(Some(tr("Caption style…")), Some("ed.caption-style")),
                    Some(SceneSource::Colour { .. }) => menu.append(Some(tr("Change the colour…")), Some("ed.edit-colour")),
                    Some(SceneSource::Media { looped: true, .. }) => menu.append(Some(tr("Play once")), Some("ed.media-loop")),
                    Some(SceneSource::Media { looped: false, .. }) => menu.append(Some(tr("Play in a loop")), Some("ed.media-loop")),
                    _ => {}
                }
                menu.append(Some(tr("Rename…")), Some("ed.rename-layer"));
                if me.can_step(true) {
                    menu.append(Some(tr("Move up")), Some("ed.layer-up"));
                }
                if me.can_step(false) {
                    menu.append(Some(tr("Move down")), Some("ed.layer-down"));
                }
                menu.append(Some(tr("Remove")), Some("ed.remove-layer"));
                popup_at(&gtk::PopoverMenu::from_model(Some(&menu)), &r2, x, y);
            }
        });
        row.add_controller(click);
        if editable {
            self.drag_rows(&row, Row::Layer(i));
        }
        row
    }

    /// A group's row: drag handle, the layers' icon, its name, whether its layers are listed, its eye.
    fn group_row(self: &Rc<Self>, g: &crate::scenes::LayerGroup, editable: bool) -> gtk::Box {
        let id = g.id;
        let row = hbox(0);
        row.add_css_class("ed-row");
        row.set_widget_name(&format!("g{id}"));
        if !g.visible {
            row.add_css_class("hidden");
        }
        row.set_size_request(252, 36);
        let drag = icon("drag", 14, &["muted"]);
        drag.set_margin_start(5);
        row.append(&drag);
        let kind = icon("layers", 14, &["ok-fg"]);
        kind.set_margin_start(7);
        row.append(&kind);
        let t = label(&g.name, &["t12", "medium"]);
        line_height(&t, 15);
        t.set_ellipsize(gtk::pango::EllipsizeMode::End);
        t.set_max_width_chars(1);
        t.set_hexpand(true);
        t.set_margin_start(8);
        row.append(&t);
        let fold = gtk::Button::builder().child(&icon(if g.collapsed { "chev" } else { "chevdown" }, 12, &["muted"])).css_classes(["ed-eye"]).build();
        fold.set_tooltip_text(Some(if g.collapsed { tr("List its layers") } else { tr("Fold: its layers are not listed") }));
        fold.set_valign(gtk::Align::Center);
        fold.set_margin_end(10);
        let me = self.clone();
        fold.connect_clicked(move |_| {
            // folding is how the list looks, not a change of the scene: no undo step, kept with the scene
            let si = me.scene.get();
            me.with(|c| {
                if let Some(g) = c.scenes.get_mut(si).and_then(|s| s.groups.iter_mut().find(|g| g.id == id)) {
                    g.collapsed = !g.collapsed;
                }
            });
            me.saver.soon();
            me.refresh();
        });
        row.append(&fold);
        let eye = gtk::Button::builder().child(&icon(if g.visible { "eye" } else { "eyeoff" }, 14, &["muted"])).css_classes(["ed-eye"]).build();
        eye.set_tooltip_text(Some(if g.visible { tr("Hide the group: none of its layers is recorded") } else { tr("Show") }));
        eye.set_sensitive(editable);
        eye.set_margin_end(8);
        eye.set_valign(gtk::Align::Center);
        let me = self.clone();
        eye.connect_clicked(move |_| {
            if me.group.get() != Some(id) {
                me.pick_group(Some(id));
            }
            me.edit_scene_in(None, |s| s.groups.iter_mut().find(|g| g.id == id).map(|g| g.visible = !g.visible).is_some());
        });
        row.append(&eye);
        let click = gtk::GestureClick::new();
        click.set_button(0);
        let me = self.clone();
        let r2 = row.clone();
        click.connect_pressed(move |g, n, x, y| {
            me.pick_group(Some(id));
            me.w.stage.grab_focus();
            if n == 2 && g.current_button() == 1 {
                let _ = me.w.layers.activate_action("ed.rename-group", None);
            }
            if g.current_button() == 3 && me.editable.get() {
                let menu = gtk::gio::Menu::new();
                menu.append(Some(tr("Ungroup (Ctrl+Shift+G)")), Some("ed.ungroup"));
                menu.append(Some(tr("Rename…")), Some("ed.rename-group"));
                if me.can_step(true) {
                    menu.append(Some(tr("Move up")), Some("ed.layer-up"));
                }
                if me.can_step(false) {
                    menu.append(Some(tr("Move down")), Some("ed.layer-down"));
                }
                menu.append(Some(tr("Remove the group and its layers")), Some("ed.remove-layer"));
                popup_at(&gtk::PopoverMenu::from_model(Some(&menu)), &r2, x, y);
            }
        });
        row.add_controller(click);
        if editable {
            self.drag_rows(&row, Row::Group(id));
        }
        row
    }

    /// A row dragged onto another one: a group moves whole, a layer joins or leaves groups (see
    /// [`crate::groups::drop_on`]).
    fn drag_rows(self: &Rc<Self>, row: &gtk::Box, me_row: Row) {
        let key = match me_row {
            Row::Layer(i) => format!("l{i}"),
            Row::Group(g) => format!("g{g}"),
        };
        let src = gtk::DragSource::new();
        src.set_actions(gdk::DragAction::MOVE);
        src.connect_prepare(move |_, _, _| Some(gdk::ContentProvider::for_value(&key.to_value())));
        row.add_controller(src);
        let target = gtk::DropTarget::new(glib::Type::STRING, gdk::DragAction::MOVE);
        let me = self.clone();
        target.connect_drop(move |_, v, _, _| {
            let Some(what) = v.get::<String>().ok().and_then(|k| parse_row(&k)) else { return false };
            me.drop_row(what, me_row);
            true
        });
        row.add_controller(target);
    }

    /// Adds a layer showing `source` where its kind goes: a picture on top at its own size (fitted when larger than the
    /// canvas), a name tag at the bottom left, the captions in a band across the bottom of each format, a camera in
    /// a corner; a screen or a window fills the canvas when it is the first, else a corner. Never inside a group.
    fn add_layer(self: &Rc<Self>, source: SceneSource) {
        self.add_layer_with(source, None);
    }

    /// As [`Editor::add_layer`], the layer showing the part `crop` of its source (source pixels): its place keeps the
    /// crop's shape, centred where its kind goes. The layer added, picked (None: the scene is full or cannot change).
    fn add_layer_with(self: &Rc<Self>, source: SceneSource, crop: Option<cast_core::Rect>) -> Option<usize> {
        let si = self.scene.get();
        let mut added = None;
        self.change(|c| {
            let Some(s) = c.scenes.get_mut(si) else { return false };
            if s.layers.len() >= MAX_LAYERS {
                return false;
            }
            let (tw, th) = crate::layer_images::TAG;
            let (cap_place, cap_places) = crate::scenes::caption_places();
            let (at, place, places) = match &source {
                SceneSource::Picture { file } => (s.layers.len(), picture_place(gtk::gdk_pixbuf::Pixbuf::file_info(file)), Default::default()),
                SceneSource::NameTag { .. } => {
                    (s.layers.len(), Place { x: 48, y: (CANVAS.1 - 48 - th) as i32, width: tw, height: th }, Default::default())
                }
                SceneSource::Captions { .. } => (s.layers.len(), cap_place, cap_places),
                _ if s.layers.is_empty() => (0, Placement::Full.rect(), Default::default()),
                _ => (s.layers.len(), Placement::CornerBottomRight.rect(), Default::default()),
            };
            let place = match crop {
                Some(c) => fit_shape(place, c.width, c.height),
                None => place,
            };
            s.layers.insert(at, SceneLayer { place, places, crop, ..full(source) });
            crate::groups::normalize(s);
            added = Some(at);
            true
        });
        if added.is_some() {
            self.group.set(None);
            self.more.borrow_mut().clear();
            self.layer.set(added);
        }
        added
    }

    /// The sources on offer now (as the app last gave them to the editor).
    pub fn offered(&self) -> SourceList {
        self.sources.borrow().clone()
    }

    /// The scene on the air of the profile shown: its index and its name.
    pub fn scene_on_air(&self) -> (usize, String) {
        self.with(|c| {
            let i = c.selected.min(c.scenes.len().saturating_sub(1));
            (i, c.scenes.get(i).map(|s| s.name.clone()).unwrap_or_default())
        })
    }

    /// Why no layer can go into the scene on the air now (None: one can): a recording runs, or the scene is full.
    pub(crate) fn no_room_why(&self) -> Option<String> {
        if !self.editable.get() {
            return Some(tr("The scenes do not change while recording: add it when the recording ends.").to_string());
        }
        let (si, _) = self.scene_on_air();
        let full = self.with(|c| c.scenes.get(si).is_some_and(|s| s.layers.len() >= MAX_LAYERS));
        full.then(|| trf("A scene holds at most {n} layers", &[("n", MAX_LAYERS.to_string())]))
    }

    /// The editor shows the scene on the air, which a layer is about to be added to. Err: why it cannot be.
    fn show_scene_on_air_for_more(self: &Rc<Self>) -> Result<(), String> {
        if !self.editable.get() {
            return Err(tr("The scenes do not change while recording: add it when the recording ends.").to_string());
        }
        let (si, _) = self.scene_on_air();
        self.show_scene(si);
        if self.layers().len() >= MAX_LAYERS {
            return Err(trf("A scene holds at most {n} layers", &[("n", MAX_LAYERS.to_string())]));
        }
        Ok(())
    }

    /// Adds a layer of `source` to the scene on the air (the Add source dialog), where its kind goes (see
    /// [`Editor::add_layer`]), showing the part `crop` of it; the editor then shows that scene with the layer picked.
    /// Err: why it could not (a recording runs, the scene is full).
    pub fn add_to_scene_on_air(self: &Rc<Self>, source: SceneSource, crop: Option<cast_core::Rect>) -> Result<(), String> {
        self.show_scene_on_air_for_more()?;
        match self.add_layer_with(source, crop) {
            Some(_) => Ok(()),
            None => Err(tr("The scene could not take the layer.").to_string()),
        }
    }

    /// Shows the scene on the air with its screen or window layer picked (the inspector's Crop then cuts its borders).
    /// Whether there is one.
    pub fn show_base_layer(self: &Rc<Self>) -> bool {
        let (si, _) = self.scene_on_air();
        self.show_scene(si);
        let base = self.layers().iter().position(|l| l.source.is_screen());
        if base.is_some() {
            self.pick(base);
            // the inspector scrolled to its Crop, once the page that just showed is laid out
            let crop = self.w.sections[1].clone();
            glib::timeout_add_local_once(std::time::Duration::from_millis(150), move || {
                let (Some(stacked), Some(scroll)) =
                    (crop.parent(), crop.ancestor(gtk::ScrolledWindow::static_type()).and_downcast::<gtk::ScrolledWindow>())
                else {
                    return;
                };
                if let Some(p) = crop.compute_point(&stacked, &gtk::graphene::Point::new(0.0, 0.0)) {
                    let adj = scroll.vadjustment();
                    adj.set_value(f64::from(p.y()).min(adj.upper() - adj.page_size()));
                }
            });
        }
        base.is_some()
    }

    /// Whether the recordings may take one more program's sound now (it can be changed, and has room).
    pub(crate) fn app_sounds_room(&self) -> bool {
        self.editable.get() && self.with(|c| c.app_sounds.len() < crate::scenes::MAX_APP_SOUNDS)
    }

    /// The recordings take the sound of `app` too (on a track of its own).
    pub(crate) fn add_app_sound(self: &Rc<Self>, app: cast_capture::AppSound) {
        if self.editable.get() {
            self.change(|c| c.add_app_sound(app));
        }
    }

    /// The bottom screen or window of the scene on the air (the Studio's source): a window shown only while it has the
    /// focus (`on`), or always. Nothing when that layer is not a window.
    pub(crate) fn set_base_focus(self: &Rc<Self>, on: bool) {
        self.change(|c| {
            let i = c.selected.min(c.scenes.len().saturating_sub(1));
            let Some(l) = c.scenes.get_mut(i).and_then(|s| s.layers.iter_mut().find(|l| l.source.is_screen())) else { return false };
            if !matches!(l.source, SceneSource::Window { .. }) || l.only_focused == on {
                return false;
            }
            l.only_focused = on;
            true
        });
    }

    /// [`Editor::add_shape`] in the scene on the air (the Add source dialog). Err: why it could not.
    pub(crate) fn add_shape_on_air(self: &Rc<Self>, rgba: [u8; 4], shape: crate::scenes::Shape) -> Result<(), String> {
        self.show_scene_on_air_for_more()?;
        self.add_shape(rgba, shape);
        Ok(())
    }

    /// Adds a layer of colour `rgba` in `shape` ([`crate::scenes::Shape::layer`]): a background under everything, any
    /// other shape on top. Never inside a group.
    pub(crate) fn add_shape(self: &Rc<Self>, rgba: [u8; 4], shape: crate::scenes::Shape) {
        let si = self.scene.get();
        let mut added = None;
        self.change(|c| {
            let Some(s) = c.scenes.get_mut(si) else { return false };
            if s.layers.len() >= MAX_LAYERS {
                return false;
            }
            let (bottom, layer) = shape.layer(rgba);
            let at = if bottom { 0 } else { s.layers.len() };
            s.layers.insert(at, layer);
            crate::groups::normalize(s);
            added = Some(at);
            true
        });
        if added.is_some() {
            self.group.set(None);
            self.more.borrow_mut().clear();
            self.layer.set(added);
        }
    }

    /// Row `what` dropped on row `on` (see [`crate::groups::drop_on`]); what was dropped stays picked.
    fn drop_row(self: &Rc<Self>, what: Row, on: Row) {
        if what == on {
            return;
        }
        let mut now = None;
        self.edit_scene_in(None, |s| {
            now = crate::groups::drop_on(s, what, on);
            now.is_some()
        });
        match now {
            Some(Row::Layer(i)) => {
                self.group.set(None);
                self.more.borrow_mut().clear();
                self.layer.set(Some(i));
            }
            Some(Row::Group(g)) => {
                self.layer.set(None);
                self.more.borrow_mut().clear();
                self.group.set(Some(g));
            }
            None => {}
        }
    }

    /// The picked layer, or group, one step up (`up`) or down the stack (see [`crate::groups::step_layer`],
    /// [`crate::groups::step_group`]).
    fn step(self: &Rc<Self>, up: bool) {
        let (layer, group) = (self.layer.get(), self.group.get());
        let mut moved = None;
        self.edit_scene_in(None, |s| {
            let before = s.clone();
            moved = match (group, layer) {
                (Some(g), _) => crate::groups::step_group(s, g, up).map(|_| None),
                (None, Some(i)) => crate::groups::step_layer(s, i, up).map(Some),
                _ => None,
            };
            *s != before
        });
        if let Some(Some(i)) = moved {
            self.more.borrow_mut().clear();
            self.layer.set(Some(i));
        }
    }

    /// The panic key's safe scene, kept by its name, follows its scene renamed (the collection was `before`).
    fn safe_scene_follows(&self, before: &Collection) {
        let profile = self.profile.get();
        let Some(safe) = crate::settings::prefs().safe_scene_of(profile).map(str::to_string) else { return };
        let new = self.with(|after| renamed(&safe, before, after));
        if let Some(new) = new {
            let key = crate::scenes::profile_key(profile).to_string();
            crate::settings::change(|p| {
                p.safe_scene.insert(key, new);
            });
        }
    }

    /// Shows `pop` by the row of the layer `li` (by the inspector's name when it is not listed).
    fn popup_by_layer(&self, pop: &impl IsA<gtk::Popover>, li: usize) {
        match self.row_widget(&format!("l{li}")) {
            Some(r) => popup_at(pop, &r, 120.0, 30.0),
            None => popup_at(pop, &self.w.name, 40.0, 16.0),
        }
    }

    /// Shows `pop` under the "+" (on the column's caption it floats on: a menu button would take its keys).
    fn popup_by_add(&self, pop: &impl IsA<gtk::Popover>) {
        match self.w.add_menu.parent() {
            Some(c) => {
                let x = f64::from(c.width()) - 14.0;
                let y = f64::from(c.height());
                // (centred under the "+", at the column's right end)
                pop.as_ref().set_halign(gtk::Align::Center);
                popup_at(pop, &c, x, y);
            }
            None => popup_at(pop, &self.w.name, 40.0, 16.0),
        }
    }

    /// Whether the picked layer, or group, can go one step up (`up`) or down the stack.
    fn can_step(&self, up: bool) -> bool {
        let mut s = self.scene_def();
        let before = s.clone();
        let moved = match (self.group.get(), self.layer.get()) {
            (Some(g), _) => crate::groups::step_group(&mut s, g, up).is_some(),
            (None, Some(i)) => crate::groups::step_layer(&mut s, i, up).is_some(),
            _ => false,
        };
        moved && s != before
    }

    /// The row of the layers column named `name` ("l3": layer 3, "g2": group 2), when it is listed.
    fn row_widget(&self, name: &str) -> Option<gtk::Widget> {
        let mut r = self.w.layers.first_child();
        while let Some(w) = r {
            if w.widget_name() == name {
                return Some(w);
            }
            r = w.next_sibling();
        }
        None
    }

    /// The filters' cards of the picked layer, and what "Add a filter" offers.
    fn fill_filters(self: &Rc<Self>, l: Option<&SceneLayer>, editable: bool) {
        let w = &self.w;
        crate::ui::widgets::clear(&w.filters);
        let menu = gtk::gio::Menu::new();
        if let Some(l) = l {
            match l.chroma_key {
                Some(k) => {
                    let sub = trf(
                        "{color} · tolerance {n} %",
                        &[("color", color_name(k.color)), ("n", ((k.tolerance * 100.0).round() as i32).to_string())],
                    );
                    w.filters.append(&self.filter_card(tr("Chroma key"), &sub, k.on, Filter::Chroma));
                }
                None => menu.append(Some(tr("Chroma key")), Some("ed.add-filter::chroma")),
            }
            match l.color {
                Some(c) => {
                    let sub = trf("Temperature {t} · contrast {c}", &[("t", signed(c.temperature)), ("c", signed(c.contrast))]);
                    w.filters.append(&self.filter_card(tr("Colour correction"), &sub, c.on, Filter::Color));
                }
                None => menu.append(Some(tr("Colour correction")), Some("ed.add-filter::color")),
            }
            // a camera's, a screen's or a window's layer: a picture has no person to find
            match l.background_blur {
                Some(b) => {
                    // the design's "Modelo local · 18 ms": the real time of a mask while it runs (the preview's or the
                    // recording's), its strength until then
                    let sub = match self.blur_ms_of(l).filter(|_| b.on) {
                        Some(ms) => trf("Local model · {ms} ms", &[("ms", (ms.round() as i64).to_string())]),
                        None => trf("Local model · strength {n} %", &[("n", ((b.strength * 100.0).round() as i32).to_string())]),
                    };
                    w.filters.append(&self.filter_card(tr("Background blur"), &sub, b.on, Filter::Blur));
                }
                None if l.source.is_video() => menu.append(Some(tr("Background blur")), Some("ed.add-filter::blur")),
                None => {}
            }
        }
        w.add_filter.set_menu_model(Some(&menu));
        w.add_filter.set_sensitive(editable && menu.n_items() > 0);
    }

    /// A filter's card: its name, its settings, its switch; a click on it opens its settings.
    fn filter_card(self: &Rc<Self>, title: &str, sub: &str, on: bool, which: Filter) -> gtk::Box {
        let card = hbox(10);
        card.add_css_class("ed-filter");
        card.set_size_request(308, 44);
        let texts = vbox(2);
        texts.set_hexpand(true);
        texts.set_valign(gtk::Align::Center);
        let t = label(title, &["t12", "medium"]);
        line_height(&t, 15);
        texts.append(&t);
        let s = label(sub, &["t11", "muted"]);
        line_height(&s, 13);
        texts.append(&s);
        card.append(&texts);
        let sw = gtk::Switch::builder().active(on).css_classes(["toggle30"]).valign(gtk::Align::Center).build();
        let me = self.clone();
        sw.connect_active_notify(move |sw| {
            let v = sw.is_active();
            me.edit_layer(|l| match which {
                Filter::Chroma => {
                    if let Some(k) = &mut l.chroma_key {
                        k.on = v;
                    }
                }
                Filter::Color => {
                    if let Some(c) = &mut l.color {
                        c.on = v;
                    }
                }
                Filter::Blur => {
                    if let Some(b) = &mut l.background_blur {
                        b.on = v;
                    }
                }
            });
        });
        card.append(&sw);
        // the settings hang from the inspector (the cards are rebuilt as they change)
        let click = gtk::GestureClick::new();
        let me = self.clone();
        let t2 = texts.clone();
        click.connect_released(move |_, _, x, y| {
            if !me.editable.get() {
                return;
            }
            let at = t2.compute_point(&me.w.inspector, &gtk::graphene::Point::new(x as f32, y as f32));
            if let Some(p) = at {
                popup_at(&me.filter_settings(which), &me.w.inspector, f64::from(p.x()), f64::from(p.y()));
            }
        });
        texts.add_controller(click);
        card
    }

    /// A filter's settings, in a popover.
    fn filter_settings(self: &Rc<Self>, which: Filter) -> gtk::Popover {
        let pop = gtk::Popover::new();
        let b = vbox(8);
        b.set_margin_top(8);
        b.set_margin_bottom(8);
        b.set_margin_start(8);
        b.set_margin_end(8);
        b.set_size_request(240, -1);
        let l = self.layer.get().and_then(|i| self.layers().get(i).cloned());
        let scale = |name: &str, lo: f64, hi: f64, v: f64, f: Box<dyn Fn(f64)>| {
            b.append(&label(name, &["t11", "muted"]));
            let s = gtk::Scale::with_range(gtk::Orientation::Horizontal, lo, hi, 1.0);
            s.set_value(v);
            s.set_draw_value(true);
            s.connect_value_changed(move |s| f(s.value()));
            b.append(&s);
        };
        match which {
            Filter::Chroma => {
                let k = l.and_then(|l| l.chroma_key).unwrap_or(ChromaKey { on: true, color: [0, 255, 0], tolerance: 0.32 });
                let me = self.clone();
                let (seg, btns) = crate::ui::widgets::segmented(&[tr("Green"), tr("Blue")], move |i| {
                    let c = if i == 0 { [0, 255, 0] } else { [0, 0, 255] };
                    me.edit_layer(|l| {
                        if let Some(k) = &mut l.chroma_key {
                            k.color = c;
                        }
                    });
                });
                if k.color == [0, 0, 255] {
                    btns[1].set_active(true);
                }
                b.append(&seg);
                let me = self.clone();
                scale(
                    tr("Tolerance (%)"),
                    0.0,
                    100.0,
                    f64::from(k.tolerance) * 100.0,
                    Box::new(move |v| {
                        me.edit_layer_in(Some(Gesture::Tolerance), |l| {
                            if let Some(k) = &mut l.chroma_key {
                                k.tolerance = (v / 100.0) as f32;
                            }
                        })
                    }),
                );
            }
            Filter::Color => {
                let c = l.and_then(|l| l.color).unwrap_or(ColorFix { on: true, temperature: 0.0, contrast: 0.0 });
                let me = self.clone();
                scale(
                    tr("Temperature"),
                    -100.0,
                    100.0,
                    f64::from(c.temperature),
                    Box::new(move |v| {
                        me.edit_layer_in(Some(Gesture::Temperature), |l| {
                            if let Some(c) = &mut l.color {
                                c.temperature = v as f32;
                            }
                        })
                    }),
                );
                let me = self.clone();
                scale(
                    tr("Contrast"),
                    -100.0,
                    100.0,
                    f64::from(c.contrast),
                    Box::new(move |v| {
                        me.edit_layer_in(Some(Gesture::Contrast), |l| {
                            if let Some(c) = &mut l.color {
                                c.contrast = v as f32;
                            }
                        })
                    }),
                );
            }
            Filter::Blur => {
                let bl = l.and_then(|l| l.background_blur).unwrap_or(BackgroundBlur { on: true, strength: BLUR_STRENGTH });
                let me = self.clone();
                scale(
                    tr("Strength (%)"),
                    0.0,
                    100.0,
                    f64::from(bl.strength) * 100.0,
                    Box::new(move |v| {
                        me.edit_layer_in(Some(Gesture::BlurStrength), |l| {
                            if let Some(b) = &mut l.background_blur {
                                b.strength = (v / 100.0) as f32;
                            }
                        })
                    }),
                );
            }
        }
        let remove = gtk::Button::builder().label(tr("Remove the filter")).css_classes(["studio-btn"]).halign(gtk::Align::Start).build();
        let me = self.clone();
        let p2 = pop.clone();
        remove.connect_clicked(move |_| {
            p2.popdown();
            me.edit_layer(|l| match which {
                Filter::Chroma => l.chroma_key = None,
                Filter::Color => l.color = None,
                Filter::Blur => l.background_blur = None,
            });
        });
        b.append(&remove);
        pop.set_child(Some(&b));
        pop
    }
}

#[derive(Clone, Copy)]
enum Filter {
    Chroma,
    Color,
    Blur,
}

/// The icon of a layer's kind.
fn kind_icon(s: &SceneSource) -> &'static str {
    match s {
        SceneSource::Monitor { .. } => "display",
        SceneSource::Window { .. } => "window",
        SceneSource::Camera { .. } => "camera",
        SceneSource::Picture { .. } => "image",
        SceneSource::NameTag { .. } => "text",
        SceneSource::Captions { .. } => "captions",
        SceneSource::Colour { .. } => "shape",
        SceneSource::Media { .. } => "video",
    }
}

/// A row's name in the layers column ("l3": layer 3, "g2": group 2) read back.
fn parse_row(key: &str) -> Option<Row> {
    match key.split_at(1.min(key.len())) {
        ("l", i) => i.parse().ok().map(Row::Layer),
        ("g", g) => g.parse().ok().map(Row::Group),
        _ => None,
    }
}

/// The rows of the layers column, top to bottom: each group's row over its layers (indented; none when it is folded),
/// a layer alone on its own.
pub fn rows(s: &SceneDef) -> Vec<(Row, bool)> {
    let mut out = Vec::with_capacity(s.layers.len() + s.groups.len());
    for i in (0..s.layers.len()).rev() {
        match s.layers[i].group {
            Some(g) => {
                if s.layers.get(i + 1).and_then(|l| l.group) != Some(g) {
                    out.push((Row::Group(g), false));
                }
                if !s.group(g).is_some_and(|g| g.collapsed) {
                    out.push((Row::Layer(i), true));
                }
            }
            None => out.push((Row::Layer(i), false)),
        }
    }
    out
}

/// A colour as the person reads it.
fn color_name(c: [u8; 3]) -> String {
    match c {
        [0, 255, 0] => tr("Green").to_string(),
        [0, 0, 255] => tr("Blue").to_string(),
        [r, g, b] => format!("#{r:02x}{g:02x}{b:02x}"),
    }
}

/// "+6", "−4", "0".
fn signed(v: f32) -> String {
    let n = v.round() as i64;
    if n > 0 {
        format!("+{n}")
    } else {
        grouped(n)
    }
}

/// Where a gradient fades to.
fn arrow(angle: f32) -> &'static str {
    match (angle.rem_euclid(360.0) / 90.0).round() as i32 % 4 {
        0 => "→",
        1 => "↓",
        2 => "←",
        _ => "↑",
    }
}

/// Opens `pop` at (x, y) of `w`, and lets it go when it closes.
fn popup_at(pop: &impl IsA<gtk::Popover>, w: &impl IsA<gtk::Widget>, x: f64, y: f64) {
    let pop: gtk::Popover = pop.as_ref().clone();
    pop.set_parent(w);
    pop.set_has_arrow(false);
    // as a menu at the pointer: from the point to the right (centred on it, a menu at the layers' column stood out over
    // the rail), unless its caller placed it
    if pop.halign() == gtk::Align::Fill {
        pop.set_halign(gtk::Align::Start);
    }
    pop.set_pointing_to(Some(&gdk::Rectangle::new(x as i32, y as i32, 1, 1)));
    pop.connect_closed(|p| {
        let p = p.clone();
        glib::idle_add_local_once(move || p.unparent());
    });
    pop.popup();
}

/// What an inspector field holds besides its widget: the value it shows, and whether the person changed its text since
/// it was last shown or kept. Only a changed text is ever kept: a field merely focused writes nothing anywhere.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
struct FieldState {
    value: f64,
    dirty: bool,
}

impl FieldState {
    /// The program shows `v`; true when the text is to be rewritten. What the person is typing stays while the same
    /// layer is shown; `force` (another layer, another scene, an undo) drops it, so it can never land on that one.
    fn show(&mut self, v: f64, force: bool) -> bool {
        self.value = v;
        if self.dirty && !force {
            return false;
        }
        self.dirty = false;
        true
    }

    /// The person typed in the field.
    fn typed(&mut self) {
        self.dirty = true;
    }

    /// The person keeps `v` (Enter, leaving a changed field, a step): the value to apply, in range, when it is new.
    fn keep(&mut self, v: Option<f64>, min: f64, max: f64) -> Option<f64> {
        self.dirty = false;
        let v = v?.round().clamp(min, max);
        if v == self.value {
            return None;
        }
        self.value = v;
        Some(v)
    }
}

/// What a field runs when the person keeps a value (the parsed text, or None when it is not a number).
type OnKeep = Rc<dyn Fn(Option<f64>)>;

/// An inspector field (150 × 30, or 70 × 30 for the crop): a number written as the design writes it ("1.484 px"),
/// kept on Enter or when the field is left after the person changed it; ↑/↓ step it by 1 (Shift: 10).
#[derive(Clone)]
struct NumField {
    entry: gtk::Entry,
    state: Rc<Cell<FieldState>>,
    /// Set while the program writes the text (that "changed" is not the person's).
    writing: Rc<Cell<bool>>,
    on_keep: Rc<RefCell<Option<OnKeep>>>,
    min: f64,
    max: f64,
    unit: &'static str,
}

impl NumField {
    fn text(&self, v: f64) -> String {
        format!("{}{}", grouped(v.round() as i64), self.unit)
    }

    fn write(&self, text: &str) {
        self.writing.set(true);
        self.entry.set_text(text);
        self.writing.set(false);
    }

    /// Shows `v`; `force` drops what the person typed and did not keep (see [`FieldState::show`]).
    fn set(&self, v: f64, force: bool) {
        let mut s = self.state.get();
        let rewrite = s.show(v, force);
        self.state.set(s);
        if rewrite {
            self.write(&self.text(v));
        }
    }

    /// Empty (no layer picked).
    fn clear(&self) {
        self.state.set(FieldState::default());
        self.write("");
    }

    /// What the person typed and did not keep yet is kept now, on the layer it was typed for (before the inspector
    /// shows another one).
    fn flush(&self) {
        if self.state.get().dirty {
            let k = self.on_keep.borrow().clone();
            if let Some(k) = k {
                k(parse_number(&self.entry.text()));
            }
        }
    }

    /// What the person typed is no number: the field keeps its value, and says so (a red edge and why, for a moment).
    fn refuse(&self, typed: &str) {
        let why = trf(
            "“{typed}” is not a number: the field keeps {value}",
            &[("typed", typed.trim().to_string()), ("value", self.text(self.state.get().value))],
        );
        self.entry.add_css_class("refused");
        self.entry.set_tooltip_text(Some(&why));
        let e = self.entry.clone();
        glib::timeout_add_local_once(std::time::Duration::from_millis(2500), move || {
            e.remove_css_class("refused");
            e.set_tooltip_text(None);
        });
    }

    /// `f` gets each value the person keeps (in range).
    fn connect(&self, f: impl Fn(f64) + 'static) {
        let keep: OnKeep = {
            let me = self.clone();
            Rc::new(move |typed: Option<f64>| {
                let mut s = me.state.get();
                if typed.is_none() && s.dirty && !me.entry.text().trim().is_empty() {
                    me.refuse(&me.entry.text());
                }
                let kept = s.keep(typed, me.min, me.max);
                me.state.set(s);
                if let Some(v) = kept {
                    f(v);
                }
                me.write(&me.text(me.state.get().value));
            })
        };
        *self.on_keep.borrow_mut() = Some(keep.clone());
        let me = self.clone();
        self.entry.connect_changed(move |_| {
            if !me.writing.get() {
                let mut s = me.state.get();
                s.typed();
                me.state.set(s);
            }
        });
        let k = keep.clone();
        self.entry.connect_activate(move |e| k(parse_number(&e.text())));
        let focus = gtk::EventControllerFocus::new();
        let me = self.clone();
        focus.connect_leave(move |_| me.flush());
        self.entry.add_controller(focus);
        let keys = gtk::EventControllerKey::new();
        let me = self.clone();
        keys.connect_key_pressed(move |_, key, _, state| {
            let step = if state.contains(gdk::ModifierType::SHIFT_MASK) { 10.0 } else { 1.0 };
            let s = me.state.get();
            let from = if s.dirty { parse_number(&me.entry.text()).unwrap_or(s.value) } else { s.value };
            match key {
                gdk::Key::Up => keep(Some(from + step)),
                gdk::Key::Down => keep(Some(from - step)),
                _ => return glib::Propagation::Proceed,
            }
            glib::Propagation::Stop
        });
        self.entry.add_controller(keys);
    }
}

fn field(max: f64, min: f64, unit: &'static str, width: i32) -> NumField {
    // the field's width is the design's, never its text's
    let entry = gtk::Entry::builder().css_classes(["ed-field"]).width_chars(1).max_width_chars(1).build();
    entry.set_size_request(width, 30);
    NumField {
        entry,
        state: Rc::new(Cell::new(FieldState::default())),
        writing: Rc::new(Cell::new(false)),
        on_keep: Rc::new(RefCell::new(None)),
        min,
        max,
        unit,
    }
}

/// A caption over a field, and the field.
fn labelled(text: &str, w: &impl IsA<gtk::Widget>) -> gtk::Box {
    let c = vbox(4);
    let l = label(text, &["t11", "muted"]);
    line_height(&l, 13);
    c.append(&l);
    c.append(w);
    c
}

/// The page, and its state for the app.
pub fn page(scenes: Rc<RefCell<Scenes>>, saver: Rc<crate::scenes::Saver>) -> (gtk::Box, Rc<Editor>) {
    // ---- the header: the scene's name (its menu), the formats, snapping, the scale, undo
    // the format the stage edits (wired once the editor exists)
    let picked_format: OnFormat = Rc::new(RefCell::new(None));
    let pf = picked_format.clone();
    let (formats, fbtns) = crate::ui::widgets::segmented(&[tr("16:9 · 1920×1080"), tr("9:16 · vertical"), tr("1:1 · square")], move |i| {
        let cb = pf.borrow().clone();
        if let (Some(cb), Some(f)) = (cb, Format::ALL.get(i)) {
            cb(*f);
        }
    });
    formats.add_css_class("ed-seg");
    for (b, f) in fbtns.iter().zip(Format::ALL) {
        b.set_tooltip_text(Some(&trf("Lay the scene out in {format} on the stage", &[("format", f.name().to_string())])));
    }
    let snap_box = hbox(6);
    snap_box.add_css_class("ed-tool");
    snap_box.append(&icon("magnet", 14, &["text2"]));
    snap_box.append(&label(tr("Snapping"), &["t12", "text2"]));
    let snap = gtk::Switch::builder().active(true).css_classes(["toggle30"]).valign(gtk::Align::Center).build();
    snap_box.append(&snap);
    let zoom_chip = hbox(0);
    zoom_chip.add_css_class("ed-chip");
    let zoom = label(&trf("{n} %", &[("n", (STAGE.0 / f64::from(CANVAS.0) * 100.0).round().to_string())]), &["t11", "text2"]);
    zoom_chip.append(&zoom);
    zoom_chip.set_tooltip_text(Some(tr("The stage's scale of the format's canvas")));
    let undo = {
        let r = hbox(6);
        r.append(&icon("undo", 14, &["text2"]));
        r.append(&label(tr("Undo"), &["t12", "text2"]));
        gtk::Button::builder().child(&r).css_classes(["flat", "ed-undo"]).build()
    };
    undo.set_tooltip_text(Some(tr("Undo (Ctrl+Z)")));
    let redo = {
        // the undo arrow turned the other way
        let r = hbox(6);
        r.append(&crate::ui::widgets::icon_at("undo", 14, -1.0, &["text2"]));
        r.append(&label(tr("Redo"), &["t12", "text2"]));
        gtk::Button::builder().child(&r).css_classes(["flat", "ed-undo"]).build()
    };
    redo.set_widget_name("ed-redo");
    redo.set_tooltip_text(Some(tr("Redo (Ctrl+Shift+Z)")));
    let tools = hbox(8);
    tools.append(&formats);
    tools.append(&snap_box);
    tools.append(&zoom_chip);
    tools.append(&undo);
    tools.append(&redo);
    let head = crate::planned::header(tr("Scene editor"), tr("What the scene shows and where · it records in 16:9"), &[tools.upcast()]);
    // the title (the first label of the header's titles) gets the scenes' menu next to it
    let titles = head.first_child().and_then(|t| t.downcast::<gtk::Box>().ok());
    let title = titles.as_ref().and_then(|t| t.first_child()).and_then(|l| l.downcast::<gtk::Label>().ok()).unwrap_or_else(|| label("", &[]));
    let subtitle = title.next_sibling().and_then(|l| l.downcast::<gtk::Label>().ok()).unwrap_or_else(|| label("", &[]));
    let scene_menu = gtk::MenuButton::builder().child(&icon("chevdown", 14, &["text2"])).css_classes(["flat", "ed-scene-menu"]).build();
    scene_menu.set_tooltip_text(Some(tr("The profile's scenes")));
    if let Some(t) = &titles {
        let row = hbox(4);
        t.remove(&title);
        row.append(&title);
        row.append(&scene_menu);
        t.prepend(&row);
    }
    // a narrow window: the tools under the title, so the header never holds the window wide
    {
        let head = head.downgrade();
        crate::ui::widgets::on_window_width(move |w| {
            let Some(head) = head.upgrade() else { return };
            let stacked = w < HEAD_SIDE_BY_SIDE;
            head.set_orientation(if stacked { gtk::Orientation::Vertical } else { gtk::Orientation::Horizontal });
            let m = if stacked { 8 } else { 0 };
            head.set_margin_top(m);
            head.set_margin_bottom(m);
        });
    }
    let root = page_root(head);
    let main = hbox(0);
    main.set_vexpand(true);

    // ---- layers column (268)
    let col = vbox(0);
    col.add_css_class("ed-layers");
    col.set_size_request(268, -1);
    col.set_hexpand(false);
    // the "+" floats at the caption's end (the caption keeps the design's height)
    let ch = gtk::Overlay::new();
    ch.set_margin_start(8);
    let lc = caps(tr("Layers (top to bottom)"));
    lc.set_xalign(0.0);
    ch.set_child(Some(&lc));
    let add_menu = gtk::MenuButton::builder().child(&icon("plus", 14, &["text2"])).css_classes(["flat", "ed-add"]).build();
    add_menu.set_tooltip_text(Some(tr("Add a layer")));
    // the hint never covers the menu it opens
    add_menu.connect_active_notify(|m| m.set_has_tooltip(!m.is_active()));
    add_menu.set_halign(gtk::Align::End);
    add_menu.set_valign(gtk::Align::Center);
    ch.add_overlay(&add_menu);
    col.append(&ch);
    let layers = vbox(2);
    layers.set_margin_top(12);
    col.append(&layers);
    let note = wrap(tr("Drag to reorder · Ctrl ↑/↓ moves a layer"), &["t11", "muted"]);
    note.set_margin_top(10);
    note.set_margin_start(8);
    note.set_margin_end(8);
    col.append(&note);
    main.append(&col);

    // ---- the stage, the other formats and the rules
    let body = vbox(0);
    body.add_css_class("ed-stage");
    body.set_hexpand(true);
    let top = hbox(24);
    let program = vbox(9);
    let stage_title = label(tr("16:9 · Program"), &["t12", "medium", "text2"]);
    line_height(&stage_title, 15);
    program.append(&stage_title);
    // (16:9 fills the stage; 9:16 and 1:1 keep their proportion in its middle: see `set_format`)
    let picture = gtk::Picture::builder().content_fit(gtk::ContentFit::Fill).can_shrink(true).build();
    let stage = gtk::DrawingArea::builder().focusable(true).build();
    stage.set_content_width(STAGE.0 as i32);
    stage.set_content_height(STAGE.1 as i32);
    let stage_box = gtk::Overlay::new();
    stage_box.add_css_class("plan-canvas");
    stage_box.set_halign(gtk::Align::Start);
    stage_box.set_valign(gtk::Align::Start);
    // (the live picture's frames never size the stage: 760 × 428 whatever it shows)
    let live = crate::studio::unmeasured(&picture);
    live.set_size_request(STAGE.0 as i32, STAGE.1 as i32);
    stage_box.set_child(Some(&live));
    stage_box.add_overlay(&stage);
    let preview_btn = {
        let inner = hbox(6);
        inner.append(&icon("eye", 14, &["text2"]));
        inner.append(&label(tr("Show the preview"), &["t12"]));
        gtk::Button::builder().child(&inner).css_classes(["studio-btn"]).halign(gtk::Align::Center).valign(gtk::Align::End).build()
    };
    preview_btn.set_margin_bottom(16);
    preview_btn.set_tooltip_text(Some(tr("The scene live on the stage (asks for the screens' approval)")));
    stage_box.add_overlay(&preview_btn);
    let problem = label("", &["t12", "ed-problem"]);
    problem.set_wrap(true);
    problem.set_max_width_chars(1);
    problem.set_size_request(STAGE.0 as i32 - 96, -1);
    problem.set_halign(gtk::Align::Center);
    problem.set_valign(gtk::Align::Start);
    problem.set_margin_top(16);
    problem.set_visible(false);
    stage_box.add_overlay(&problem);
    program.append(&stage_box);
    top.append(&program);
    // a panel of another format: its title, its live picture (kept in proportion) and its boxes over it
    let other = |title: &str, w: i32, h: i32| {
        let b = vbox(9);
        let t = label(title, &["t12", "medium", "text2"]);
        line_height(&t, 15);
        b.append(&t);
        let area = gtk::DrawingArea::builder().content_width(w).content_height(h).build();
        let pic = gtk::Picture::builder().content_fit(gtk::ContentFit::Contain).can_shrink(true).build();
        let live = crate::studio::unmeasured(&pic);
        live.set_size_request(w, h);
        let ov = gtk::Overlay::new();
        ov.add_css_class("plan-canvas");
        ov.set_halign(gtk::Align::Start);
        ov.set_valign(gtk::Align::Start);
        ov.set_child(Some(&live));
        ov.add_overlay(&area);
        b.append(&ov);
        (b, t, area, pic)
    };
    let (box_916, title_a, area_a, picture_a) = other(tr("9:16 · Vertical (Shorts, Reels)"), VERTICAL.0, VERTICAL.1);
    top.append(&box_916);
    // the 9:16 panel under the stage where the window cannot hold both side by side
    crate::ui::widgets::reflow(&top, FORMATS_SIDE_BY_SIDE, Vec::new());
    body.append(&top);
    let bottom = hbox(24);
    bottom.set_margin_top(24);
    let (box_11, title_b, area_b, picture_b) = other(tr("1:1 · Square (feed)"), SQUARE, SQUARE);
    bottom.append(&box_11);
    let spec = vbox(0);
    spec.add_css_class("ed-spec");
    spec.set_size_request(480, -1);
    spec.set_hexpand(false);
    spec.set_valign(gtk::Align::Start);
    spec.set_margin_top(24);
    let st = label(tr("Snapping and guides"), &["t12", "medium", "ok-fg"]);
    line_height(&st, 15);
    spec.append(&st);
    for t in [
        tr("Edges and centres snap within 8 px; coral guides show the safe margin (24 px) and the centre."),
        tr("Dragging: the source follows the pointer 1:1 and snaps when it comes near a guide (Snapping on)."),
        tr("Resizing keeps the proportion; Shift frees it, Alt resizes from the centre."),
        tr("Each screen keeps its own place: moving in 16:9 does not upset 9:16 (\"Copy the 16:9 layout\" in the menu)."),
        tr("Keyboard: arrows move 1 px, Shift+arrows 10 px; Tab goes through the layers in the list's order."),
    ] {
        let l = wrap(t, &["t12", "text2"]);
        l.set_margin_top(6);
        spec.append(&l);
    }
    bottom.append(&spec);
    crate::ui::widgets::reflow(&bottom, SQUARE_SIDE_BY_SIDE, vec![(spec.clone().upcast(), 480)]);
    body.append(&bottom);
    main.append(&body);

    // ---- inspector (340)
    let side = vbox(0);
    side.add_css_class("dir-side");
    side.set_size_request(340, -1);
    side.set_hexpand(false);
    let name = label("", &["t14", "semibold"]);
    line_height(&name, 17);
    name.set_ellipsize(gtk::pango::EllipsizeMode::End);
    name.set_max_width_chars(1);
    name.set_hexpand(true);
    side.append(&name);
    let details = label("", &["t11", "muted"]);
    line_height(&details, 13);
    details.set_ellipsize(gtk::pango::EllipsizeMode::End);
    details.set_max_width_chars(1);
    details.set_margin_top(3);
    side.append(&details);
    let focus_only = gtk::CheckButton::builder().label(tr("Show only while the window has focus")).css_classes(["add-check"]).visible(false).build();
    focus_only.set_margin_top(6);
    side.append(&focus_only);
    let focus_note = label(tr("This session's compositor does not say which window has the focus: the window always shows."), &["t11", "muted"]);
    focus_note.set_wrap(true);
    focus_note.set_max_width_chars(1);
    focus_note.set_hexpand(true);
    focus_note.set_visible(false);
    focus_note.set_margin_top(6);
    side.append(&focus_note);
    let inspector = vbox(0);
    inspector.set_vexpand(true);
    // as the design: Transform, Crop, Mask and Filters stacked under each other, scrolled together; the tabs above
    // take the scroll to their section, and follow it (the section at the top is the tab lit)
    let sections = [vbox(0), vbox(0), vbox(0), vbox(0)];
    let stacked = vbox(0);
    for s in &sections {
        stacked.append(s);
    }
    let scroll = gtk::ScrolledWindow::builder().hscrollbar_policy(gtk::PolicyType::Never).vexpand(true).child(&stacked).build();
    scroll.add_css_class("ed-inspector-scroll");
    let following = Rc::new(Cell::new(false));
    let (tabs, tab_buttons) = {
        let (sections, stacked, scroll, following) = (sections.clone(), stacked.clone(), scroll.clone(), following.clone());
        crate::ui::widgets::segmented(&[tr("Transform"), tr("Crop"), tr("Mask"), tr("Filters")], move |i| {
            if following.get() {
                return;
            }
            if let Some(p) = sections[i].compute_point(&stacked, &gtk::graphene::Point::new(0.0, 0.0)) {
                let adj = scroll.vadjustment();
                adj.set_value(f64::from(p.y()).min(adj.upper() - adj.page_size()));
            }
        })
    };
    {
        let (sections, stacked) = (sections.clone(), stacked.clone());
        scroll.vadjustment().connect_value_changed(move |adj| {
            let top = adj.value();
            let at_end = top + adj.page_size() >= adj.upper() - 1.0;
            let y = |s: &gtk::Box| s.compute_point(&stacked, &gtk::graphene::Point::new(0.0, 0.0)).map_or(0.0, |p| f64::from(p.y()));
            // the last section begun at the top of the view (the last one when scrolled to the end)
            let k = if at_end && top > 0.0 { sections.len() - 1 } else { sections.iter().rposition(|s| y(s) <= top + 4.0).unwrap_or(0) };
            if !tab_buttons[k].is_active() {
                following.set(true);
                tab_buttons[k].set_active(true);
                following.set(false);
            }
        });
    }
    tabs.add_css_class("ed-seg");
    tabs.set_halign(gtk::Align::Start);
    tabs.set_margin_top(11);
    inspector.append(&tabs);
    inspector.append(&scroll);
    let [transform_s, crop_s, mask_s, filters_s] = &sections;
    let grid2 = |a: (&str, gtk::Widget), b: (&str, gtk::Widget), top: i32| {
        let r = hbox(8);
        r.set_margin_top(top);
        r.append(&labelled(a.0, &a.1));
        r.append(&labelled(b.0, &b.1));
        r
    };
    let tc = caps(tr("Transform"));
    tc.set_margin_top(14);
    transform_s.append(&tc);
    let fields = [
        field(f64::from(CANVAS.0 - 1), -f64::from(CANVAS.0 * 4), " px", 150),
        field(f64::from(CANVAS.1 - 1), -f64::from(CANVAS.1 * 4), " px", 150),
        field(f64::from(CANVAS.0 * 4), MIN_SIDE, " px", 150),
        field(f64::from(CANVAS.1 * 4), MIN_SIDE, " px", 150),
    ];
    transform_s.append(&grid2((tr("X"), fields[0].entry.clone().upcast()), (tr("Y"), fields[1].entry.clone().upcast()), 8));
    transform_s.append(&grid2((tr("Width"), fields[2].entry.clone().upcast()), (tr("Height"), fields[3].entry.clone().upcast()), 5));
    let rotation = field(360.0, -360.0, "°", 150);
    let mut anchors: Vec<&str> = Placement::ALL.iter().map(|p| tr(p.title())).collect();
    anchors.push(tr("Custom"));
    let anchor = gtk::DropDown::from_strings(&anchors);
    anchor.add_css_class("studio-dd");
    anchor.set_size_request(150, 30);
    // no layer picked: an empty field in its place (a list with nothing chosen would write a word of its own)
    let anchor_box = gtk::Stack::new();
    anchor_box.add_named(&anchor, Some("anchor"));
    anchor_box.add_named(
        &gtk::Entry::builder().css_classes(["ed-field"]).width_chars(1).max_width_chars(1).sensitive(false).can_target(false).build(),
        Some("none"),
    );
    transform_s.append(&grid2((tr("Rotation"), rotation.entry.clone().upcast()), (tr("Anchor"), anchor_box.upcast()), 5));
    let cc = caps(tr("Crop"));
    cc.set_margin_top(14);
    crop_s.append(&cc);
    let trim = [field(4000.0, 0.0, "", 70), field(4000.0, 0.0, "", 70), field(4000.0, 0.0, "", 70), field(4000.0, 0.0, "", 70)];
    let trow = hbox(8);
    trow.set_margin_top(8);
    for (t, f) in [tr("Top"), tr("Right"), tr("Bottom"), tr("Left")].iter().zip(&trim) {
        trow.append(&labelled(t, &f.entry));
    }
    crop_s.append(&trow);
    let mc = caps(tr("Mask"));
    mc.set_margin_top(14);
    mask_s.append(&mc);
    let rect = trf("Rectangle {n} px", &[("n", "0".into())]);
    let (mask_seg, masks) = crate::ui::widgets::segmented(&[&rect, tr("Ellipse"), tr("Gradient")], |_| {});
    mask_seg.add_css_class("ed-seg");
    mask_seg.set_halign(gtk::Align::Start);
    mask_seg.set_margin_top(8);
    masks[0].set_tooltip_text(Some(tr("Click again to round the corners: 0, 6, 12, 24 px")));
    masks[2].set_tooltip_text(Some(tr("Click again to turn the fade a quarter")));
    mask_s.append(&mask_seg);
    let frow = hbox(8);
    frow.set_margin_top(8);
    let fl = label(tr("Soften the edge"), &["t11", "muted"]);
    fl.set_size_request(96, -1);
    fl.set_xalign(0.0);
    frow.append(&fl);
    let feather = gtk::Scale::with_range(gtk::Orientation::Horizontal, 0.0, 100.0, 1.0);
    feather.set_draw_value(false);
    feather.set_hexpand(true);
    frow.append(&feather);
    mask_s.append(&frow);
    let fc = caps(tr("Filters"));
    fc.set_margin_top(14);
    filters_s.append(&fc);
    let filters = vbox(6);
    filters.set_margin_top(8);
    filters_s.append(&filters);
    let add_filter = gtk::MenuButton::builder().css_classes(["flat", "ed-add-filter"]).build();
    {
        let r = hbox(6);
        r.append(&icon("plus", 14, &["text2"]));
        r.append(&label(tr("Add a filter"), &["t12", "text2"]));
        add_filter.set_child(Some(&r));
    }
    add_filter.set_halign(gtk::Align::Start);
    add_filter.set_margin_top(6);
    filters_s.append(&add_filter);
    side.append(&inspector);
    main.append(&side);
    crate::ui::widgets::reflow(&main, COLUMNS_SIDE_BY_SIDE, vec![(col.clone().upcast(), 268), (side.clone().upcast(), 340)]);
    root.append(&main);

    let ed = Rc::new(Editor {
        scenes,
        saver,
        profile: Cell::new(Profile::Work),
        sources: RefCell::new(SourceList::default()),
        editable: Cell::new(true),
        scene: Cell::new(0),
        layer: Cell::new(None),
        format: Cell::new(Format::Landscape),
        group: Cell::new(None),
        more: RefCell::new(Vec::new()),
        blur_ms: RefCell::new(Vec::new()),
        changed: RefCell::new(None),
        filling: Cell::new(false),
        refresh_pending: Cell::new(false),
        rows_key: RefCell::new(None),
        undo: RefCell::new(Vec::new()),
        redo: RefCell::new(Vec::new()),
        gesture: Cell::new(None),
        snap: Cell::new(true),
        guides: RefCell::new(Vec::new()),
        live: Cell::new(false),
        hovered: Cell::new(None),
        preview_asked: RefCell::new(None),
        shown: Cell::new(None),
        force_fields: Cell::new(false),
        has_context: Cell::new(false),
        w: Widgets {
            title,
            subtitle,
            scene_menu,
            undo,
            redo,
            layers,
            add_menu,
            layers_note: note,
            stage,
            picture,
            preview_btn,
            problem,
            formats: fbtns,
            stage_title,
            zoom,
            side_titles: [title_a, title_b],
            side_areas: [area_a, area_b],
            side_pictures: [picture_a, picture_b],
            inspector,
            sections: sections.clone(),
            name,
            details,
            focus_only,
            focus_note,
            fields,
            rotation,
            anchor,
            trim,
            masks,
            feather,
            filters,
            add_filter,
        },
    });
    {
        let ed = ed.clone();
        snap.connect_active_notify(move |s| ed.snap.set(s.is_active()));
    }
    {
        let e = ed.clone();
        ed.w.focus_only.connect_toggled(move |c| {
            if !e.filling.get() {
                let on = c.is_active();
                e.edit_layer(|l| l.only_focused = on && matches!(l.source, SceneSource::Window { .. }));
            }
        });
    }
    {
        let e = Rc::downgrade(&ed);
        *picked_format.borrow_mut() = Some(Rc::new(move |f| {
            if let Some(e) = e.upgrade() {
                e.set_format(f);
                e.notify();
            }
        }));
    }
    {
        let e = ed.clone();
        ed.w.preview_btn.connect_clicked(move |_| {
            let cb = e.preview_asked.borrow().clone();
            if let Some(cb) = cb {
                cb();
            }
        });
        // on screen or not, the preview follows (the editor's scene, or the Studio's)
        let e = ed.clone();
        ed.w.stage.connect_map(move |_| e.notify());
        let e = ed.clone();
        ed.w.stage.connect_unmap(move |_| e.notify());
    }
    wire(&ed, &root);
    (root, ed)
}

fn wire(ed: &Rc<Editor>, root: &gtk::Box) {
    let w = &ed.w;
    let group = gtk::gio::SimpleActionGroup::new();
    let action = |name: &str, ty: Option<&glib::VariantTy>, f: OnAction| {
        let a = gtk::gio::SimpleAction::new(name, ty);
        a.connect_activate(move |_, v| f(v));
        group.add_action(&a);
    };
    // adding a layer: the source picked; the whole canvas for the first, a corner for the next ones
    let e = ed.clone();
    action(
        "add",
        Some(glib::VariantTy::STRING),
        Box::new(move |v| {
            let Some(key) = v.and_then(|v| v.get::<String>()) else { return };
            let sources = e.sources.borrow().clone();
            let source = if let Some(c) = key.strip_prefix("m:") {
                SceneSource::Monitor { connector: c.to_string() }
            } else if let Some(cam) = key.strip_prefix("c:").and_then(|n| sources.cameras.iter().find(|c| c.node == n)) {
                SceneSource::Camera { node: cam.node.clone(), name: cam.name.clone() }
            } else if let Some(win) =
                key.strip_prefix("w:").and_then(|i| i.parse::<u64>().ok()).and_then(|id| sources.windows.iter().find(|w| w.id == id))
            {
                SceneSource::Window { app_id: win.app_id.clone(), title: win.title.clone() }
            } else {
                return;
            };
            e.add_layer(source);
        }),
    );
    let e = ed.clone();
    action(
        "add-picture",
        None,
        Box::new(move |_| {
            let window = e.w.stage.root().and_then(|r| r.downcast::<gtk::Window>().ok());
            let e2 = e.clone();
            pick_picture(window.as_ref(), move |path| {
                // read now (off the window's thread: a large picture never freezes it), so a bad or too large file says so
                // here and not when recording
                e2.set_problem(Some(tr("Reading the picture…")));
                let e3 = e2.clone();
                crate::layer_images::prepare(path.clone(), move |r| match r {
                    Ok(_) => {
                        e3.set_problem(None);
                        e3.add_layer(SceneSource::Picture { file: path.to_string_lossy().into_owned() });
                    }
                    Err(why) => e3.set_problem(Some(&why)),
                });
            });
        }),
    );
    let e = ed.clone();
    action(
        "add-tag",
        None,
        Box::new(move |_| {
            let e2 = e.clone();
            let pop = tag_popover(tr("Name"), tr("Subtitle"), "", "", move |t, s| e2.add_layer(SceneSource::NameTag { title: t, subtitle: s }));
            e.popup_by_add(&pop);
        }),
    );
    let e = ed.clone();
    action(
        "add-media",
        None,
        Box::new(move |_| {
            let window = e.w.stage.root().and_then(|r| r.downcast::<gtk::Window>().ok());
            let e2 = e.clone();
            pick_media(window.as_ref(), move |file| e2.add_layer(SceneSource::Media { file, looped: true }));
        }),
    );
    let e = ed.clone();
    action(
        "media-loop",
        None,
        Box::new(move |_| {
            e.edit_layer(|l| {
                if let SceneSource::Media { looped, .. } = &mut l.source {
                    *looped = !*looped;
                }
            })
        }),
    );
    let e = ed.clone();
    action(
        "add-colour",
        None,
        Box::new(move |_| {
            let e2 = e.clone();
            let pop = colour_popover([0x1c, 0x1d, 0x24, 0xff], true, move |rgba, shape| e2.add_shape(rgba, shape));
            e.popup_by_add(&pop);
        }),
    );
    let e = ed.clone();
    action(
        "edit-colour",
        None,
        Box::new(move |_| {
            let Some(li) = e.layer.get() else { return };
            let Some(SceneSource::Colour { rgba }) = e.layers().get(li).map(|l| l.source.clone()) else { return };
            let e2 = e.clone();
            let pop = colour_popover(rgba, false, move |rgba, _| e2.edit_layer(|l| l.source = SceneSource::Colour { rgba }));
            e.popup_by_layer(&pop, li);
        }),
    );
    let e = ed.clone();
    action(
        "edit-tag",
        None,
        Box::new(move |_| {
            let Some(li) = e.layer.get() else { return };
            let Some(SceneSource::NameTag { title, subtitle }) = e.layers().get(li).map(|l| l.source.clone()) else { return };
            let e2 = e.clone();
            let pop = tag_popover(tr("Name"), tr("Subtitle"), &title, &subtitle, move |t, s| {
                e2.edit_layer(|l| l.source = SceneSource::NameTag { title: t, subtitle: s })
            });
            e.popup_by_layer(&pop, li);
        }),
    );
    let e = ed.clone();
    action(
        "scene",
        Some(glib::VariantTy::INT32),
        Box::new(move |v| {
            if let Some(i) = v.and_then(|v| v.get::<i32>()) {
                e.show_scene(i.max(0) as usize);
            }
        }),
    );
    let e = ed.clone();
    action(
        "rename-scene",
        None,
        Box::new(move |_| {
            let si = e.scene.get();
            let now = e.with(|c| c.scenes.get(si).map(|s| s.name.clone())).unwrap_or_default();
            let e2 = e.clone();
            let pop = rename_popover(&now, move |t| e2.change(|c| c.scenes.get_mut(si).map(|s| s.name = t).is_some()));
            let anchor = e.w.title.clone();
            popup_at(&pop, &anchor, f64::from(anchor.width()) / 2.0, f64::from(anchor.height()));
        }),
    );
    let e = ed.clone();
    action(
        "remove-scene",
        None,
        Box::new(move |_| {
            let si = e.scene.get();
            e.change(|c| {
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
            e.scene.set(si.saturating_sub(1));
            e.layer.set(None);
        }),
    );
    let e = ed.clone();
    action(
        "copy-layout",
        None,
        Box::new(move |_| {
            // every layer's place in the format becomes the 16:9 one fitted (written: the format is laid out so)
            let (si, format) = (e.scene.get(), e.format.get());
            e.change(|c| {
                let Some(s) = c.scenes.get_mut(si) else { return false };
                let mut changed = false;
                for l in &mut s.layers {
                    let fitted = cast_core::formats::fitted_place(l.place, CANVAS, format);
                    if let Some(slot) = l.places.slot(format) {
                        changed |= slot.replace(fitted) != Some(fitted);
                    }
                }
                changed
            });
        }),
    );
    let e = ed.clone();
    action(
        "auto-layout",
        None,
        Box::new(move |_| {
            // every layer's place in the format becomes the automatic arrangement's (SceneDef::auto_places)
            let (si, format) = (e.scene.get(), e.format.get());
            e.change(|c| {
                let Some(s) = c.scenes.get_mut(si) else { return false };
                let before = s.layers.clone();
                s.arrange(format, true);
                s.layers != before
            });
        }),
    );
    let e = ed.clone();
    action(
        "rename-layer",
        None,
        Box::new(move |_| {
            let Some(li) = e.layer.get() else { return };
            let now = e.layers().get(li).map(|l| l.title()).unwrap_or_default();
            let e2 = e.clone();
            let pop = rename_popover(&now, move |t| e2.edit_layer(|l| l.name = Some(t)));
            e.popup_by_layer(&pop, li);
        }),
    );
    let e = ed.clone();
    action(
        "rename-group",
        None,
        Box::new(move |_| {
            let Some(g) = e.group.get() else { return };
            let now = e.scene_def().group(g).map(|g| g.name.clone()).unwrap_or_default();
            let e2 = e.clone();
            let pop =
                rename_popover(&now, move |t| e2.edit_scene_in(None, |s| s.groups.iter_mut().find(|x| x.id == g).map(|x| x.name = t).is_some()));
            match e.row_widget(&format!("g{g}")) {
                Some(r) => popup_at(&pop, &r, 120.0, 30.0),
                None => popup_at(&pop, &e.w.name, 40.0, 16.0),
            }
        }),
    );
    // the layers picked become a group (Ctrl+G), picked as one; a group picked goes back to its layers (Ctrl+Shift+G)
    let e = ed.clone();
    action(
        "group",
        None,
        Box::new(move |_| {
            let picked = e.picked();
            let Some(&top) = picked.last() else { return };
            let mut made = None;
            e.edit_scene_in(None, |s| {
                let name = s.layers.get(top).map(crate::groups::new_name).unwrap_or_default();
                made = crate::groups::group(s, &picked, name);
                made.is_some()
            });
            if let Some(g) = made {
                e.layer.set(None);
                e.more.borrow_mut().clear();
                e.group.set(Some(g));
                e.refresh();
            }
        }),
    );
    let e = ed.clone();
    action(
        "ungroup",
        None,
        Box::new(move |_| {
            let Some(g) = e.group.get() else { return };
            let mut freed = Vec::new();
            e.edit_scene_in(None, |s| {
                freed = crate::groups::ungroup(s, g);
                !freed.is_empty()
            });
            e.group.set(None);
            e.layer.set(freed.last().copied());
            *e.more.borrow_mut() = freed[..freed.len().saturating_sub(1)].to_vec();
            e.refresh();
        }),
    );
    for (name, up) in [("layer-up", true), ("layer-down", false)] {
        let e = ed.clone();
        action(name, None, Box::new(move |_| e.step(up)));
    }
    // a layer goes; a group picked goes with its layers
    let e = ed.clone();
    action(
        "remove-layer",
        None,
        Box::new(move |_| {
            match (e.group.get(), e.layer.get()) {
                (Some(g), _) => e.edit_scene_in(None, |s| crate::groups::remove(s, g)),
                (None, Some(li)) => e.edit_scene_in(None, |s| (li < s.layers.len()).then(|| s.layers.remove(li)).is_some()),
                _ => return,
            }
            e.layer.set(None);
            e.group.set(None);
            e.more.borrow_mut().clear();
        }),
    );
    let e = ed.clone();
    action(
        "add-captions",
        None,
        // in the style the Captions page shows as picked
        Box::new(move |_| e.add_layer(SceneSource::Captions { style: crate::caption_layer::style(), size: crate::scenes::CAPTION_SIZE })),
    );
    let e = ed.clone();
    action(
        "caption-style",
        None,
        Box::new(move |_| {
            let Some(li) = e.layer.get() else { return };
            let Some(SceneSource::Captions { style, size }) = e.layers().get(li).map(|l| l.source.clone()) else { return };
            e.popup_by_layer(&e.caption_style(style, size), li);
        }),
    );
    let e = ed.clone();
    action(
        "add-filter",
        Some(glib::VariantTy::STRING),
        Box::new(move |v| match v.and_then(|v| v.get::<String>()).as_deref() {
            Some("chroma") => e.edit_layer(|l| l.chroma_key = Some(ChromaKey { on: true, color: [0, 255, 0], tolerance: 0.32 })),
            Some("color") => e.edit_layer(|l| l.color = Some(ColorFix { on: true, temperature: 0.0, contrast: 0.0 })),
            Some("blur") => e.edit_layer(|l| {
                if l.source.is_video() {
                    l.background_blur = Some(BackgroundBlur { on: true, strength: BLUR_STRENGTH });
                }
            }),
            _ => {}
        }),
    );
    root.insert_action_group("ed", Some(&group));
    {
        let e = ed.clone();
        w.undo.connect_clicked(move |_| e.undo());
        let e = ed.clone();
        w.redo.connect_clicked(move |_| e.redo());
    }
    // the inspector's fields: the place in the format the stage edits
    for (i, f) in w.fields.iter().enumerate() {
        let e = ed.clone();
        f.connect(move |v| {
            // a corner may be past the left or the top as past the right or the bottom (kept on the canvas after)
            let (at, side) = (v as i32, v.max(1.0) as u32);
            let format = e.format.get();
            // a group: its box moves (X, Y) or scales its layers (width, height)
            if e.group.get().is_some() {
                e.edit_group_box(Some(Gesture::Field(i)), |b| match i {
                    0 => Place { x: at, ..b },
                    1 => Place { y: at, ..b },
                    2 => Place { width: side, ..b },
                    _ => Place { height: side, ..b },
                });
                return;
            }
            e.edit_layer_in(Some(Gesture::Field(i)), |l| {
                let p = l.place_mut(format);
                match i {
                    0 => p.x = at,
                    1 => p.y = at,
                    2 => p.width = side,
                    _ => p.height = side,
                }
            });
        });
    }
    {
        let e = ed.clone();
        w.rotation.connect(move |v| {
            let v = v as f32;
            e.edit_layer_in(Some(Gesture::Field(4)), |l| l.rotation = v);
        });
    }
    {
        let e = ed.clone();
        w.anchor.connect_selected_notify(move |dd| {
            if let Some(p) = Placement::ALL.get(dd.selected() as usize) {
                let format = e.format.get();
                let r = p.rect_in(canvas_of(format));
                if e.group.get().is_some() {
                    e.edit_group_box(None, |_| r);
                } else {
                    e.edit_layer(|l| *l.place_mut(format) = r);
                }
            }
        });
    }
    for (i, f) in w.trim.iter().enumerate() {
        let e = ed.clone();
        f.connect(move |v| {
            let v = v.max(0.0) as u32;
            e.edit_layer_in(Some(Gesture::Field(5 + i)), |l| match i {
                0 => l.trim.top = v,
                1 => l.trim.right = v,
                2 => l.trim.bottom = v,
                _ => l.trim.left = v,
            });
        });
    }
    // the mask: a shape picked; the rectangle again rounds its corners, the gradient again turns
    for (i, b) in w.masks.iter().enumerate() {
        let e = ed.clone();
        b.connect_clicked(move |_| {
            if e.filling.get() {
                return;
            }
            e.edit_layer(|l| {
                let f = l.mask.feather();
                l.mask = match (i, l.mask) {
                    (0, Mask::Rect { radius, .. }) => {
                        Mask::Rect { radius: [0, 6, 12, 24].into_iter().find(|r| *r > radius).unwrap_or(0), feather: f }
                    }
                    (0, _) => Mask::Rect { radius: 0, feather: f },
                    (1, _) => Mask::Ellipse { feather: f },
                    (_, Mask::Gradient { angle, .. }) => Mask::Gradient { angle: (angle + 90.0).rem_euclid(360.0), feather: f },
                    (_, _) => Mask::Gradient { angle: 90.0, feather: f },
                };
            });
        });
    }
    {
        let e = ed.clone();
        w.feather.connect_value_changed(move |s| {
            let v = s.value().round() as u32;
            e.edit_layer_in(Some(Gesture::Feather), |l| l.mask = l.mask.with_feather(v));
        });
    }
    // the other formats: each layer where that format puts it (outlined over the live picture); a click edits it
    for (slot, area) in w.side_areas.iter().enumerate() {
        let e = ed.clone();
        area.set_draw_func(move |_, cr, width, height| {
            let format = side_format(e.format.get(), slot);
            let (ox, oy, bw, bh, _) = fit_box(f64::from(width), f64::from(height), format);
            cr.save().ok();
            cr.translate(ox, oy);
            draw_boxes(cr, bw, bh, &e.scene_def().drawn_layers(), &[], None, !e.live.get(), format);
            cr.restore().ok();
        });
        let click = gtk::GestureClick::new();
        let e = ed.clone();
        click.connect_released(move |_, _, _, _| {
            e.set_format(side_format(e.format.get(), slot));
            e.notify();
        });
        area.add_controller(click);
        area.set_tooltip_text(Some(tr("Click to lay this format out on the stage")));
    }
    wire_stage(ed);
    // the commands, wherever the focus is on the page (the stage, the layers' list, a button): Ctrl+Z undoes,
    // Ctrl+Shift+Z and Ctrl+Y redo, Ctrl+↑/↓ reorder, Ctrl+G groups, Ctrl+Shift+G ungroups, Delete removes (a field
    // being typed in keeps its own keys: they reach the page only when it does not use them)
    let commands = gtk::EventControllerKey::new();
    let e = ed.clone();
    commands.connect_key_pressed(move |c, key, _, state| {
        // the focus in a field (its own undo, its own Delete) or in a popover (its buttons): not the page's
        let focus = c.widget().and_then(|w| w.root()).and_then(|r| r.focus());
        let typing = focus.is_some_and(|f| f.is::<gtk::Text>() || f.ancestor(gtk::Popover::static_type()).is_some());
        match editor_command(key, state).filter(|_| !typing) {
            Some(c) => {
                e.command(c);
                glib::Propagation::Stop
            }
            None => glib::Propagation::Proceed,
        }
    });
    root.add_controller(commands);
    // the stage's own keys: arrows nudge, Tab goes through the layers
    let keys = gtk::EventControllerKey::new();
    let e = ed.clone();
    keys.connect_key_pressed(move |_, key, _, state| {
        let ctrl = state.contains(gdk::ModifierType::CONTROL_MASK);
        let shift = state.contains(gdk::ModifierType::SHIFT_MASK);
        let step = if shift { 10.0 } else { 1.0 };
        let n = e.layers().len();
        match key {
            _ if ctrl => return glib::Propagation::Proceed,
            gdk::Key::Tab | gdk::Key::ISO_Left_Tab if n > 0 => {
                // the list's order is top to bottom: the last layer first
                let at = e.layer.get().map(|i| n - 1 - i);
                let back = key == gdk::Key::ISO_Left_Tab || shift;
                let next = match at {
                    None => 0,
                    Some(a) if back => (a + n - 1) % n,
                    Some(a) => (a + 1) % n,
                };
                e.pick(Some(n - 1 - next));
            }
            gdk::Key::Left | gdk::Key::Right | gdk::Key::Up | gdk::Key::Down => {
                let (dx, dy) = match key {
                    gdk::Key::Left => (-step, 0.0),
                    gdk::Key::Right => (step, 0.0),
                    gdk::Key::Up => (0.0, -step),
                    _ => (0.0, step),
                };
                let format = e.format.get();
                if e.group.get().is_some() {
                    e.nudge_group(dx, dy);
                } else {
                    e.edit_layer_in(Some(Gesture::Nudge), |l| {
                        let moved = move_rect(l.place_in(format), dx, dy, None, 0.0, canvas_of(format)).0;
                        *l.place_mut(format) = moved;
                    });
                }
            }
            _ => return glib::Propagation::Proceed,
        }
        glib::Propagation::Stop
    });
    w.stage.add_controller(keys);
}

/// The new name of the scene named `name` in `before`, renamed in `after` (the same scenes, in the same order; none
/// named `name` any more). None: it was not renamed.
fn renamed(name: &str, before: &Collection, after: &Collection) -> Option<String> {
    if before.scenes.len() != after.scenes.len() || after.scenes.iter().any(|s| s.name == name) {
        return None;
    }
    let i = before.scenes.iter().position(|s| s.name == name)?;
    after.scenes.get(i).map(|s| s.name.clone())
}

/// Where a new picture of `info` (its format and size, read from its header) goes: centred at its own size, fitted
/// into the canvas when larger; the whole canvas when its size is not known.
fn picture_place(info: Option<(gtk::gdk_pixbuf::PixbufFormat, i32, i32)>) -> Place {
    let full = Placement::Full.rect();
    let Some((_, w, h)) = info.filter(|(_, w, h)| *w > 0 && *h > 0) else { return full };
    let (w, h) = (w as u32, h as u32);
    if w > full.width || h > full.height {
        return fit_shape(full, w, h);
    }
    let (w, h) = (w.max(MIN_SIDE as u32), h.max(MIN_SIDE as u32));
    Place { x: ((full.width - w) / 2) as i32, y: ((full.height - h) / 2) as i32, width: w, height: h }
}

/// A command of the editor's keys.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Command {
    Undo,
    Redo,
    Group,
    Ungroup,
    LayerUp,
    LayerDown,
    Remove,
}

/// The command `key` with `state` is on the editor's page (None: not one of its keys).
fn editor_command(key: gdk::Key, state: gdk::ModifierType) -> Option<Command> {
    let ctrl = state.contains(gdk::ModifierType::CONTROL_MASK);
    let shift = state.contains(gdk::ModifierType::SHIFT_MASK);
    if state.contains(gdk::ModifierType::ALT_MASK) {
        return None;
    }
    Some(match key {
        gdk::Key::z | gdk::Key::Z if ctrl && shift => Command::Redo,
        gdk::Key::z | gdk::Key::Z if ctrl => Command::Undo,
        gdk::Key::y | gdk::Key::Y if ctrl => Command::Redo,
        gdk::Key::g | gdk::Key::G if ctrl && shift => Command::Ungroup,
        gdk::Key::g | gdk::Key::G if ctrl => Command::Group,
        gdk::Key::Up | gdk::Key::KP_Up if ctrl => Command::LayerUp,
        gdk::Key::Down | gdk::Key::KP_Down if ctrl => Command::LayerDown,
        gdk::Key::Delete | gdk::Key::KP_Delete | gdk::Key::BackSpace if !ctrl => Command::Remove,
        _ => return None,
    })
}

impl Editor {
    /// Runs a command of the editor's keys.
    fn command(self: &Rc<Self>, c: Command) {
        let act = |name: &str| {
            let _ = self.w.layers.activate_action(name, None);
        };
        match c {
            Command::Undo => self.undo(),
            Command::Redo => self.redo(),
            Command::Group => act("ed.group"),
            Command::Ungroup => act("ed.ungroup"),
            Command::LayerUp => act("ed.layer-up"),
            Command::LayerDown => act("ed.layer-down"),
            Command::Remove => act("ed.remove-layer"),
        }
    }
}

/// A popover asking for a new name; `done` gets it (trimmed, at most 60 characters, not empty).
fn rename_popover(now: &str, done: impl Fn(String) + 'static) -> gtk::Popover {
    let pop = gtk::Popover::new();
    let entry = gtk::Entry::builder().text(now).css_classes(["ed-field"]).width_chars(24).build();
    let p2 = pop.clone();
    entry.connect_activate(move |en| {
        let t = crate::scenes::short_name(&en.text());
        if !t.is_empty() {
            done(t);
        }
        p2.popdown();
    });
    pop.set_child(Some(&entry));
    pop
}

/// Asks the person for a video or sound file, then gives its path to `done`.
pub(crate) fn pick_media(window: Option<&gtk::Window>, done: impl Fn(String) + 'static) {
    use crate::files::{choose, video_and_sound, Ask, Pick};
    let ask = Ask { title: tr("A video or sound file for the scene").into(), pick: Pick::Open, kind: Some(video_and_sound()), folder: None };
    choose(window, ask, move |path| done(path.to_string_lossy().into_owned()));
}

/// Asks the person for a picture, then gives its path to `done`.
pub(crate) fn pick_picture(window: Option<&gtk::Window>, done: impl Fn(std::path::PathBuf) + 'static) {
    use crate::files::{choose, pictures, Ask, Pick};
    let folder = gtk::glib::user_special_dir(gtk::glib::UserDirectory::Pictures);
    choose(window, Ask { title: tr("A picture for the scene").into(), pick: Pick::Open, kind: Some(pictures()), folder }, done);
}

/// The picker of a colour layer: its colour (with its transparency) and, when it is being added (`shapes`), the shape it
/// starts as. `done` gets them.
fn colour_popover(now: [u8; 4], shapes: bool, done: impl Fn([u8; 4], crate::scenes::Shape) + 'static) -> gtk::Popover {
    use crate::scenes::Shape;
    let pop = gtk::Popover::new();
    let b = vbox(8);
    b.set_margin_top(8);
    b.set_margin_bottom(8);
    b.set_margin_start(8);
    b.set_margin_end(8);
    let colour = crate::colour::Colour::new(now);
    b.append(&colour.root);
    let shape: Rc<std::cell::Cell<Shape>> = Rc::new(std::cell::Cell::new(Shape::Background));
    if shapes {
        let mut first: Option<gtk::CheckButton> = None;
        for s in Shape::ALL {
            let c = gtk::CheckButton::builder().label(tr(s.title())).active(s == Shape::Background).build();
            if let Some(f) = &first {
                c.set_group(Some(f));
            } else {
                first = Some(c.clone());
            }
            let shape = shape.clone();
            c.connect_toggled(move |c| {
                if c.is_active() {
                    shape.set(s);
                }
            });
            b.append(&c);
        }
    }
    let ok = gtk::Button::builder().label(tr("Done")).css_classes(["studio-btn"]).halign(gtk::Align::End).build();
    b.append(&ok);
    let p = pop.clone();
    ok.connect_clicked(move |_| {
        done(colour.value(), shape.get());
        p.popdown();
    });
    pop.set_child(Some(&b));
    pop
}

/// A popover asking for a name tag's two texts; `done` gets them (the first one not empty).
fn tag_popover(first: &str, second: &str, now1: &str, now2: &str, done: impl Fn(String, String) + 'static) -> gtk::Popover {
    let pop = gtk::Popover::new();
    let b = vbox(6);
    b.set_margin_top(8);
    b.set_margin_bottom(8);
    b.set_margin_start(8);
    b.set_margin_end(8);
    let e1 = gtk::Entry::builder().text(now1).placeholder_text(first).css_classes(["ed-field"]).width_chars(28).build();
    let e2 = gtk::Entry::builder().text(now2).placeholder_text(second).css_classes(["ed-field"]).width_chars(28).build();
    let ok = gtk::Button::builder().label(tr("Done")).css_classes(["studio-btn"]).halign(gtk::Align::End).build();
    b.append(&e1);
    b.append(&e2);
    b.append(&ok);
    let done = Rc::new(done);
    let keep = {
        let (e1, e2, p) = (e1.clone(), e2.clone(), pop.clone());
        Rc::new(move || {
            let t: String = e1.text().trim().chars().take(60).collect();
            let s: String = e2.text().trim().chars().take(80).collect();
            if !t.is_empty() {
                done(t, s);
                p.popdown();
            }
        })
    };
    for e in [&e1, &e2] {
        let k = keep.clone();
        e.connect_activate(move |_| k());
    }
    ok.connect_clicked(move |_| keep());
    tab_through(&pop, &[e1.upcast_ref(), e2.upcast_ref(), ok.upcast_ref()]);
    pop.set_child(Some(&b));
    pop
}

/// Tab and Shift+Tab go through `order` in `pop` (whatever its parent does with the keys): the next one, the first after
/// the last.
fn tab_through(pop: &gtk::Popover, order: &[&gtk::Widget]) {
    let order: Vec<gtk::Widget> = order.iter().map(|w| (*w).clone()).collect();
    let keys = gtk::EventControllerKey::new();
    keys.set_propagation_phase(gtk::PropagationPhase::Capture);
    keys.connect_key_pressed(move |c, key, _, state| {
        if !matches!(key, gdk::Key::Tab | gdk::Key::ISO_Left_Tab | gdk::Key::KP_Tab) {
            return glib::Propagation::Proceed;
        }
        let back = key == gdk::Key::ISO_Left_Tab || state.contains(gdk::ModifierType::SHIFT_MASK);
        let focus = c.widget().and_then(|w| w.root()).and_then(|r| r.focus());
        let at = focus.and_then(|f| order.iter().position(|w| f == *w || f.is_ancestor(w)));
        let n = order.len();
        let next = match at {
            None => 0,
            Some(i) if back => (i + n - 1) % n,
            Some(i) => (i + 1) % n,
        };
        order[next].grab_focus();
        glib::Propagation::Stop
    });
    pop.add_controller(keys);
}

/// The stage: the layers drawn (the picked ones outlined; the picked one, or the picked group's box, with its handles
/// and its size), the guides caught while dragging; a click picks (a layer of a group picks its group; a double click
/// the layer itself; Ctrl+click adds a layer to the ones picked), dragging moves or resizes (a group's layers move and
/// scale together, in the format laid out).
fn wire_stage(ed: &Rc<Editor>) {
    let w = &ed.w;
    let e = ed.clone();
    w.stage.set_draw_func(move |area, cr, width, height| {
        let (wd, ht) = (f64::from(width), f64::from(height));
        let scene = e.scene_def();
        let layers = scene.drawn_layers();
        let picked = e.picked();
        let text = area.color();
        // the format's canvas, fitted in the stage (9:16 and 1:1 stand in its middle, the rest dimmed)
        let format = e.format.get();
        let (ox, oy, bw, bh, _) = fit_box(wd, ht, format);
        let (kx, ky) = (bw / f64::from(canvas_of(format).0), bh / f64::from(canvas_of(format).1));
        if format != Format::Landscape {
            cr.set_source_rgba(0.0, 0.0, 0.0, 0.35);
            cr.rectangle(0.0, 0.0, wd, ht);
            cr.rectangle(ox, oy, bw, bh);
            cr.set_fill_rule(gtk::cairo::FillRule::EvenOdd);
            let _ = cr.fill();
            cr.set_fill_rule(gtk::cairo::FillRule::Winding);
        }
        cr.save().ok();
        cr.translate(ox, oy);
        // the names of the picked layers and of the one under the pointer only, as the design (never all of them on
        // top of each other)
        let mut named = [0usize; crate::scenes::MAX_LAYERS + 1];
        let mut n = 0;
        for i in picked.iter().copied().chain(e.hovered.get()) {
            if n < named.len() && !named[..n].contains(&i) {
                named[n] = i;
                n += 1;
            }
        }
        draw_boxes(cr, bw, bh, &layers, &picked, Some((&text, Named::Only(&named[..n]))), !e.live.get(), format);
        cr.restore().ok();
        if layers.is_empty() {
            cr.set_source_rgba(f64::from(text.red()), f64::from(text.green()), f64::from(text.blue()), 0.6);
            cr.set_font_size(13.0);
            cr.move_to(24.0, ht / 2.0);
            let _ = cr.show_text(tr("This scene is empty: add a screen or a window with + in the layers"));
        }
        // the guides caught while dragging (coral)
        cr.set_source_rgb(0.937, 0.635, 0.651);
        cr.set_line_width(1.0);
        for g in e.guides.borrow().iter() {
            match *g {
                Guide::V(x) => {
                    let x = (ox + x * kx).round() - 0.5;
                    cr.move_to(x, oy);
                    cr.line_to(x, oy + bh);
                }
                Guide::H(y) => {
                    let y = (oy + y * ky).round() - 0.5;
                    cr.move_to(ox, y);
                    cr.line_to(ox + bw, y);
                }
            }
            let _ = cr.stroke();
        }
        // the picked layer, or the picked group's box: its handles and its size
        let (place, shown, turned, group) = match (e.group.get(), e.layer.get()) {
            (Some(g), _) => match crate::groups::bounds(&scene, g, format) {
                Some(b) => (b, scene.group(g).is_some_and(|g| g.visible), false, true),
                None => return,
            },
            (None, Some(i)) => match scene.layers.get(i) {
                Some(l) => (l.place_in(format), scene.shows(i), l.rotation != 0.0, false),
                None => return,
            },
            _ => return,
        };
        let b = stage_rect(place, format);
        cr.set_source_rgb(0.647, 0.631, 0.886);
        if !shown {
            cr.set_dash(&[4.0, 3.0], 0.0);
            cr.rectangle(b.0 + 0.5, b.1 + 0.5, b.2 - 1.0, b.3 - 1.0);
            let _ = cr.stroke();
            cr.set_dash(&[], 0.0);
            return;
        }
        if group {
            // the box around the group's layers (each drawn as it is under it)
            cr.set_line_width(1.5);
            cr.rectangle(b.0 + 0.75, b.1 + 0.75, b.2 - 1.5, b.3 - 1.5);
            let _ = cr.stroke();
        }
        if !turned {
            for h in Handle::ALL {
                let (hx, hy) = h.at(b);
                cr.rectangle((hx - 4.0).round(), (hy - 4.0).round(), 8.0, 8.0);
                cr.set_source_rgb(0.863, 0.827, 0.827);
                let _ = cr.fill_preserve();
                cr.set_source_rgb(0.647, 0.631, 0.886);
                cr.set_line_width(1.0);
                let _ = cr.stroke();
            }
        }
        let snapped = !e.guides.borrow().is_empty();
        let size = if snapped {
            trf("{w} × {h} · snapped", &[("w", place.width.to_string()), ("h", place.height.to_string())])
        } else {
            trf("{w} × {h}", &[("w", place.width.to_string()), ("h", place.height.to_string())])
        };
        cr.set_font_size(11.0);
        let tw = cr.text_extents(&size).map(|t| t.x_advance()).unwrap_or(80.0);
        let (bw, bh) = (tw + 12.0, 17.0);
        let bx = (b.0 + b.2 - bw).clamp(0.0, (wd - bw).max(0.0));
        let by = if b.1 - bh - 9.0 >= 0.0 { b.1 - bh - 9.0 } else { (b.1 + b.3 + 9.0).min(ht - bh) };
        cr.set_source_rgb(0.937, 0.635, 0.651);
        cr.rectangle(bx, by, bw, bh);
        let _ = cr.fill();
        cr.set_source_rgb(0.110, 0.114, 0.141);
        cr.move_to(bx + 6.0, by + 12.5);
        let _ = cr.show_text(&size);
    });
    // what a drag holds (see [`DragStart`]); the collection before it
    let start: Rc<RefCell<Option<DragStart>>> = Rc::new(RefCell::new(None));
    let before: Rc<RefCell<Option<Collection>>> = Rc::new(RefCell::new(None));
    // what dragging the group `g` starts from in format `f`: its box and its layers' places
    let group_start = |s: &SceneDef, g: u32, f: Format, handle: Option<Handle>| {
        let members: Vec<(usize, Place)> = crate::groups::members(s, g).into_iter().map(|i| (i, s.layers[i].place_in(f))).collect();
        crate::groups::bounds(s, g, f).map(|b| DragStart::Group(g, b, members, handle))
    };
    let drag = gtk::GestureDrag::new();
    {
        let (e, start, before) = (ed.clone(), start.clone(), before.clone());
        drag.connect_drag_begin(move |g, x, y| {
            e.w.stage.grab_focus();
            *start.borrow_mut() = None;
            let handle = e.handle_at(x, y);
            let ctrl = g.current_event_state().contains(gdk::ModifierType::CONTROL_MASK);
            if ctrl && handle.is_none() {
                if let Some(i) = e.layer_at(x, y) {
                    e.toggle_pick(i);
                }
                return;
            }
            let (s, f) = (e.scene_def(), e.format.get());
            let what = match (handle, e.group.get(), e.layer.get()) {
                (Some(_), Some(gid), _) => group_start(&s, gid, f, handle),
                (Some(_), None, Some(i)) => s.layers.get(i).map(|l| DragStart::Layer(i, l.place_in(f), handle)),
                _ => match e.layer_at(x, y) {
                    None => {
                        if e.layer.get().is_some() || e.group.get().is_some() {
                            e.pick(None);
                        }
                        None
                    }
                    // a layer of a group picks its group, unless it is the layer picked (a double click picks it)
                    Some(i) => match s.layers[i].group.filter(|_| e.layer.get() != Some(i)) {
                        Some(gid) => {
                            if e.group.get() != Some(gid) {
                                e.pick_group(Some(gid));
                            }
                            group_start(&s, gid, f, None)
                        }
                        None => {
                            if e.layer.get() != Some(i) || e.group.get().is_some() || !e.more.borrow().is_empty() {
                                e.pick(Some(i));
                            }
                            Some(DragStart::Layer(i, s.layers[i].place_in(f), None))
                        }
                    },
                },
            };
            *start.borrow_mut() = what;
            *before.borrow_mut() = Some(e.with(|c| c.clone()));
        });
    }
    {
        let (e, start) = (ed.clone(), start.clone());
        drag.connect_drag_update(move |g, dx, dy| {
            let Some(st) = start.borrow().clone() else { return };
            if !e.editable.get() {
                return;
            }
            let state = g.current_event_state();
            let (free, centred) = (state.contains(gdk::ModifierType::SHIFT_MASK), state.contains(gdk::ModifierType::ALT_MASK));
            // the drag in the format's canvas pixels (its scale on the stage)
            let (si, format) = (e.scene.get(), e.format.get());
            let canvas = canvas_of(format);
            let (sx, sy) = stage_scale(format);
            let (cx, cy) = (dx * sx, dy * sy);
            let scene = e.scene_def();
            let guides = match st {
                DragStart::Layer(i, r, handle) => {
                    let others: Vec<Place> =
                        scene.layers.iter().enumerate().filter(|(j, _)| *j != i && scene.shows(*j)).map(|(_, l)| l.place_in(format)).collect();
                    let (place, guides) = match handle {
                        Some(h) => (resize_rect(r, h, cx, cy, free, centred, canvas), Vec::new()),
                        None => {
                            let lines = snap_lines(&others, canvas);
                            move_rect(r, cx, cy, e.snap.get().then_some(&lines), SNAP_PX * sx, canvas)
                        }
                    };
                    e.with(|c| {
                        // (a click that does not move it leaves a format it has no place of its own in as it was; a
                        // move there starts from what is shown: its automatic arrangement written first)
                        let Some(s) = c.scenes.get_mut(si) else { return };
                        let shown = s.arranged().layers.get(i).map(|l| l.place_in(format));
                        if shown.is_some_and(|p| p != place) {
                            s.arrange(format, false);
                            if let Some(l) = s.layers.get_mut(i) {
                                *l.place_mut(format) = place;
                                crate::scenes::sanitize(l);
                            }
                        }
                    });
                    guides
                }
                DragStart::Group(gid, b, members, handle) => {
                    // snapped as one box to what is not in it; each of its layers kept on the canvas
                    let others: Vec<Place> = scene
                        .layers
                        .iter()
                        .enumerate()
                        .filter(|(j, l)| l.group != Some(gid) && scene.shows(*j))
                        .map(|(_, l)| l.place_in(format))
                        .collect();
                    let (to, guides) = match handle {
                        Some(h) => (resize_rect(b, h, cx, cy, free, centred, canvas), Vec::new()),
                        None => {
                            let lines = snap_lines(&others, canvas);
                            let (moved, guides) = move_rect(b, cx, cy, e.snap.get().then_some(&lines), SNAP_PX * sx, canvas);
                            let want = (f64::from(moved.x) - f64::from(b.x), f64::from(moved.y) - f64::from(b.y));
                            let (dx, dy) = crate::groups::clamp_shift(&members, format, want.0, want.1);
                            let to = Place { x: (f64::from(b.x) + dx).round() as i32, y: (f64::from(b.y) + dy).round() as i32, ..b };
                            (to, if (dx, dy) == want { guides } else { Vec::new() })
                        }
                    };
                    e.with(|c| {
                        if let Some(s) = c.scenes.get_mut(si) {
                            s.arrange(format, false);
                            crate::groups::place_members(s, format, &members, b, to);
                        }
                    });
                    guides
                }
            };
            *e.guides.borrow_mut() = guides;
            e.w.stage.queue_draw();
        });
    }
    {
        let (e, start) = (ed.clone(), start.clone());
        drag.connect_drag_end(move |_, _, _| {
            e.guides.borrow_mut().clear();
            let was = before.borrow_mut().take();
            let f = e.format.get();
            let moved = match start.borrow_mut().take() {
                Some(DragStart::Layer(i, r, _)) => e.layers().get(i).map(|l| l.place_in(f)).is_some_and(|p| p != r),
                Some(DragStart::Group(g, b, _, _)) => crate::groups::bounds(&e.scene_def(), g, f).is_some_and(|now| now != b),
                None => false,
            };
            if let (true, Some(was)) = (moved && e.editable.get(), was) {
                e.push_undo(was);
                e.keep();
                return;
            }
            e.w.stage.queue_draw();
        });
    }
    w.stage.add_controller(drag);
    // a double click on a layer of a group picks that layer (it then moves alone)
    let click = gtk::GestureClick::new();
    {
        let (e, start) = (ed.clone(), start.clone());
        click.connect_pressed(move |_, n, x, y| {
            if n != 2 {
                return;
            }
            if let Some(i) = e.layer_at(x, y) {
                e.pick(Some(i));
                let f = e.format.get();
                *start.borrow_mut() = e.layers().get(i).map(|l| DragStart::Layer(i, l.place_in(f), None));
            }
        });
    }
    w.stage.add_controller(click);
    // the layer under the pointer: its name is written while it is there
    let motion = gtk::EventControllerMotion::new();
    let e = ed.clone();
    motion.connect_motion(move |_, x, y| {
        let now = e.layer_at(x, y);
        if e.hovered.replace(now) != now {
            e.w.stage.queue_draw();
        }
    });
    let e = ed.clone();
    motion.connect_leave(move |_| {
        if e.hovered.take().is_some() {
            e.w.stage.queue_draw();
        }
    });
    w.stage.add_controller(motion);
}

/// The page's rules.
pub const CSS: &str = r#"
.ed-row { border-radius: 4px; }
.ed-stage { padding-top: 16px; }
.ed-row:hover { background: alpha(@k_raised, 0.5); }
.ed-row.on { background: alpha(@k_accent, 0.16); }
.ed-row.hidden label { color: @k_muted; }
button.ed-eye { padding: 0; min-width: 14px; min-height: 14px; background: transparent; border: none; box-shadow: none; }
.segmented.ed-seg { padding: 1px 2px; background: @k_sunken; }
.segmented.ed-seg button { min-height: 24px; padding: 0 10px; font-size: 11px; }
.ed-tool { min-height: 30px; padding: 0 10px; background: @k_surface; border: 1px solid @k_border; border-radius: 4px; }
.ed-chip { min-height: 32px; padding: 0 8px; background: @k_control2; border-radius: 4px; }
button.ed-undo { min-height: 32px; padding: 0 10px; }
menubutton.ed-scene-menu > button, menubutton.ed-add > button { padding: 2px; min-height: 0; min-width: 0; }
menubutton.ed-add-filter > button { min-height: 28px; padding: 0 10px; }
.dir-side entry.ed-field { min-height: 28px; padding: 0 10px; background: @k_field; border: 1px solid @k_border; border-radius: 4px; box-shadow: none; }
.dir-side entry.ed-field.refused, .dir-side entry.ed-field.refused:focus-within { border-color: @k_coral; outline-color: @k_coral; }
menubutton.ed-add-filter > button { background: transparent; border: none; box-shadow: none; }
.ed-filter { padding: 0 12px; background: @k_surface; border: 1px solid @k_border; border-radius: 6px; }
.ed-spec { padding: 14px; background: @k_surface; border: 1px solid @k_border; border-radius: 6px; }
.ed-layers { padding-right: 7px; }
.ed-problem { padding: 8px 12px; background: alpha(@k_surface, 0.94); border: 1px solid @k_coral; border-radius: 4px; color: @k_text; }
"#;

#[cfg(test)]
mod tests {
    use super::*;

    /// A cropped layer keeps the crop's shape, the largest that fits where its kind goes, centred there.
    #[test]
    fn a_shape_is_fitted_and_centred() {
        let full = Place { x: 0, y: 0, width: 1920, height: 1080 };
        // a 4:3 area in the 16:9 canvas: the whole height, centred across
        assert_eq!(fit_shape(full, 800, 600), Place { x: 240, y: 0, width: 1440, height: 1080 });
        // a wide strip: the whole width, centred down
        assert_eq!(fit_shape(full, 1000, 100), Place { x: 0, y: 444, width: 1920, height: 192 });
        // already the place's shape: the place itself
        assert_eq!(fit_shape(full, 1280, 720), full);
        // in a corner box: inside it, never past it
        let corner = Place { x: 1392, y: 760, width: 480, height: 270 };
        let f = fit_shape(corner, 300, 600);
        assert_eq!(f, Place { x: 1392 + 172, y: 760, width: 135, height: 270 });
        // a shape of nothing leaves the place as it is
        assert_eq!(fit_shape(corner, 0, 600), corner);
    }

    #[test]
    fn the_stage_maps_to_the_canvas_and_a_moved_layer_stays_on_it() {
        assert_eq!(stage_to_canvas_in(Format::Landscape, 758.0, 426.0), (1920.0, 1080.0));
        assert_eq!(stage_to_canvas_in(Format::Landscape, 379.0, 213.0), (960.0, 540.0));
        // 9:16 and 1:1 stand in the middle of the stage, their whole height on it
        let (ox, oy, w, h, k) = fit_box(STAGE.0, STAGE.1, Format::Vertical);
        assert_eq!((oy, h), (0.0, 426.0));
        assert!((w - 239.625).abs() < 1e-9 && (ox - (758.0 - 239.625) / 2.0).abs() < 1e-9);
        let (x, y) = stage_to_canvas_in(Format::Vertical, ox + w, 426.0);
        assert!((x - 1080.0).abs() < 1e-9 && (y - 1920.0).abs() < 1e-9);
        assert!((k - 426.0 / 1920.0).abs() < 1e-12);
        let (ox, _, w, _, _) = fit_box(STAGE.0, STAGE.1, Format::Square);
        assert_eq!((ox, w), (166.0, 426.0));
        // a layer moved in 9:16 stays on its canvas, not the 16:9 one
        let r = Place { x: 100, y: 100, width: 480, height: 270 };
        assert_eq!(move_rect(r, 5000.0, 5000.0, None, 0.0, crate::scenes::canvas_of(Format::Vertical)).0, Place { x: 1080 - 120, y: 1853, ..r });
        let r = Place { x: 100, y: 100, width: 480, height: 270 };
        assert_eq!(move_rect(r, 50.0, -20.0, None, 0.0, CANVAS).0, Place { x: 150, y: 80, ..r });
        // far to the left or up: a quarter of it stays on the canvas, as far to the right or down does (symmetric)
        assert_eq!(move_rect(r, -5000.0, -5000.0, None, 0.0, CANVAS).0, Place { x: 120 - 480, y: 67 - 270, ..r });
        // far to the right: a quarter of it stays on the canvas
        assert_eq!(move_rect(r, 5000.0, 5000.0, None, 0.0, CANVAS).0, Place { x: 1920 - 120, y: (1080.0f64 - 270.0 * 0.25).round() as i32, ..r });
    }

    #[test]
    fn a_moved_layer_snaps_to_the_margin_the_centre_and_the_other_layers() {
        let r = Place { x: 100, y: 100, width: 480, height: 270 };
        let lines = snap_lines(&[Place { x: 1000, y: 600, width: 200, height: 100 }], CANVAS);
        // its right edge 10 px short of the safe margin (1920 − 24): caught there
        let (m, g) = move_rect(r, 1896.0 - 580.0 - 10.0, 0.0, Some(&lines), 20.0, CANVAS);
        assert_eq!(m.right(), 1896);
        assert_eq!(g, vec![Guide::V(1896.0)]);
        // its centre near the canvas' centre: caught there, both ways
        let (m, g) = move_rect(r, 960.0 - 340.0 + 5.0, 540.0 - 235.0 - 6.0, Some(&lines), 20.0, CANVAS);
        assert_eq!((m.x + m.width as i32 / 2, m.y + m.height as i32 / 2), (960, 540));
        assert_eq!(g, vec![Guide::V(960.0), Guide::H(540.0)]);
        // its top near another layer's bottom (700)
        let (m, _) = move_rect(r, 0.0, 700.0 - 100.0 + 4.0, Some(&lines), 20.0, CANVAS);
        assert_eq!(m.y, 700);
        // far from everything: no guide; snapping off: none either
        assert!(move_rect(r, 37.0, 0.0, Some(&lines), 20.0, CANVAS).1.is_empty());
        assert!(move_rect(r, 1896.0 - 580.0 - 10.0, 0.0, None, 20.0, CANVAS).1.is_empty());
    }

    /// The critic: a layer could not pass the left or the top edge (unsigned places) but could go 3/4 past the right and
    /// the bottom. Now, in every format, moved far past each edge it keeps the same part on the canvas (a quarter of it)
    /// on every side; resized from each handle far out it stops as far out on the left and top as on the right and
    /// bottom; and what moving or resizing gives is kept as it is (sanitize, the engine's check).
    #[test]
    fn every_edge_of_every_format_is_passed_alike() {
        for f in Format::ALL {
            let c = canvas_of(f);
            let r = Place { x: 100, y: 100, width: 480, height: 270 };
            let (kw, kh) = (120i64, 67i64);
            let left = move_rect(r, -9000.0, 0.0, None, 0.0, c).0;
            let right = move_rect(r, 9000.0, 0.0, None, 0.0, c).0;
            let up = move_rect(r, 0.0, -9000.0, None, 0.0, c).0;
            let down = move_rect(r, 0.0, 9000.0, None, 0.0, c).0;
            // the part on the canvas: the same on each side
            assert_eq!(left.right(), kw, "{f:?} left");
            assert_eq!(i64::from(c.0) - i64::from(right.x), kw, "{f:?} right");
            assert_eq!(up.bottom(), kh, "{f:?} up");
            assert_eq!(i64::from(c.1) - i64::from(down.y), kh, "{f:?} down");
            for p in [left, right, up, down] {
                assert!(cast_core::formats::place_fits(p, c), "{f:?} {p:?}");
                let mut l = full(SceneSource::Monitor { connector: "DP-1".into() });
                *l.place_mut(f) = p;
                crate::scenes::sanitize(&mut l);
                assert_eq!(l.place_in(f), p, "{f:?}: kept as moved");
            }
            // a handle dragged far out: as far past the left and top as past the right and bottom (free, so each
            // axis alone)
            let at = Place { x: 300, y: 300, width: 400, height: 200 };
            let l = resize_rect(at, Handle::Left, -9000.0, 0.0, true, false, c);
            let rr = resize_rect(Place { x: i32::try_from(c.0).unwrap() - 700, ..at }, Handle::Right, 9000.0, 0.0, true, false, c);
            assert_eq!(l.x.min(0), 0, "{f:?}: the left edge stops at the canvas' edge, as the right one does");
            assert_eq!(rr.right().max(i64::from(c.0)), i64::from(c.0));
            // one already hanging off the left keeps hanging there when resized from the right, and may grow back
            let off = Place { x: -200, y: 100, width: 400, height: 200 };
            let g = resize_rect(off, Handle::Right, 100.0, 0.0, true, false, c);
            assert_eq!((g.x, g.width), (-200, 500));
            let s = resize_rect(off, Handle::Left, -100.0, 0.0, true, false, c);
            assert_eq!((s.x, s.right()), (-200, 200), "no farther out than it already was");
        }
    }

    #[test]
    fn resizing_keeps_the_proportion_frees_it_and_grows_from_the_centre() {
        let r = Place { x: 100, y: 100, width: 400, height: 200 };
        // bottom-right corner: wider by 100, the proportion kept (2:1)
        assert_eq!(resize_rect(r, Handle::BottomRight, 100.0, 0.0, false, false, CANVAS), Place { x: 100, y: 100, width: 500, height: 250 });
        // with Shift: only what was dragged
        assert_eq!(resize_rect(r, Handle::BottomRight, 100.0, 0.0, true, false, CANVAS), Place { x: 100, y: 100, width: 500, height: 200 });
        // the top-left corner: the bottom-right one stays
        assert_eq!(resize_rect(r, Handle::TopLeft, -40.0, 0.0, false, false, CANVAS), Place { x: 60, y: 80, width: 440, height: 220 });
        // an edge keeps the proportion too (the critic squashed a person to 1118 × 324 with the side handle): the
        // other axis follows around its middle
        assert_eq!(resize_rect(r, Handle::Right, 50.0, 30.0, false, false, CANVAS), Place { x: 100, y: 88, width: 450, height: 225 });
        assert_eq!(resize_rect(r, Handle::Bottom, 0.0, -50.0, false, false, CANVAS), Place { x: 150, y: 100, width: 300, height: 150 });
        // with Shift, an edge changes one side only
        assert_eq!(resize_rect(r, Handle::Right, 50.0, 30.0, true, false, CANVAS), Place { x: 100, y: 100, width: 450, height: 200 });
        // Alt: both sides, around the centre (the proportion kept; with Shift, one axis)
        assert_eq!(resize_rect(r, Handle::Right, 50.0, 0.0, false, true, CANVAS), Place { x: 50, y: 75, width: 500, height: 250 });
        assert_eq!(resize_rect(r, Handle::Right, 50.0, 0.0, true, true, CANVAS), Place { x: 50, y: 100, width: 500, height: 200 });
        // against the canvas' top, the other axis grows from the side with room (down), the proportion still kept
        let top = Place { x: 100, y: 0, width: 400, height: 200 };
        assert_eq!(resize_rect(top, Handle::Right, 100.0, 0.0, false, false, CANVAS), Place { x: 100, y: 0, width: 500, height: 250 });
        // never smaller than 16 px, never left of the canvas
        assert_eq!(resize_rect(r, Handle::Right, -1000.0, 0.0, true, false, CANVAS).width, 16);
        let l = resize_rect(r, Handle::Left, -500.0, 0.0, true, false, CANVAS);
        assert_eq!((i64::from(l.x), l.right()), (0, 500));
    }

    #[test]
    fn resizing_from_any_handle_never_passes_the_other_side_nor_leaves_the_canvas() {
        let r = Place { x: 100, y: 100, width: 400, height: 200 };
        // the left handle dragged far past the right edge: 16 px wide, its right edge where it was (the critic's
        // case made x 2026, a place the engine refuses)
        assert_eq!(resize_rect(r, Handle::Left, 3000.0, 0.0, true, false, CANVAS), Place { x: 484, y: 100, width: 16, height: 200 });
        assert_eq!(resize_rect(r, Handle::Top, 0.0, 3000.0, true, false, CANVAS), Place { x: 100, y: 284, width: 400, height: 16 });
        assert_eq!(resize_rect(r, Handle::Right, -3000.0, 0.0, true, false, CANVAS), Place { x: 100, y: 100, width: 16, height: 200 });
        assert_eq!(resize_rect(r, Handle::Bottom, 0.0, -3000.0, true, false, CANVAS), Place { x: 100, y: 100, width: 400, height: 16 });
        // a corner past the opposite one, the proportion kept: as small as it goes (2:1, 16 px tall)
        assert_eq!(resize_rect(r, Handle::TopLeft, 3000.0, 3000.0, false, false, CANVAS), Place { x: 468, y: 284, width: 32, height: 16 });
        assert_eq!(resize_rect(r, Handle::BottomRight, -3000.0, -3000.0, false, false, CANVAS), Place { x: 100, y: 100, width: 32, height: 16 });
        assert_eq!(resize_rect(r, Handle::TopRight, -3000.0, 3000.0, false, false, CANVAS), Place { x: 100, y: 284, width: 32, height: 16 });
        assert_eq!(resize_rect(r, Handle::BottomLeft, 3000.0, -3000.0, false, false, CANVAS), Place { x: 468, y: 100, width: 32, height: 16 });
        // far out: stopped at the canvas' edges (the proportion kept: the right edge reaches it first)
        assert_eq!(resize_rect(r, Handle::BottomRight, 5000.0, 0.0, false, false, CANVAS), Place { x: 100, y: 100, width: 1820, height: 910 });
        assert_eq!(resize_rect(r, Handle::TopLeft, -5000.0, -5000.0, true, false, CANVAS), Place { x: 0, y: 0, width: 500, height: 300 });
        assert_eq!(resize_rect(r, Handle::Right, 5000.0, 0.0, true, false, CANVAS).width, 1820);
        // Alt near the left edge: both sides grow as far as the nearer edge lets them
        let near = Place { x: 10, y: 100, width: 400, height: 200 };
        assert_eq!(resize_rect(near, Handle::Right, 500.0, 0.0, false, true, CANVAS), Place { x: 0, y: 95, width: 420, height: 210 });
        assert_eq!(resize_rect(near, Handle::Right, 500.0, 0.0, true, true, CANVAS), Place { x: 0, y: 100, width: 420, height: 200 });
        // a layer hanging off the right: a quarter of it stays on the canvas, its right edge never goes farther out
        let off = Place { x: 1700, y: 100, width: 480, height: 270 };
        assert_eq!(resize_rect(off, Handle::Left, 200.0, 0.0, true, false, CANVAS), Place { x: 1833, y: 100, width: 347, height: 270 });
        assert_eq!(resize_rect(off, Handle::Right, 300.0, 0.0, true, false, CANVAS).width, 480);
        // every handle, every way, with and without Shift and Alt: always a place the engine takes, the side that
        // stays exactly where it was
        let starts = [r, near, off, Place { x: 0, y: 0, width: 1920, height: 1080 }, Place { x: 1900, y: 1060, width: 16, height: 16 }];
        for s in starts {
            for h in Handle::ALL {
                for (free, centred) in [(false, false), (true, false), (false, true), (true, true)] {
                    for dx in (-5000..=5000).step_by(250) {
                        for dy in [-4000.0, -333.0, 0.0, 47.0, 4000.0] {
                            let n = resize_rect(s, h, f64::from(dx), dy, free, centred, CANVAS);
                            let what = format!("{s:?} {h:?} {dx} {dy} free {free} centred {centred} -> {n:?}");
                            assert!(n.x < CANVAS.0 as i32 && n.y < CANVAS.1 as i32 && n.right() > 0 && n.bottom() > 0, "on the canvas: {what}");
                            assert!(n.width >= 16 && n.height >= 16, "not smaller than 16 px: {what}");
                            assert!(n.width <= CANVAS.0 * 4 && n.height <= CANVAS.1 * 4, "{what}");
                            // what is kept is what was dragged (keeping it never moves it)
                            let mut l = full(SceneSource::Monitor { connector: "DP-1".into() });
                            l.place = n;
                            crate::scenes::sanitize(&mut l);
                            assert_eq!(l.place, n, "kept as dragged: {what}");
                            let (sx, sy) = h.sides();
                            if !centred {
                                for (side, a0, l0, a, l) in [(sx, s.x, s.width, n.x, n.width), (sy, s.y, s.height, n.y, n.height)] {
                                    match side {
                                        0 if free => assert_eq!((a, l), (a0, l0), "an edge handle with Shift leaves the other axis: {what}"),
                                        0 => {}
                                        1 => assert_eq!(a, a0, "the near side stays: {what}"),
                                        _ => assert_eq!(i64::from(a) + i64::from(l), i64::from(a0) + i64::from(l0), "the far side stays: {what}"),
                                    }
                                }
                            }
                            // the proportion kept from every handle without Shift (to a pixel, and as far as the canvas
                            // and the 16 px least side let it)
                            if !free && n.width > 16 && n.height > 16 {
                                let (r0, r1) = (f64::from(s.width) / f64::from(s.height), f64::from(n.width) / f64::from(n.height));
                                let tol = r0 * (1.0 / f64::from(n.width) + 1.0 / f64::from(n.height)) + 1e-9;
                                assert!((r0 - r1).abs() <= tol, "the proportion kept: {what}");
                            }
                        }
                    }
                }
            }
        }
    }

    #[test]
    fn each_format_is_on_screen_once_whichever_the_stage_edits() {
        for edited in Format::ALL {
            let mut shown = vec![edited, side_format(edited, 0), side_format(edited, 1)];
            shown.sort();
            assert_eq!(shown, Format::ALL, "{edited:?}");
        }
        // the panels keep their own shapes: 9:16 in the tall one, 1:1 in the square one, 16:9 in the one it replaced
        assert_eq!((side_format(Format::Landscape, 0), side_format(Format::Landscape, 1)), (Format::Vertical, Format::Square));
        assert_eq!((side_format(Format::Vertical, 0), side_format(Format::Vertical, 1)), (Format::Landscape, Format::Square));
        assert_eq!((side_format(Format::Square, 0), side_format(Format::Square, 1)), (Format::Vertical, Format::Landscape));
    }

    #[test]
    fn a_turned_layer_is_hit_where_it_is_drawn() {
        let mut l = full(SceneSource::Monitor { connector: "DP-1".into() });
        l.place = Place { x: 800, y: 440, width: 320, height: 200 };
        assert!(hits(&l, Format::Landscape, 960.0, 540.0) && hits(&l, Format::Landscape, 1110.0, 540.0));
        l.rotation = 90.0;
        // turned a quarter: 200 wide and 320 tall around the same centre
        assert!(!hits(&l, Format::Landscape, 1110.0, 540.0));
        assert!(hits(&l, Format::Landscape, 960.0, 690.0));
    }

    #[test]
    fn a_field_keeps_only_what_the_person_typed_and_never_on_another_layer() {
        // the window layer's X shows 1408; the person only focuses it, picks another layer and leaves the field
        let mut f = FieldState::default();
        assert!(f.show(1408.0, false));
        assert!(f.show(0.0, true), "another layer: the field shows its value");
        assert!(!f.dirty, "nothing typed: leaving the field keeps nothing");
        // typed for one layer: a refresh of the same layer keeps the text, and Enter keeps the value
        f.typed();
        assert!(!f.show(0.0, false), "what is being typed is not overwritten by a refresh");
        assert_eq!(f.keep(Some(500.4), 0.0, 1919.0), Some(500.0));
        assert!(!f.dirty);
        // typed, then another layer is shown before it was kept: dropped, never kept on that one
        f.typed();
        assert!(f.show(1408.0, true));
        assert!(!f.dirty);
        // the same value again, or no number: nothing to apply; out of range: brought in
        assert_eq!(f.keep(Some(1408.0), 0.0, 1919.0), None);
        assert_eq!(f.keep(None, 0.0, 1919.0), None);
        assert_eq!(f.keep(Some(5000.0), 0.0, 1919.0), Some(1919.0));
    }

    /// [`the_editor_answers_its_keys_and_says_what_it_cannot`] on every run of the tests, on a private display.
    #[test]
    fn the_editor_on_a_private_display() {
        crate::on_private_display("scene_editor::tests::the_editor_answers_its_keys_and_says_what_it_cannot");
    }

    fn settle() {
        let ctx = glib::MainContext::default();
        let end = std::time::Instant::now() + std::time::Duration::from_millis(200);
        while std::time::Instant::now() < end {
            ctx.iteration(false);
        }
    }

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

    /// `key` with `state` pressed where `w`'s key controllers hear it.
    fn press(w: &impl IsA<gtk::Widget>, key: gdk::Key, state: gdk::ModifierType) {
        use gtk::glib::translate::IntoGlib;
        for c in w.observe_controllers().into_iter().flatten().filter_map(|c| c.downcast::<gtk::EventControllerKey>().ok()) {
            let _: bool = c.emit_by_name("key-pressed", &[&key.into_glib(), &0u32, &state]);
        }
    }

    /// The editor opens on the scene on the air; its commands are heard anywhere on its page (undo, redo); the safe
    /// scene follows its scene renamed (and back with an undo); no layer picked, no field shows another layer's; a
    /// full scene has no "+" and says why; the name tag's Tab goes to the subtitle and Enter keeps both.
    #[test]
    #[ignore = "needs a display (headless: xvfb-run -a)"]
    fn the_editor_answers_its_keys_and_says_what_it_cannot() {
        crate::on_gtk(|| {
            let dir = cast_core::testing::path("kalango-cast-app-editor-keys");
            let _ = std::fs::create_dir_all(&dir);
            crate::settings::keep_in(dir.join("ajustes.json"));
            let scenes = Rc::new(RefCell::new(crate::scenes::Scenes::default()));
            {
                let mut sc = scenes.borrow_mut();
                let c = sc.collection(Profile::Work, || None);
                let one = |n: &str| SceneDef::new(n, vec![full(SceneSource::NameTag { title: n.into(), subtitle: String::new() })]);
                c.scenes = vec![one("Tela"), one("Cena 2")];
                c.selected = 1;
            }
            let saver = crate::scenes::Saver::new(scenes.clone(), dir.join("cenas.json"), true);
            let (page, ed) = page(scenes.clone(), saver);
            let window = gtk::Window::builder().default_width(1500).default_height(900).child(&page).build();
            window.present();
            ed.set_context(Profile::Work, &SourceList::default(), true);
            settle();
            // the scene on the air, not the first one
            assert_eq!(ed.scene_index(), 1, "the editor opens on the scene on the air");
            // the safe scene follows its scene renamed; an undo takes it back
            let key = crate::scenes::profile_key(Profile::Work).to_string();
            crate::settings::change(|p| {
                p.safe_scene.insert(key.clone(), "Cena 2".into());
            });
            ed.change(|c| {
                c.scenes[1].name = "Entrevista".into();
                true
            });
            assert_eq!(crate::settings::prefs().safe_scene_of(Profile::Work), Some("Entrevista"));
            // Ctrl+Z on the page (the focus nowhere on the stage) undoes; Ctrl+Shift+Z and Ctrl+Y redo
            let ctrl = gdk::ModifierType::CONTROL_MASK;
            press(&page, gdk::Key::z, ctrl);
            settle();
            assert_eq!(ed.scene_def().name, "Cena 2");
            assert_eq!(crate::settings::prefs().safe_scene_of(Profile::Work), Some("Cena 2"), "back with the undo");
            assert!(ed.w.redo.is_sensitive());
            press(&page, gdk::Key::Z, ctrl | gdk::ModifierType::SHIFT_MASK);
            settle();
            assert_eq!(ed.scene_def().name, "Entrevista", "redone");
            press(&page, gdk::Key::z, ctrl);
            press(&page, gdk::Key::y, ctrl);
            settle();
            assert_eq!(ed.scene_def().name, "Entrevista", "Ctrl+Y redoes too");
            assert!(!ed.w.redo.is_sensitive(), "nothing more to redo");
            // a layer with an ellipse, then none picked: no field shows its values
            ed.pick(Some(0));
            ed.w.masks[1].emit_clicked();
            settle();
            assert!(matches!(ed.layers()[0].mask, Mask::Ellipse { .. }));
            ed.pick(None);
            settle();
            assert!(ed.w.masks.iter().all(|m| !m.is_active()), "no mask of the layer picked before");
            assert!(!ed.w.anchor.is_child_visible(), "no anchor of the layer picked before");
            // a full scene: no "+", and the column says why
            assert!(ed.w.add_menu.is_visible());
            for i in 1..MAX_LAYERS {
                ed.add_layer(SceneSource::NameTag { title: format!("n{i}"), subtitle: String::new() });
            }
            settle();
            assert_eq!(ed.layers().len(), MAX_LAYERS);
            assert!(!ed.w.add_menu.is_visible(), "no + on a full scene");
            assert!(ed.w.layers_note.label().contains(&MAX_LAYERS.to_string()), "{}", ed.w.layers_note.label());
            // Delete with the focus on the page removes the picked layer
            ed.pick(Some(MAX_LAYERS - 1));
            press(&page, gdk::Key::Delete, gdk::ModifierType::empty());
            settle();
            assert_eq!(ed.layers().len(), MAX_LAYERS - 1);
            assert!(ed.w.add_menu.is_visible());
            // the name tag: Tab from the name goes to the subtitle (it keeps what is typed), Enter keeps both
            let got: Rc<RefCell<Option<(String, String)>>> = Rc::default();
            let g2 = got.clone();
            let pop = tag_popover(tr("Name"), tr("Subtitle"), "", "", move |t, s| *g2.borrow_mut() = Some((t, s)));
            ed.popup_by_add(&pop);
            settle();
            let entries: Vec<gtk::Entry> = all(pop.upcast_ref()).into_iter().filter_map(|w| w.downcast::<gtk::Entry>().ok()).collect();
            assert_eq!(entries.len(), 2);
            entries[0].grab_focus();
            entries[0].set_text("Ana");
            press(&pop, gdk::Key::Tab, gdk::ModifierType::empty());
            settle();
            let focus = gtk::prelude::RootExt::focus(&window).expect("a focus");
            assert!(focus.is_ancestor(&entries[1]), "Tab goes to the subtitle, not to {focus:?}");
            entries[1].set_text("Convidada");
            entries[1].emit_activate();
            settle();
            assert_eq!(got.borrow().clone(), Some(("Ana".to_string(), "Convidada".to_string())));
            window.destroy();
            let _ = std::fs::remove_dir_all(&dir);
        });
    }

    /// The safe scene follows its scene renamed, and only then (a scene added or removed, another renamed: not).
    #[test]
    fn the_safe_scene_follows_its_scene_renamed() {
        let base = crate::scenes::Scenes::default().collection(Profile::Work, || None).clone();
        let col = |names: &[&str]| Collection {
            scenes: names.iter().map(|n| SceneDef::new(*n, vec![full(SceneSource::Monitor { connector: "DP-1".into() })])).collect(),
            ..base.clone()
        };
        let before = col(&["Tela", "Cena 2", "Pausa"]);
        assert_eq!(renamed("Cena 2", &before, &col(&["Tela", "Entrevista", "Pausa"])).as_deref(), Some("Entrevista"));
        assert_eq!(renamed("Cena 2", &before, &col(&["Tela", "Cena 2", "Intervalo"])), None, "another one renamed");
        assert_eq!(renamed("Cena 2", &before, &col(&["Tela", "Pausa"])), None, "removed: no other takes its place");
        assert_eq!(renamed("Cena 2", &before, &col(&["Tela", "Entrevista", "Pausa", "Cena 2"])), None);
        assert_eq!(renamed("Nada", &before, &col(&["Tela", "Entrevista", "Pausa"])), None);
    }

    /// A new picture goes at its own size, centred; a larger one fitted into the canvas; an unknown one fills it.
    #[test]
    fn a_new_picture_shows_at_its_size_on_top() {
        let fmt = gtk::gdk_pixbuf::Pixbuf::formats().into_iter().next().expect("a picture format");
        let small = picture_place(Some((fmt.clone(), 400, 200)));
        assert_eq!((small.width, small.height), (400, 200));
        assert_eq!((small.x, small.y), ((CANVAS.0 as i32 - 400) / 2, (CANVAS.1 as i32 - 200) / 2));
        let large = picture_place(Some((fmt, 3840, 2160)));
        assert_eq!(large, Placement::Full.rect());
        assert_eq!(picture_place(None), Placement::Full.rect());
    }

    /// The commands of the editor's keys, whichever widget of its page has the focus.
    #[test]
    fn the_editors_keys_are_its_commands() {
        let (ctrl, shift) = (gdk::ModifierType::CONTROL_MASK, gdk::ModifierType::SHIFT_MASK);
        assert_eq!(editor_command(gdk::Key::z, ctrl), Some(Command::Undo));
        assert_eq!(editor_command(gdk::Key::Z, ctrl | shift), Some(Command::Redo));
        assert_eq!(editor_command(gdk::Key::y, ctrl), Some(Command::Redo));
        assert_eq!(editor_command(gdk::Key::g, ctrl), Some(Command::Group));
        assert_eq!(editor_command(gdk::Key::G, ctrl | shift), Some(Command::Ungroup));
        assert_eq!(editor_command(gdk::Key::Up, ctrl), Some(Command::LayerUp));
        assert_eq!(editor_command(gdk::Key::Down, ctrl), Some(Command::LayerDown));
        assert_eq!(editor_command(gdk::Key::Delete, gdk::ModifierType::empty()), Some(Command::Remove));
        assert_eq!(editor_command(gdk::Key::Up, gdk::ModifierType::empty()), None, "the arrows nudge on the stage");
        assert_eq!(editor_command(gdk::Key::z, gdk::ModifierType::empty()), None);
        assert_eq!(editor_command(gdk::Key::z, ctrl | gdk::ModifierType::ALT_MASK), None);
    }

    #[test]
    fn a_slider_dragged_or_a_key_held_is_one_undo_step() {
        let t = std::time::Instant::now();
        let at = |ms: u64| t + std::time::Duration::from_millis(ms);
        let step = |g: Gesture, layer: usize, ms: u64| Some((g, Profile::Work, 0, (Some(layer), None), Format::Landscape, at(ms)));
        // the steps of a slider, each soon after the one before: one gesture
        assert!(continues(step(Gesture::Feather, 1, 0), step(Gesture::Feather, 1, 16)));
        assert!(continues(step(Gesture::Feather, 1, 700), step(Gesture::Feather, 1, 1400)), "however long, while it moves");
        // a pause, another slider, another layer, or a change that is no gesture: a new step
        assert!(!continues(step(Gesture::Feather, 1, 0), step(Gesture::Feather, 1, 900)));
        assert!(!continues(step(Gesture::Feather, 1, 0), step(Gesture::Contrast, 1, 10)));
        assert!(!continues(step(Gesture::Nudge, 1, 0), step(Gesture::Nudge, 2, 10)));
        assert!(!continues(step(Gesture::Field(0), 1, 0), step(Gesture::Field(1), 1, 10)));
        assert!(!continues(None, step(Gesture::Nudge, 1, 0)));
        assert!(!continues(step(Gesture::Nudge, 1, 0), None));
        // the same nudge in another format is another step (each format's place is undone on its own)
        let other = Some((Gesture::Nudge, Profile::Work, 0, (Some(1), None), Format::Vertical, at(10)));
        assert!(!continues(step(Gesture::Nudge, 1, 0), other));
        // a group's nudges are one gesture; another group's, or its layer's, another
        let group = |g: u32, ms: u64| Some((Gesture::Nudge, Profile::Work, 0, (None, Some(g)), Format::Landscape, at(ms)));
        assert!(continues(group(1, 0), group(1, 30)));
        assert!(!continues(group(1, 0), group(2, 30)));
        assert!(!continues(group(1, 0), step(Gesture::Nudge, 1, 30)));
    }

    /// The layers column as the design draws it: a group's row over its layers, indented; folded, its layers are not
    /// listed; a row's name reads back as what it is.
    #[test]
    fn a_groups_row_stands_over_its_layers_and_folds_them() {
        let layers = (0..4).map(|i| SceneLayer { name: Some(format!("L{i}")), ..full(SceneSource::Monitor { connector: "DP-1".into() }) }).collect();
        let mut s = SceneDef::new("S", layers);
        let g = crate::groups::group(&mut s, &[1, 2], "Grupo · Tela".into()).unwrap();
        assert_eq!(rows(&s), [(Row::Layer(3), false), (Row::Group(g), false), (Row::Layer(2), true), (Row::Layer(1), true), (Row::Layer(0), false)]);
        s.groups[0].collapsed = true;
        assert_eq!(rows(&s), [(Row::Layer(3), false), (Row::Group(g), false), (Row::Layer(0), false)]);
        assert_eq!((parse_row("l12"), parse_row("g3"), parse_row("x1"), parse_row("")), (Some(Row::Layer(12)), Some(Row::Group(3)), None, None));
    }

    #[test]
    fn numbers_read_and_write_as_the_design_writes_them() {
        assert_eq!(grouped(1484), "1.484");
        assert_eq!(grouped(812), "812");
        assert_eq!(grouped(1_234_567), "1.234.567");
        assert_eq!(grouped(-4), "−4");
        assert_eq!(parse_number("1.484 px"), Some(1484.0));
        assert_eq!(parse_number("−12°"), Some(-12.0));
        assert_eq!(parse_number("px"), None);
        // what people type: the decimal comma (pt-BR), a decimal point, grouped thousands with decimals, a sign
        assert_eq!(parse_number("1,5"), Some(1.5), "the comma is the decimal point, never dropped (it gave 15)");
        assert_eq!(parse_number("1.5"), Some(1.5));
        assert_eq!(parse_number("12.345.678"), Some(12_345_678.0));
        assert_eq!(parse_number("1.484,25 px"), Some(1484.25));
        assert_eq!(parse_number(" -3 px"), Some(-3.0));
        assert_eq!(parse_number("+7°"), Some(7.0));
        assert_eq!(parse_number("75 %"), Some(75.0));
        // anything else is no number: nothing typed is dropped to make one ("1e3" gave 13)
        for bad in ["1e3", "1,5,2", "12a", "1.484.5", "1..5", ",5", "1,", "--2", "1 2", "", "°", "0x10", "١٢"] {
            assert_eq!(parse_number(bad), None, "{bad:?}");
        }
        assert_eq!(signed(6.0), "+6");
        assert_eq!(signed(-4.0), "−4");
        assert_eq!(arrow(90.0), "↓");
        assert_eq!(arrow(0.0), "→");
    }

    /// The critic's stage: two full-canvas layers wrote their names in the same corner, one over the other. Names that
    /// would meet are stacked a line apart; ones far apart stay in their corners; a box too short for its name
    /// lower down gets none (its box still shows).
    #[test]
    fn names_on_a_drawing_never_overlap() {
        let full = (0.0, 0.0, 640.0, 360.0);
        let spots = name_spots::<8>(&[full, full, full], &[90.0, 120.0, 60.0]);
        let ys: Vec<f64> = spots.iter().take(3).map(|s| s.expect("written").1).collect();
        assert_eq!(ys, [17.0, 17.0 + NAME_LINE, 17.0 + 2.0 * NAME_LINE], "stacked");
        assert!(spots.iter().all(|s| s.is_none_or(|(x, _)| x == 8.0)));
        // a corner box away from the full one: its name in its own corner
        let spots = name_spots::<8>(&[full, (400.0, 240.0, 240.0, 120.0)], &[90.0, 90.0]);
        assert_eq!(spots[1], Some((408.0, 257.0)));
        // two names side by side on the same line do not meet: both stay
        let spots = name_spots::<8>(&[(0.0, 0.0, 300.0, 100.0), (320.0, 0.0, 300.0, 100.0)], &[90.0, 90.0]);
        assert_eq!((spots[0].unwrap().1, spots[1].unwrap().1), (17.0, 17.0));
        // a thin bar under a name already there: no room lower down, so no name
        let spots = name_spots::<8>(&[(0.0, 0.0, 640.0, 360.0), (0.0, 0.0, 640.0, 20.0)], &[90.0, 90.0]);
        assert_eq!(spots[1], None);
    }
}
