//! Kalango Cast's own colour picker: the design's colours at a click, any other by its shade, hue and transparency or by
//! its code, all in one place (never a dialog of GTK's).

use std::cell::{Cell, RefCell};
use std::rc::Rc;

use cast_core::tr;
use gtk::prelude::*;
use gtk::{cairo, glib};

use crate::ui::widgets::{hbox, label, vbox};

const WIDTH: i32 = 236;

/// A colour as it is picked: hue, saturation, value and alpha, each 0…1 (kept so: a hue is not lost in black or white).
type Hsva = [f64; 4];

fn to_hsva(c: [u8; 4]) -> Hsva {
    let [r, g, b, a] = c.map(|v| f64::from(v) / 255.0);
    let (max, min) = (r.max(g).max(b), r.min(g).min(b));
    let d = max - min;
    let h = if d == 0.0 {
        0.0
    } else if max == r {
        ((g - b) / d).rem_euclid(6.0)
    } else if max == g {
        (b - r) / d + 2.0
    } else {
        (r - g) / d + 4.0
    };
    [h / 6.0, if max == 0.0 { 0.0 } else { d / max }, max, a]
}

fn to_rgba([h, s, v, a]: Hsva) -> [u8; 4] {
    let f = |n: f64| {
        let k = (n + h * 6.0).rem_euclid(6.0);
        v - v * s * k.min(4.0 - k).clamp(0.0, 1.0)
    };
    [f(5.0), f(3.0), f(1.0), a].map(|x| (x.clamp(0.0, 1.0) * 255.0).round() as u8)
}

/// `#RRGGBB`, with the transparency after it when there is some.
fn code(c: [u8; 4]) -> String {
    let [r, g, b, a] = c;
    if a == 255 {
        format!("#{r:02X}{g:02X}{b:02X}")
    } else {
        format!("#{r:02X}{g:02X}{b:02X}{a:02X}")
    }
}

/// A code a person writes (`#` or not; 3, 6 or 8 digits).
fn from_code(text: &str) -> Option<[u8; 4]> {
    let t = text.trim().trim_start_matches('#');
    if !t.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    let whole = match t.len() {
        3 => t.chars().flat_map(|c| [c, c]).chain(['F', 'F']).collect(),
        6 => format!("{t}FF"),
        8 => t.to_string(),
        _ => return None,
    };
    u32::from_str_radix(&whole, 16).ok().map(u32::to_be_bytes)
}

/// The colours a click gives: the design's, then plain ones.
const READY: [[u8; 4]; 8] = [
    [0x16, 0x17, 0x1A, 255],
    [0xFF, 0xFF, 0xFF, 255],
    [0xA5, 0xA1, 0xE2, 255],
    [0x7F, 0xD1, 0xB9, 255],
    [0xE8, 0xC3, 0x68, 255],
    [0xF0, 0x71, 0x78, 255],
    [0x34, 0xCB, 0x79, 255],
    [0x3B, 0x82, 0xF6, 255],
];

fn set(cr: &cairo::Context, c: [u8; 4]) {
    let [r, g, b, a] = c.map(|v| f64::from(v) / 255.0);
    cr.set_source_rgba(r, g, b, a);
}

/// The squares under what can be seen through.
fn squares(cr: &cairo::Context, w: f64, h: f64) {
    set(cr, [0x55, 0x55, 0x55, 255]);
    cr.rectangle(0.0, 0.0, w, h);
    let _ = cr.fill();
    set(cr, [0x88, 0x88, 0x88, 255]);
    let n = 6.0;
    for y in 0..(h / n).ceil() as i32 {
        for x in (y % 2..(w / n).ceil() as i32).step_by(2) {
            cr.rectangle(f64::from(x) * n, f64::from(y) * n, n, n);
        }
    }
    let _ = cr.fill();
}

