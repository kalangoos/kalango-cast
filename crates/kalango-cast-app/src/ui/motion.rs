//! Copied from kalango-train (crates/kalango-train-app/src/motion.rs); the same springs as the KalangoOS design.
//! Motion as the Design System's "38 · Kalango Train · movimento" page says: one spring per kind of gesture (the
//! same variables as the rest of KalangoOS), durations only where a spring makes no sense, and a single rule for
//! people who ask for less motion (GTK's `gtk-enable-animations`).
//!
//! | gesture | spring / curve | reduced motion |
//! |---|---|---|
//! | panel slides in (inspector drawer, sheet) | `mola/suave` 300 / 30 / 1 | slides 40 px and fades in 90 ms |
//! | card / tree row expands | `mola/rápida` 520 / 38 / 1 | fade of 90 ms |
//! | insert in a list | `mola/elástica` 380 / 20 / 1, cascade 24 ms, max 8 items | no cascade, everything in 90 ms |
//! | metric counts up | ease-out, 600 ms (no spring) | shows the final value |
//! | banner enters | `mola/suave` | fade of 90 ms, no slide |
//! | skeleton shimmer | 1.4 s linear, repeats | static blocks |
// The motion of the design: some springs wait for the slices that use them.
#![allow(dead_code)]


/// How a spring feels (mass 1 for every one of them).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Feel {
    pub stiffness: f64,
    pub damping: f64,
}

/// `mola/rápida`: cards and tree rows expanding, toasts.
pub const FAST: Feel = Feel {
    stiffness: 520.0,
    damping: 38.0,
};
/// `mola/suave`: panels and banners.
pub const SMOOTH: Feel = Feel {
    stiffness: 300.0,
    damping: 30.0,
};
/// `mola/elástica`: items entering a list (a little overshoot).
pub const ELASTIC: Feel = Feel {
    stiffness: 380.0,
    damping: 20.0,
};
/// `mola/lenta`: progress bars and meters.
pub const SLOW: Feel = Feel {
    stiffness: 180.0,
    damping: 26.0,
};

/// `coreografia/cascata_ms`, `coreografia/max_itens`, `coreografia/reduzido_ms`.
pub const CASCADE_MS: f64 = 24.0;
pub const CASCADE_MAX: usize = 8;
pub const REDUCED_MS: f64 = 90.0;
/// "Métrica conta até o valor": ease-out over 600 ms.
pub const COUNT_UP_MS: f64 = 600.0;
/// "Esqueleto brilha": one sweep every 1.4 s.
pub const SHIMMER_MS: f64 = 1400.0;
/// With reduced motion a sliding panel only moves this far (px) while it fades in.
pub const REDUCED_SLIDE_PX: f64 = 40.0;

const REST_DISTANCE: f64 = 0.0005;
const REST_SPEED: f64 = 0.005;
/// The physics step (s) and the longest frame that is simulated (a frame after a stall counts as this long).
const STEP: f64 = 1.0 / 240.0;
const MAX_FRAME: f64 = 1.0 / 20.0;

/// A damped harmonic oscillator chasing a target, stepped with a small fixed step so a slow frame cannot blow it
/// up. Interrupting a gesture keeps the current velocity (a new target does not restart from rest).
#[derive(Clone, Copy, Debug)]
pub struct Spring {
    value: f64,
    velocity: f64,
    target: f64,
    feel: Feel,
}

impl Spring {
    pub fn new(value: f64, feel: Feel) -> Self {
        Spring {
            value,
            velocity: 0.0,
            target: value,
            feel,
        }
    }

    pub fn value(&self) -> f64 {
        self.value
    }

    pub fn set_target(&mut self, target: f64) {
        self.target = target;
    }

    pub fn at_rest(&self) -> bool {
        (self.value - self.target).abs() < REST_DISTANCE && self.velocity.abs() < REST_SPEED
    }

    /// Advances by `dt` seconds; true while it still moves.
    pub fn step(&mut self, dt: f64) -> bool {
        if self.at_rest() {
            self.value = self.target;
            self.velocity = 0.0;
            return false;
        }
        let mut left = dt.clamp(0.0, MAX_FRAME);
        while left > 0.0 {
            let h = left.min(STEP);
            let accel = -self.feel.stiffness * (self.value - self.target)
                - self.feel.damping * self.velocity;
            self.velocity += accel * h;
            self.value += self.velocity * h;
            left -= h;
        }
        if self.at_rest() {
            self.value = self.target;
            self.velocity = 0.0;
            return false;
        }
        true
    }
}

/// Ease-out cubic.
pub fn ease_out(t: f64) -> f64 {
    let t = t.clamp(0.0, 1.0);
    1.0 - (1.0 - t).powi(3)
}

