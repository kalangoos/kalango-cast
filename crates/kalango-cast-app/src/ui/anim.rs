//! Copied from kalango-train (crates/kalango-train-app/src/ui/anim.rs).
//! The animation driver: one frame-clock tick callback on the window runs every live animation (closures that
//! take the frame's `dt` in seconds and return whether they still move) and stops when none is left. The gestures
//! themselves follow [`super::motion`]: springs for panels, rows and lists, ease-out for numbers; with reduced
//! motion every one of them ends in a 90 ms fade or a jump.

// The component library of the design: some pieces wait for the slices that use them.
#![allow(dead_code)]

use std::cell::{Cell, RefCell};
use std::rc::Rc;

use gtk::prelude::*;

use super::motion::{self, Feel, Spring};

type Step = Box<dyn FnMut(f64) -> bool>;

#[derive(Clone)]
pub struct Anims {
    owner: gtk::Widget,
    live: Rc<RefCell<Vec<Step>>>,
    ticking: Rc<Cell<bool>>,
    last_us: Rc<Cell<i64>>,
}

impl Anims {
    pub fn new(owner: &impl IsA<gtk::Widget>) -> Self {
        Anims {
            owner: owner.clone().upcast(),
            live: Rc::new(RefCell::new(Vec::new())),
            ticking: Rc::new(Cell::new(false)),
            last_us: Rc::new(Cell::new(0)),
        }
    }

    /// Runs `step(dt)` every frame until it returns false.
    pub fn add(&self, step: impl FnMut(f64) -> bool + 'static) {
        self.live.borrow_mut().push(Box::new(step));
        if self.ticking.replace(true) {
            return;
        }
        self.last_us.set(0);
        let live = self.live.clone();
        let ticking = self.ticking.clone();
        let last = self.last_us.clone();
        self.owner.add_tick_callback(move |_, clock| {
            let now = clock.frame_time();
            let dt = if last.get() == 0 {
                1.0 / 60.0
            } else {
                ((now - last.get()) as f64 / 1e6).clamp(0.0, 0.1)
            };
            last.set(now);
            // steps may add new animations: run a taken list, then put back the ones still alive
            let mut current = std::mem::take(&mut *live.borrow_mut());
            current.retain_mut(|s| s(dt));
            let mut l = live.borrow_mut();
            current.append(&mut l);
            *l = current;
            if l.is_empty() {
                ticking.set(false);
                gtk::glib::ControlFlow::Break
            } else {
                gtk::glib::ControlFlow::Continue
            }
        });
    }

    /// A 90 ms fade in (reduced motion) of `w`.
    pub fn fade_in(&self, w: &impl IsA<gtk::Widget>) {
        let w = w.clone().upcast::<gtk::Widget>();
        w.set_opacity(0.0);
        let mut t = 0.0;
        self.add(move |dt| {
            t += dt * 1000.0;
            let p = (t / motion::REDUCED_MS).min(1.0);
            w.set_opacity(p);
            p < 1.0
        });
    }

    /// Reveals (or hides) `w` by springing its height between 0 and its natural height (`mola/rápida`: tree rows
    /// and cards expanding). With reduced motion it fades instead.
    pub fn reveal(&self, w: &impl IsA<gtk::Widget>, show: bool) {
        let w = w.clone().upcast::<gtk::Widget>();
        if motion::reduced() {
            w.set_visible(show);
            if show {
                self.fade_in(&w);
            }
            return;
        }
        w.set_overflow(gtk::Overflow::Hidden);
        let width = w.width().max(1);
        w.set_visible(true);
        let natural = w.measure(gtk::Orientation::Vertical, width).1.max(1) as f64;
        let start = if show { 0.0 } else { natural };
        let mut s = Spring::new(start, motion::FAST);
        s.set_target(if show { natural } else { 0.0 });
        w.set_size_request(-1, start as i32);
        w.set_opacity(if show { 0.0 } else { 1.0 });
        self.add(move |dt| {
            let moving = s.step(dt);
            let h = s.value().max(0.0);
            w.set_size_request(-1, h.round() as i32);
            w.set_opacity((h / natural).clamp(0.0, 1.0));
            if !moving {
                w.set_size_request(-1, -1);
                w.set_opacity(1.0);
                if !show {
                    w.set_visible(false);
                }
            }
            moving
        });
    }

    /// New rows entering a list: each one grows from nothing with `mola/elástica`, 24 ms after the previous one
    /// (the ninth and later enter with the eighth). Reduced motion: all of them fade in together in 90 ms.
    pub fn enter_rows(&self, rows: &[gtk::Widget]) {
        if motion::reduced() {
            for r in rows {
                self.fade_in(r);
            }
            return;
        }
        for (i, r) in rows.iter().enumerate() {
            let r = r.clone();
            r.set_overflow(gtk::Overflow::Hidden);
            let natural = r.measure(gtk::Orientation::Vertical, -1).1.max(1) as f64;
            let mut wait = motion::cascade_delay_ms(i) / 1000.0;
            let mut s = Spring::new(0.0, motion::ELASTIC);
            s.set_target(1.0);
            r.set_size_request(-1, 0);
            r.set_opacity(0.0);
            self.add(move |dt| {
                if wait > 0.0 {
                    wait -= dt;
                    return true;
                }
                let moving = s.step(dt);
                let p = s.value().max(0.0);
                r.set_size_request(-1, (natural * p).round() as i32);
                r.set_opacity(p.min(1.0));
                if !moving {
                    r.set_size_request(-1, -1);
                    r.set_opacity(1.0);
                }
                moving
            });
        }
    }

    /// Springs a value with `feel` from `from` to `to`, calling `apply` every frame (and with the final value).
    pub fn spring(&self, from: f64, to: f64, feel: Feel, apply: impl Fn(f64) + 'static) {
        if motion::reduced() {
            apply(to);
            return;
        }
        let mut s = Spring::new(from, feel);
        s.set_target(to);
        apply(from);
        self.add(move |dt| {
            let moving = s.step(dt);
            apply(s.value());
            moving
        });
    }

    /// A metric counting from what it shows to `to` (ease-out, 600 ms); reduced motion shows the final value.
    pub fn count(
        &self,
        label: &gtk::Label,
        from: f64,
        to: f64,
        fmt: impl Fn(f64) -> String + 'static,
    ) {
        if motion::reduced() || (from - to).abs() < 0.5 {
            label.set_text(&fmt(to));
            return;
        }
        let label = label.clone();
        let mut c = motion::CountUp::new(from);
        c.set(to);
        label.set_text(&fmt(from));
        self.add(move |dt| {
            let moving = c.step(dt);
            label.set_text(&fmt(c.value()));
            moving
        });
    }

    /// The skeleton's shimmer: the blocks' opacity sweeps 1.4 s, repeating while `alive` says so. Reduced motion
    /// keeps them still.
    pub fn shimmer(&self, blocks: Vec<gtk::Widget>, alive: Rc<Cell<bool>>) {
        if motion::reduced() {
            return;
        }
        let mut t = 0.0;
        self.add(move |dt| {
            if !alive.get() {
                return false;
            }
            t = (t + dt * 1000.0) % motion::SHIMMER_MS;
            for (i, b) in blocks.iter().enumerate() {
                let phase = (t / motion::SHIMMER_MS + i as f64 * 0.08) % 1.0;
                let wave = (phase * std::f64::consts::TAU).sin() * 0.5 + 0.5;
                b.set_opacity(0.55 + 0.45 * wave);
            }
            true
        });
    }
}