fn rounded(cr: &cairo::Context, w: f64, h: f64, r: f64) {
    use std::f64::consts::{FRAC_PI_2, PI};
    cr.new_sub_path();
    cr.arc(w - r, r, r, -FRAC_PI_2, 0.0);
    cr.arc(w - r, h - r, r, 0.0, FRAC_PI_2);
    cr.arc(r, h - r, r, FRAC_PI_2, PI);
    cr.arc(r, r, r, PI, PI + FRAC_PI_2);
    cr.close_path();
    cr.clip();
}

/// A ring at the place picked (seen on any colour).
fn ring(cr: &cairo::Context, (w, h): (f64, f64), x: f64, y: f64) {
    let (x, y) = (x.clamp(6.0, w - 6.0), y.clamp(6.0, h - 6.0));
    for (w, c) in [(4.0, [0, 0, 0, 160]), (2.0, [255, 255, 255, 255])] {
        set(cr, c);
        cr.set_line_width(w);
        cr.arc(x, y, 5.0, 0.0, std::f64::consts::TAU);
        let _ = cr.stroke();
    }
}

/// A box of one colour.
fn swatch(w: i32, h: i32, colour: impl Fn() -> [u8; 4] + 'static) -> gtk::DrawingArea {
    let d = gtk::DrawingArea::builder().content_width(w).content_height(h).valign(gtk::Align::Center).build();
    d.set_draw_func(move |_, cr, w, h| {
        let (w, h) = (f64::from(w), f64::from(h));
        rounded(cr, w, h, 4.0);
        squares(cr, w, h);
        set(cr, colour());
        let _ = cr.paint();
        // an edge (a colour like what is around it is seen too)
        set(cr, [255, 255, 255, 70]);
        cr.set_line_width(2.0);
        cr.rectangle(0.0, 0.0, w, h);
        let _ = cr.stroke();
    });
    d
}

/// Calls `f` with where (0…1 across, 0…1 down) the pointer is pressed or dragged on `d`.
fn on_drag(d: &gtk::DrawingArea, f: impl Fn(f64, f64) + 'static) {
    let g = gtk::GestureDrag::new();
    let f = Rc::new(f);
    let at = {
        let d = d.downgrade();
        move |x: f64, y: f64| {
            if let Some(d) = d.upgrade() {
                f((x / f64::from(d.width().max(1))).clamp(0.0, 1.0), (y / f64::from(d.height().max(1))).clamp(0.0, 1.0));
            }
        }
    };
    let at2 = at.clone();
    g.connect_drag_begin(move |g, x, y| {
        g.set_state(gtk::EventSequenceState::Claimed);
        at(x, y);
    });
    g.connect_drag_update(move |g, dx, dy| {
        if let Some((x, y)) = g.start_point() {
            at2(x + dx, y + dy);
        }
    });
    d.add_controller(g);
}

type Changed = Rc<RefCell<Option<Box<dyn Fn([u8; 4])>>>>;

/// The picker.
#[derive(Clone)]
pub struct Colour {
    pub root: gtk::Box,
    now: Rc<Cell<Hsva>>,
    changed: Changed,
}