/// A number counting from its previous value to a new one (ease-out, 600 ms).
#[derive(Clone, Copy, Debug)]
pub struct CountUp {
    from: f64,
    to: f64,
    elapsed_ms: f64,
}

impl CountUp {
    pub fn new(value: f64) -> Self {
        CountUp {
            from: value,
            to: value,
            elapsed_ms: COUNT_UP_MS,
        }
    }

    /// Starts counting from the value shown now to `to`.
    pub fn set(&mut self, to: f64) {
        if (to - self.to).abs() < f64::EPSILON {
            return;
        }
        self.from = self.value();
        self.to = to;
        self.elapsed_ms = 0.0;
    }

    pub fn value(&self) -> f64 {
        self.from + (self.to - self.from) * ease_out(self.elapsed_ms / COUNT_UP_MS)
    }

    /// Advances by `dt` seconds; true while it still moves.
    pub fn step(&mut self, dt: f64) -> bool {
        if self.elapsed_ms >= COUNT_UP_MS {
            return false;
        }
        self.elapsed_ms = (self.elapsed_ms + dt * 1000.0).min(COUNT_UP_MS);
        self.elapsed_ms < COUNT_UP_MS
    }
}

/// Delay of the n-th item of a list entering in cascade (24 ms apart; items past the eighth enter with the eighth).
pub fn cascade_delay_ms(index: usize) -> f64 {
    index.min(CASCADE_MAX - 1) as f64 * CASCADE_MS
}

/// Whether the person asked for less motion (GTK's `gtk-enable-animations` is off).
pub fn reduced() -> bool {
    gtk::Settings::default()
        .is_some_and(|s| !gtk::prelude::ObjectExt::property::<bool>(&s, "gtk-enable-animations"))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn run(s: &mut Spring, seconds: f64) -> f64 {
        let mut peak = s.value();
        let mut t = 0.0;
        while t < seconds {
            s.step(1.0 / 60.0);
            peak = peak.max(s.value());
            t += 1.0 / 60.0;
        }
        peak
    }

    #[test]
    fn every_feel_settles_on_its_target() {
        for feel in [FAST, SMOOTH, ELASTIC, SLOW] {
            let mut s = Spring::new(0.0, feel);
            s.set_target(1.0);
            assert!(!s.at_rest());
            run(&mut s, 4.0);
            assert!(s.at_rest(), "{feel:?}");
            assert_eq!(s.value(), 1.0);
        }
    }

    #[test]
    fn the_elastic_one_overshoots_and_the_smooth_one_does_not() {
        let mut e = Spring::new(0.0, ELASTIC);
        e.set_target(1.0);
        assert!(run(&mut e, 2.0) > 1.02, "elastic goes past the target");
        let mut m = Spring::new(0.0, SMOOTH);
        m.set_target(1.0);
        assert!(run(&mut m, 2.0) < 1.01, "smooth does not");
    }

    #[test]
    fn a_long_stall_does_not_blow_it_up() {
        let mut s = Spring::new(0.0, ELASTIC);
        s.set_target(1.0);
        for _ in 0..10 {
            s.step(5.0);
        }
        assert!(s.value().is_finite() && s.value().abs() < 3.0);
    }

    #[test]
    fn a_new_target_keeps_the_velocity() {
        let mut s = Spring::new(0.0, SMOOTH);
        s.set_target(1.0);
        for _ in 0..6 {
            s.step(1.0 / 60.0);
        }
        let v = s.value();
        s.set_target(0.0);
        s.step(1.0 / 60.0);
        assert!(
            s.value() > v,
            "still moving forward right after the target flips"
        );
    }

    #[test]
    fn count_up_eases_out_in_600_ms_and_lands_exactly() {
        let mut c = CountUp::new(0.0);
        c.set(1284.0);
        assert_eq!(c.value(), 0.0);
        c.step(0.3);
        let half = c.value();
        assert!(
            half > 1284.0 * 0.8,
            "ease-out is past 80 % at half time: {half}"
        );
        assert!(!c.step(0.31));
        assert_eq!(c.value(), 1284.0);
        c.set(1300.0);
        assert_eq!(c.value(), 1284.0, "counts from the value shown");
    }

    #[test]
    fn cascade_is_24_ms_apart_and_capped_at_eight() {
        assert_eq!(cascade_delay_ms(0), 0.0);
        assert_eq!(cascade_delay_ms(3), 72.0);
        assert_eq!(cascade_delay_ms(7), 168.0);
        assert_eq!(cascade_delay_ms(40), 168.0);
    }
}
