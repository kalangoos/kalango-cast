//! A recording's frame rate (docs/GRAVADOR-TEMPO.md): which of a source's frames go in. Each frame's place is an
//! interval after the one before it went in, and a frame may come up to 60% of an interval before its place (the
//! generic cell rate algorithm: on average never more than the rate, a burst of at most one frame more): a source at
//! the rate or under it, each frame off its time by up to 30% of the interval either way, loses none. A frame earlier
//! than that is held back and goes in a quarter of an interval after its place (a frame that comes at the place, a
//! little late, stands for it) unless a newer one came first: the last state of a change always goes in (a keystroke,
//! then a still screen).

/// What to do with a frame that came.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Offer {
    /// It goes in now.
    Keep,
    /// Early: hold it back (its buffer) and offer it again at `until` (media ns), unless a newer frame comes first
    /// (which then stands for it).
    Hold { until: u64 },
}

/// The places of a recording's frames.
#[derive(Clone, Debug)]
pub struct Rate {
    interval: u64,
    /// When the next frame's place is (media ns); none before the first frame.
    next: Option<u64>,
}

impl Rate {
    pub fn new(fps: u32) -> Rate {
        Rate { interval: 1_000_000_000 / u64::from(fps.max(1)), next: None }
    }

    /// The time between two places (ns).
    pub fn interval(&self) -> u64 {
        self.interval
    }

    /// A frame came at `pts` (media ns; frames come in order).
    pub fn offer(&mut self, pts: u64) -> Offer {
        let early = self.interval * 3 / 5;
        if let Some(next) = self.next {
            if pts.saturating_add(early) < next {
                // (offered again then, it goes in: its place minus `early` has passed)
                return Offer::Hold { until: next - early + self.interval / 4 };
            }
        }
        // the place after this one: an interval on, from its own place or from this frame if it came after it (a
        // source that stopped and comes back starts again where it is)
        self.next = Some(self.next.map_or(pts, |next| next.max(pts)).saturating_add(self.interval));
        Offer::Keep
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const MS: u64 = 1_000_000;

    /// Offers frames at `times`, giving a held frame again at its place if nothing came by then; what went in.
    fn run(fps: u32, times: &[u64]) -> Vec<u64> {
        let mut rate = Rate::new(fps);
        let mut kept = Vec::new();
        let mut held: Option<u64> = None;
        for &t in times {
            if let Some(until) = held.take() {
                if until < t {
                    assert_eq!(rate.offer(until), Offer::Keep);
                    kept.push(until);
                }
            }
            match rate.offer(t) {
                Offer::Keep => kept.push(t),
                Offer::Hold { until } => held = Some(until),
            }
        }
        if let Some(until) = held {
            assert_eq!(rate.offer(until), Offer::Keep);
            kept.push(until);
        }
        kept
    }

    /// xorshift64*: the same numbers every run.
    fn rng(seed: &mut u64) -> u64 {
        *seed ^= *seed >> 12;
        *seed ^= *seed << 25;
        *seed ^= *seed >> 27;
        seed.wrapping_mul(0x2545_f491_4f6c_dd1d)
    }

    #[test]
    fn a_faster_source_comes_down_to_the_rate() {
        for (source, fps) in [(60, 30), (30, 10), (30, 25), (144, 60), (120, 24), (40, 30)] {
            let times: Vec<u64> = (0..source * 10).map(|k| k * 1_000_000_000 / source).collect();
            let kept = run(fps as u32, &times);
            let want = fps * 10;
            // (a burst of one frame more at the start, and the last one held)
            assert!(kept.len() as u64 >= want - 1 && kept.len() as u64 <= want + 2, "{source} → {fps}: {}", kept.len());
            // never two closer than 40% of an interval
            let iv = 1_000_000_000 / fps;
            assert!(kept.windows(2).all(|w| w[1] - w[0] >= iv * 2 / 5), "{source} → {fps}");
        }
    }

    /// A source at the rate or under it, each frame off its time by up to 30% of the interval either way, loses none,
    /// and none is moved (round 31: 144 fps with 2 ms of jitter lost 8.5%, 60 fps with 4 ms 5%).
    #[test]
    fn jitter_up_to_thirty_percent_loses_no_frame() {
        let mut seed = 0x9e37_79b9_7f4a_7c15;
        for (source, fps) in [(144, 144), (60, 60), (30, 30), (25, 30), (24, 60), (2, 30)] {
            let iv = 1_000_000_000 / source;
            let j = iv * 3 / 10;
            let times: Vec<u64> = (0..source * 20).map(|k| 10 * iv + k * iv + rng(&mut seed) % (2 * j + 1) - j).collect();
            assert_eq!(run(fps as u32, &times), times, "{source} fps ±{j} ns at {fps}");
        }
    }

    /// A damage-driven source (niri): two frames 10 ms apart, then nothing: the second, the screen's last state, goes
    /// in at its place (round 31: it was left out, the last keystroke never showed).
    #[test]
    fn the_last_state_of_a_change_goes_in() {
        // (the place, 40% of an interval after the frame before, and a quarter of an interval)
        let place = 33_333_333 - 33_333_333 * 3 / 5 + 33_333_333 / 4;
        assert_eq!(run(30, &[1_000 * MS, 1_010 * MS]), [1_000 * MS, 1_000 * MS + place]);
        // a burst of five 3 ms apart: the first, then the last at the next place
        let burst: Vec<u64> = (0..5).map(|k| 2_000 * MS + k * 3 * MS).collect();
        assert_eq!(run(30, &burst), [2_000 * MS, 2_000 * MS + place]);
        // the held one is dropped when a newer frame comes before it may go in (and that one goes in)
        assert_eq!(run(30, &[0, 10 * MS, 15 * MS]), [0, 15 * MS]);
    }

    #[test]
    fn a_source_that_stops_starts_the_grid_again() {
        // 30 fps for a second, nothing for 5 s, then 30 fps again off the old grid: none lost
        let mut times: Vec<u64> = (0..30).map(|k| k * 33_333_333).collect();
        times.extend((0..30).map(|k| 6_017 * MS + k * 33_333_333));
        assert_eq!(run(30, &times), times);
    }
}