impl Colour {
    pub fn new(now: [u8; 4]) -> Colour {
        let root = vbox(10);
        root.add_css_class("colour-pick");
        root.set_size_request(WIDTH, -1);
        let hsva = Rc::new(Cell::new(to_hsva(now)));
        let changed = Changed::default();
        // the shade (across: how strong; down: how dark), the hue, the transparency
        let shade = gtk::DrawingArea::builder().content_width(WIDTH).content_height(120).build();
        let hue = gtk::DrawingArea::builder().content_width(WIDTH).content_height(14).build();
        let alpha = gtk::DrawingArea::builder().content_width(WIDTH).content_height(14).build();
        shade.set_tooltip_text(Some(tr("Shade")));
        hue.set_tooltip_text(Some(tr("Hue")));
        alpha.set_tooltip_text(Some(tr("Transparency")));
        {
            let c = hsva.clone();
            shade.set_draw_func(move |_, cr, w, h| {
                let (w, h) = (f64::from(w), f64::from(h));
                let [hue, s, v, _] = c.get();
                rounded(cr, w, h, 6.0);
                set(cr, to_rgba([hue, 1.0, 1.0, 1.0]));
                let _ = cr.paint();
                for (x1, y1, from, to) in [(w, 0.0, [255, 255, 255, 255], [255, 255, 255, 0]), (0.0, h, [0, 0, 0, 0], [0, 0, 0, 255])] {
                    paint_gradient(cr, x1, y1, &[(0.0, from), (1.0, to)]);
                }
                ring(cr, (w, h), s * w, (1.0 - v) * h);
            });
        }
        {
            let c = hsva.clone();
            hue.set_draw_func(move |_, cr, w, h| {
                let (w, h) = (f64::from(w), f64::from(h));
                rounded(cr, w, h, 6.0);
                let stops: Vec<(f64, [u8; 4])> = (0..=6).map(|i| f64::from(i) / 6.0).map(|t| (t, to_rgba([t, 1.0, 1.0, 1.0]))).collect();
                paint_gradient(cr, w, 0.0, &stops);
                ring(cr, (w, h), c.get()[0].min(1.0) * w, h / 2.0);
            });
        }
        {
            let c = hsva.clone();
            alpha.set_draw_func(move |_, cr, w, h| {
                let (w, h) = (f64::from(w), f64::from(h));
                let [hue, s, v, a] = c.get();
                rounded(cr, w, h, 6.0);
                squares(cr, w, h);
                paint_gradient(cr, w, 0.0, &[(0.0, to_rgba([hue, s, v, 0.0])), (1.0, to_rgba([hue, s, v, 1.0]))]);
                ring(cr, (w, h), a * w, h / 2.0);
            });
        }
        root.append(&shade);
        root.append(&hue);
        root.append(&alpha);
        // the colour, its code
        let line = hbox(8);
        let c = hsva.clone();
        let seen = swatch(32, 28, move || to_rgba(c.get()));
        line.append(&seen);
        line.append(&label(tr("Code"), &["t11", "muted"]));
        let entry = gtk::Entry::builder().css_classes(["files-field"]).hexpand(true).max_length(9).width_chars(10).build();
        entry.set_widget_name("colour-code");
        line.append(&entry);
        root.append(&line);

        // `written`: what changed is the code the person is writing (it is not written over)
        let filling = Rc::new(Cell::new(false));
        let put: Rc<dyn Fn(Hsva, bool)> = {
            let (now, changed, entry, filling) = (hsva.clone(), changed.clone(), entry.clone(), filling.clone());
            let draws = [shade.clone(), hue.clone(), alpha.clone(), seen];
            Rc::new(move |c, written| {
                now.set(c);
                draws.iter().for_each(|d| d.queue_draw());
                if !written {
                    filling.set(true);
                    entry.set_text(&code(to_rgba(c)));
                    entry.remove_css_class("refused");
                    filling.set(false);
                }
                if let Some(f) = changed.borrow().as_ref() {
                    f(to_rgba(c));
                }
            })
        };
        put(hsva.get(), false);
        {
            let (now, put) = (hsva.clone(), put.clone());
            on_drag(&shade, move |x, y| {
                let [h, _, _, a] = now.get();
                put([h, x, 1.0 - y, a], false);
            });
        }
        {
            let (now, put) = (hsva.clone(), put.clone());
            on_drag(&hue, move |x, _| {
                let [_, s, v, a] = now.get();
                put([x, s, v, a], false);
            });
        }
        {
            let (now, put) = (hsva.clone(), put.clone());
            on_drag(&alpha, move |x, _| {
                let [h, s, v, _] = now.get();
                put([h, s, v, x], false);
            });
        }
        {
            let (put, filling) = (put.clone(), filling.clone());
            entry.connect_changed(move |e| {
                if filling.get() {
                    return;
                }
                match from_code(&e.text()) {
                    Some(c) => {
                        e.remove_css_class("refused");
                        put(to_hsva(c), true);
                    }
                    None => e.add_css_class("refused"),
                }
            });
        }
        let ready = hbox(6);
        ready.set_homogeneous(true);
        for c in READY {
            let b = gtk::Button::builder().css_classes(["colour-ready"]).tooltip_text(code(c)).child(&swatch(22, 22, move || c)).build();
            let put = put.clone();
            b.connect_clicked(move |_| put(to_hsva(c), false));
            ready.append(&b);
        }
        root.append(&ready);
        Colour { root, now: hsva, changed }
    }

    pub fn value(&self) -> [u8; 4] {
        to_rgba(self.now.get())
    }

    fn on_change(&self, f: impl Fn([u8; 4]) + 'static) {
        *self.changed.borrow_mut() = Some(Box::new(f));
    }
}

fn paint_gradient(cr: &cairo::Context, x1: f64, y1: f64, stops: &[(f64, [u8; 4])]) {
    let g = cairo::LinearGradient::new(0.0, 0.0, x1, y1);
    for (t, c) in stops {
        let [r, gr, b, a] = c.map(|v| f64::from(v) / 255.0);
        g.add_color_stop_rgba(*t, r, gr, b, a);
    }
    if cr.set_source(&g).is_ok() {
        let _ = cr.paint();
    }
}

/// A button that shows the colour and opens its picker.
pub fn button(now: [u8; 4]) -> (gtk::MenuButton, Colour) {
    let colour = Colour::new(now);
    let c = colour.now.clone();
    let seen = swatch(44, 22, move || to_rgba(c.get()));
    let pop = gtk::Popover::builder().child(&colour.root).build();
    let b = gtk::MenuButton::builder().css_classes(["colour-btn"]).child(&seen).popover(&pop).tooltip_text(tr("Colour")).build();
    let seen: glib::WeakRef<gtk::DrawingArea> = seen.downgrade();
    colour.on_change(move |_| {
        if let Some(s) = seen.upgrade() {
            s.queue_draw();
        }
    });
    (b, colour)
}

/// The picker's rules.
pub const CSS: &str = r#"
.colour-pick { padding: 6px; }
.colour-btn > button { min-height: 26px; padding: 2px 4px; border-radius: 6px; background: @k_control2; border: 1px solid @k_border; box-shadow: none; }
.colour-btn > button:focus-visible, button.colour-ready:focus-visible { outline: 2px solid @k_accent_text; outline-offset: 1px; }
button.colour-ready { min-width: 22px; min-height: 22px; padding: 0; border-radius: 4px; background: transparent; border: none; box-shadow: none; }
button.colour-ready:hover { opacity: 0.8; }
entry.files-field.refused, entry.files-field.refused:focus-within { border-color: @k_coral; }
"#;

#[cfg(test)]
mod tests {
    use super::*;

    /// Every colour picked is the colour kept (through its hue, shade and back), and its code says it.
    #[test]
    fn a_colour_comes_back_as_it_was() {
        for c in READY.into_iter().chain([[0, 0, 0, 0], [255, 0, 0, 255], [0, 255, 0, 128], [0, 0, 255, 1], [128, 128, 128, 77], [1, 2, 3, 4]]) {
            assert_eq!(to_rgba(to_hsva(c)), c);
            assert_eq!(from_code(&code(c)), Some(c));
        }
        for r in (0..=255).step_by(15) {
            for g in (0..=255).step_by(15) {
                for b in (0..=255).step_by(15) {
                    let c = [r, g, b, 255].map(|v| v as u8);
                    assert_eq!(to_rgba(to_hsva(c)), c);
                }
            }
        }
    }

    #[test]
    fn a_code_is_written_as_people_do() {
        for (t, want) in [
            ("#fff", Some([255, 255, 255, 255])),
            ("16171a", Some([0x16, 0x17, 0x1A, 255])),
            (" #11223344 ", Some([0x11, 0x22, 0x33, 0x44])),
            ("", None),
            ("#12", None),
            ("#ggg", None),
            ("+1234567", None),
            ("ççç", None),
        ] {
            assert_eq!(from_code(t), want, "{t}");
        }
    }
}
