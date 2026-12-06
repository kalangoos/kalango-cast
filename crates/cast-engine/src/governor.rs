//! The live's quality governor (the "Transmissão" page's "Governador de qualidade · Automático"): when the uplink cannot
//! keep up with the live (what waits to be sent grows, frames are lost), the live's own encoder steps down a ladder —
//! the bitrate first, then the picture (frames a second or size, in the order the profile prefers) — and back up once
//! the connection has been healthy for a while. The recording is never touched: it has its own encoder, and nothing
//! here waits on anything.
//!
//! This module is the decision only (no threads, no clock of its own): [`Governor::tick`] is given the time and what
//! the destinations saw, and says which rung to use. The live's hub calls it a few times a second.

use std::time::{Duration, Instant};

use serde::Serialize;

/// One step of the ladder: what the live's encoder makes.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
pub struct Rung {
    pub width: u32,
    pub height: u32,
    pub fps: u32,
    pub kbps: u32,
}

impl Rung {
    /// "1080p60" (the picture's lines and frames a second).
    pub fn picture(&self) -> String {
        format!("{}p{}", self.height, self.fps)
    }
}

/// What the profile keeps longest when the picture has to give: sharpness (text on screen: fewer frames first) or
/// smoothness (a game: fewer lines first).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, serde::Deserialize, Default)]
#[serde(rename_all = "lowercase")]
pub enum Keep {
    #[default]
    Sharpness,
    Smoothness,
}

/// The least bitrate a rung is given (kbit/s).
pub const MIN_KBPS: u32 = 300;
/// The sound and the protocol's own bytes, per destination (kbit/s): what the video's rate leaves room for.
pub const OVERHEAD_KBPS: u32 = 160;

/// A smaller picture of `w` × `h`: the next usual height below (1440, 1080, 720, 540, 480, 360), the width keeping the
/// shape, both even. None below 360 lines.
fn smaller(w: u32, h: u32) -> Option<(u32, u32)> {
    let to = [1440u32, 1080, 720, 540, 480, 360].into_iter().find(|t| *t < h)?;
    let nw = (u64::from(w) * u64::from(to) / u64::from(h.max(1))) as u32 & !1;
    Some((nw.max(2), to))
}

/// Fewer frames a second: half from 50 up, else 2/3 (30 → 20), never under 15. None at 15 or less.
fn fewer(fps: u32) -> Option<u32> {
    match fps {
        f if f >= 50 => Some(f / 2),
        f if f > 15 => Some((f * 2 / 3).max(15)),
        _ => None,
    }
}

/// The ladder of a live of `width` × `height` at `fps` and `base_kbps`, best first: the bitrate down to half, then the
/// picture (fewer frames or fewer lines first, as `keep` says), then both, then a smaller picture again. Every rung has
/// at least [`MIN_KBPS`] and is cheaper than the one above it.
pub fn ladder(width: u32, height: u32, fps: u32, base_kbps: u32, keep: Keep) -> Vec<Rung> {
    let (w, h, f) = (width.max(2) & !1, height.max(2) & !1, fps.max(1));
    let k = |pct: u32| (u64::from(base_kbps) * u64::from(pct) / 100).max(u64::from(MIN_KBPS)) as u32;
    let top = Rung { width: w, height: h, fps: f, kbps: base_kbps.max(MIN_KBPS) };
    let mut out = vec![top, Rung { kbps: k(70), ..top }, Rung { kbps: k(50), ..top }];
    let less_frames = fewer(f).map(|nf| Rung { fps: nf, ..top });
    let less_lines = smaller(w, h).map(|(nw, nh)| Rung { width: nw, height: nh, ..top });
    let first = match keep {
        Keep::Sharpness => less_frames.or(less_lines),
        Keep::Smoothness => less_lines.or(less_frames),
    };
    if let Some(r) = first {
        out.push(Rung { kbps: k(40), ..r });
    }
    // both: fewer frames and fewer lines
    let both = match (less_frames, less_lines) {
        (Some(a), Some(b)) => Some(Rung { width: b.width, height: b.height, fps: a.fps, kbps: k(28) }),
        (Some(a), None) => fewer(a.fps).map(|nf| Rung { fps: nf, kbps: k(28), ..a }),
        (None, Some(b)) => smaller(b.width, b.height).map(|(nw, nh)| Rung { width: nw, height: nh, kbps: k(28), ..b }),
        (None, None) => None,
    };
    if let Some(r) = both {
        out.push(r);
        // a smaller picture again, at the fewer frames
        if let Some((nw, nh)) = smaller(r.width, r.height) {
            out.push(Rung { width: nw, height: nh, fps: r.fps, kbps: k(18) });
        }
    }
    // the last: 360 lines at 15 frames a second, a tenth of the rate (a connection of well under a megabit still
    // carries the live)
    if let Some(last) = out.last().copied().filter(|l| l.height > 360 || l.fps > 15) {
        let nw = if last.height > 360 { (u64::from(last.width) * 360 / u64::from(last.height)) as u32 & !1 } else { last.width };
        out.push(Rung { width: nw.max(2), height: last.height.min(360), fps: last.fps.min(15), kbps: k(10) });
    }
    // each picture in the top one's shape (never one rounded from another's rounding: 1280 × 720 is 640 × 360, not 638)
    for r in &mut out {
        r.width = ((u64::from(w) * u64::from(r.height) / u64::from(h)) as u32 & !1).max(2);
    }
    // every step down is cheaper than the one above it (a small live's rungs that all fell to the least bitrate are one)
    let mut kept: Vec<Rung> = Vec::with_capacity(out.len());
    for r in out {
        if kept.last().is_none_or(|p| r.kbps < p.kbps) {
            kept.push(r);
        }
    }
    kept
}

/// What a governed live is asked for: its top bitrate (0: from the recording's) and what its picture keeps longest.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, serde::Deserialize)]
pub struct GovernorAsk {
    #[serde(default)]
    pub kbps: u32,
    #[serde(default)]
    pub keep: Keep,
}

/// The most a governed live's top rung is given when not asked (kbit/s): what most platforms take for 1080p.
pub const AUTO_TOP_KBPS: u32 = 6000;

/// The ladder of a governed live of a recording `size` at `fps`, recorded at `recording_kbps` (0: automatic): its top
/// rung is the recording's picture, no larger than 1920 × 1080 (what the platforms take), at the asked bitrate or the
/// recording's (at most [`AUTO_TOP_KBPS`]).
pub fn live_ladder(size: (u32, u32), fps: u32, recording_kbps: u32, ask: &GovernorAsk) -> Vec<Rung> {
    let (mut w, mut h) = (size.0.max(2), size.1.max(2));
    if h > 1080 {
        w = (u64::from(w) * 1080 / u64::from(h)) as u32;
        h = 1080;
    }
    if w > 1920 {
        h = (u64::from(h) * 1920 / u64::from(w)) as u32;
        w = 1920;
    }
    let auto = if recording_kbps > 0 {
        recording_kbps
    } else {
        // the recording's own automatic rate (cast_encode::Settings::bitrate_bps): ~0.1 bit per pixel per frame
        (u64::from(w) * u64::from(h) * u64::from(fps.max(1)) / 10_000).clamp(2000, 80_000) as u32
    };
    let base = if ask.kbps > 0 { ask.kbps } else { auto.min(AUTO_TOP_KBPS) };
    ladder(w & !1, h & !1, fps, base.clamp(MIN_KBPS, 51_000), ask.keep)
}

/// What the destinations saw since the last look (the worst of them: one encoder feeds them all).
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Health {
    /// Media time waiting to be sent (our queue and the socket's unsent bytes), ms.
    pub backlog_ms: u32,
    /// Video frames left out since the last look (the connection could not take them).
    pub dropped: u64,
    /// What went out per second lately, kbit/s (while the connection is short, about what it carries).
    pub send_kbps: u32,
    /// At least one destination is connected (when none is, nothing is learnt about the uplink).
    pub connected: bool,
}

/// What [`Governor::tick`] decided.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Change {
    pub from: usize,
    pub to: usize,
    /// The video already queued is stale: the destinations drop it (the next frame is a keyframe).
    pub flush: bool,
}

/// Backlog above which the connection is short (ms of media waiting).
pub const CONGESTED_MS: u32 = 600;
/// Backlog above which it is short when it is also growing (by [`GROWING_MS`] in the last two seconds).
pub const RISING_MS: u32 = 300;
pub const GROWING_MS: u32 = 150;
/// Right after a step up, a smaller backlog already says the step did not fit.
pub const PROBATION_MS: u32 = 250;
/// Backlog under which the connection is healthy.
pub const HEALTHY_MS: u32 = 200;
/// The least time between two steps down (the one before must have had time to act).
pub const DOWN_GAP: Duration = Duration::from_millis(1000);
/// How long the connection must stay healthy before a step up. It doubles for a step that did not hold (congestion
/// within [`UP_PROBATION`] of it), each time, up to [`MAX_HOLD`]; a step's failures are forgotten after [`FORGET`].
pub const FIRST_HOLD: Duration = Duration::from_secs(10);
pub const MAX_HOLD: Duration = Duration::from_secs(120);
pub const UP_PROBATION: Duration = Duration::from_secs(15);
pub const FORGET: Duration = Duration::from_secs(180);
/// Looks kept for the trend (two seconds at four a second).
const TREND: usize = 8;

/// The governor: which rung the live uses, and its history.
#[derive(Clone, Debug)]
pub struct Governor {
    pub rungs: Vec<Rung>,
    pub at: usize,
    since_change: Option<Instant>,
    healthy_since: Option<Instant>,
    /// The last step up, and to which rung (on probation for [`UP_PROBATION`]).
    last_up: Option<(Instant, usize)>,
    /// Each rung's failed steps up into it: how many, and the last.
    fails: Vec<(u32, Option<Instant>)>,
    /// The last looks' backlogs (the trend).
    recent: std::collections::VecDeque<u32>,
    /// Looks in a row the backlog was over its mark: one look is a keyframe going out, not a short connection.
    streak: u32,
    /// Every change: (when, from, to).
    pub changes: Vec<(Instant, usize, usize)>,
}

impl Governor {
    pub fn new(rungs: Vec<Rung>) -> Governor {
        let n = rungs.len();
        Governor {
            rungs,
            at: 0,
            since_change: None,
            healthy_since: None,
            last_up: None,
            fails: vec![(0, None); n],
            recent: std::collections::VecDeque::with_capacity(TREND + 1),
            streak: 0,
            changes: Vec::new(),
        }
    }

    pub fn rung(&self) -> Rung {
        self.rungs[self.at.min(self.rungs.len().saturating_sub(1))]
    }

    /// How long the connection must stay healthy at `now` before the step up into rung `to`.
    pub fn hold_for(&self, to: usize, now: Instant) -> Duration {
        match self.fails.get(to) {
            Some((n, Some(last))) if *n > 0 && now.duration_since(*last) < FORGET => (FIRST_HOLD * 2u32.pow((*n).min(4))).min(MAX_HOLD),
            _ => FIRST_HOLD,
        }
    }

    /// A look at the destinations at `now`: the rung to change to, if any.
    pub fn tick(&mut self, now: Instant, h: &Health) -> Option<Change> {
        if !h.connected || self.rungs.is_empty() {
            self.healthy_since = None;
            self.recent.clear();
            return None;
        }
        let last = self.rungs.len() - 1;
        let oldest = if self.recent.len() >= TREND { self.recent.pop_front() } else { None };
        self.recent.push_back(h.backlog_ms);
        let probation = self.last_up.filter(|(u, _)| now.duration_since(*u) < UP_PROBATION);
        let rising = h.backlog_ms > RISING_MS && oldest.is_some_and(|o| h.backlog_ms > o + GROWING_MS);
        // over the mark for a while (a keyframe going out makes a backlog of half a second that drains by itself: the
        // mark must hold two looks, three for the lower mark of a step up on probation); frames lost, or far behind,
        // at once
        let over = h.backlog_ms > CONGESTED_MS || rising;
        let hot = over || (probation.is_some() && h.backlog_ms > PROBATION_MS);
        self.streak = if hot { self.streak + 1 } else { 0 };
        let congested = h.dropped > 0 || h.backlog_ms > 4 * CONGESTED_MS || (hot && self.streak >= if over { 2 } else { 3 });
        if congested {
            self.healthy_since = None;
            // a step up that did not hold: that step waits longer next time
            if let Some((_, into)) = probation {
                if let Some(f) = self.fails.get_mut(into) {
                    *f = (f.0 + 1, Some(now));
                }
                self.last_up = None;
            }
            let gap = if h.backlog_ms > 3 * CONGESTED_MS { DOWN_GAP / 2 } else { DOWN_GAP };
            if self.at == last || self.since_change.is_some_and(|c| now.duration_since(c) < gap) {
                return None;
            }
            // what the connection carried lately says how far down: the best rung that fits in 85 % of it; at least
            // one step (two when far behind)
            let fits = (h.send_kbps > 0).then(|| {
                let room = u64::from(h.send_kbps) * 85 / 100;
                self.rungs.iter().position(|r| u64::from(r.kbps + OVERHEAD_KBPS) <= room).unwrap_or(last)
            });
            let at_least = self.at + if h.backlog_ms > 4 * CONGESTED_MS { 2 } else { 1 };
            let to = fits.unwrap_or(0).max(at_least).min(last);
            self.recent.clear();
            self.streak = 0;
            return Some(self.go(now, to, true));
        }
        if h.backlog_ms < HEALTHY_MS {
            let since = *self.healthy_since.get_or_insert(now);
            if self.at > 0 {
                let hold = self.hold_for(self.at - 1, now);
                if now.duration_since(since) >= hold && self.since_change.is_none_or(|c| now.duration_since(c) >= hold) {
                    let to = self.at - 1;
                    self.last_up = Some((now, to));
                    self.healthy_since = Some(now);
                    return Some(self.go(now, to, false));
                }
            }
        } else {
            self.healthy_since = None;
        }
        None
    }

    fn go(&mut self, now: Instant, to: usize, flush: bool) -> Change {
        let c = Change { from: self.at, to, flush };
        self.changes.push((now, self.at, to));
        self.at = to;
        self.since_change = Some(now);
        c
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_ladder_goes_bitrate_first_then_the_picture_in_the_profiles_order() {
        let sharp = ladder(1920, 1080, 60, 6000, Keep::Sharpness);
        let pics: Vec<String> = sharp.iter().map(|r| format!("{} {}", r.picture(), r.kbps)).collect();
        assert_eq!(pics, ["1080p60 6000", "1080p60 4200", "1080p60 3000", "1080p30 2400", "720p30 1680", "540p30 1080", "360p15 600"]);
        assert_eq!(sharp[6].width, 640);
        let smooth = ladder(1920, 1080, 60, 6000, Keep::Smoothness);
        assert_eq!(smooth[3].picture(), "720p60", "a game keeps its frames longer");
        assert_eq!(smooth[3].width, 1280);
        assert_eq!(smooth[4].picture(), "720p30");
        assert!(sharp.windows(2).all(|w| w[1].kbps < w[0].kbps), "every step is cheaper: {sharp:?}");
        // an odd shape stays even and keeps its shape
        let odd = ladder(1366, 768, 30, 2500, Keep::Sharpness);
        assert!(odd.iter().all(|r| r.width % 2 == 0 && r.height % 2 == 0), "{odd:?}");
        assert_eq!(odd[3].fps, 20);
        assert_eq!((odd[4].width, odd[4].height), (1280, 720));
        // every picture keeps the top one's shape, however many steps down
        for (w, h) in [(1280u32, 720u32), (1920, 1080), (1366, 768), (2560, 1080)] {
            for r in ladder(w, h, 30, 4000, Keep::Sharpness) {
                let exact = f64::from(w) * f64::from(r.height) / f64::from(h);
                assert!((f64::from(r.width) - exact).abs() < 2.0, "{w}×{h}: {r:?}");
            }
        }
        // a small, slow live has a short ladder, never under the least bitrate, every step cheaper
        let tiny = ladder(640, 360, 15, 400, Keep::Sharpness);
        assert!(tiny.iter().all(|r| r.kbps >= MIN_KBPS), "{tiny:?}");
        assert!(tiny.windows(2).all(|w| w[1].kbps < w[0].kbps), "{tiny:?}");
    }

    /// A link of a given capacity, and a live sending what its rung says: what waits grows when the rung is above the
    /// capacity and drains when below. The governor looks every 250 ms.
    struct Link {
        capacity_kbps: f64,
        queued_bits: f64,
    }

    impl Link {
        fn step(&mut self, sending_kbps: f64, dt: f64) -> Health {
            let out = self.capacity_kbps.min(sending_kbps + self.queued_bits / 1000.0 / dt);
            self.queued_bits = (self.queued_bits + (sending_kbps - out) * 1000.0 * dt).max(0.0);
            // a queue past ~4 s of media is full: frames are dropped
            let backlog_ms = (self.queued_bits / sending_kbps.max(1.0)).round() as u32;
            let dropped = u64::from(backlog_ms > 4000);
            if dropped > 0 {
                self.queued_bits = sending_kbps * 1000.0 * 4.0;
            }
            Health { backlog_ms, dropped, send_kbps: out as u32, connected: true }
        }
    }

    fn run(g: &mut Governor, link: &mut Link, t0: Instant, from_s: f64, to_s: f64, capacity: f64, log: &mut Vec<(f64, usize)>) {
        link.capacity_kbps = capacity;
        let mut t = from_s;
        while t < to_s {
            let rung = g.rung();
            let h = link.step(f64::from(rung.kbps + OVERHEAD_KBPS), 0.25);
            if let Some(c) = g.tick(t0 + Duration::from_secs_f64(t), &h) {
                if c.flush {
                    link.queued_bits = 0.0;
                }
                log.push((t, c.to));
            }
            t += 0.25;
        }
    }

    /// The uplink drops from 8 to 2 Mbit/s: within 1,5 s the live steps down to a rung that fits (one jump, from what
    /// the connection carried), and stays where it fits; a try above that fails comes back within seconds and the
    /// next try at it waits longer. When the uplink comes back the live climbs one step at a time and is at the top
    /// again within a minute and a half.
    #[test]
    fn it_follows_the_uplink_down_fast_and_up_carefully() {
        let mut g = Governor::new(ladder(1920, 1080, 60, 6000, Keep::Sharpness));
        let mut link = Link { capacity_kbps: 8000.0, queued_bits: 0.0 };
        let t0 = Instant::now();
        let mut log = Vec::new();
        run(&mut g, &mut link, t0, 0.0, 10.0, 8000.0, &mut log);
        assert!(log.is_empty(), "a good uplink changes nothing: {log:?}");
        run(&mut g, &mut link, t0, 10.0, 60.0, 2000.0, &mut log);
        let first_down = log.first().expect("it stepped down").0 - 10.0;
        assert!(first_down <= 1.5, "the first step down {first_down} s after the uplink fell: {log:?}");
        let r = g.rung();
        assert!(f64::from(r.kbps + OVERHEAD_KBPS) <= 2000.0, "the live fits the uplink: {r:?} {log:?}");
        // the tries above what fits (rung 3 and up): few, each back down within a few seconds
        let tries = log.iter().filter(|(_, to)| *to < 4).count();
        assert!(tries <= 3, "few tries in 50 s: {log:?}");
        for w in log.windows(2).filter(|w| w[0].1 < 4 && w[1].1 >= 4) {
            assert!(w[1].0 - w[0].0 <= 5.0, "a try that does not fit comes back fast: {log:?}");
        }
        assert!(g.hold_for(3, t0 + Duration::from_secs(60)) > FIRST_HOLD, "it learnt to wait for that step: {log:?}");
        run(&mut g, &mut link, t0, 60.0, 200.0, 8000.0, &mut log);
        let back = log.iter().find(|(t, to)| *t >= 60.0 && *to == 0).expect("back at the top").0 - 60.0;
        assert!(back <= 90.0, "back at the top {back} s after the uplink came back: {log:?}");
        let ups: Vec<_> = log.iter().filter(|(t, _)| *t >= 60.0).collect();
        assert!(ups.windows(2).all(|w| w[1].1 + 1 == w[0].1), "one step at a time: {ups:?}");
        eprintln!("first step down {first_down:.2} s after the fall, back at the top {back:.2} s after the return: {log:?}");
    }

    /// An uplink just under a rung: the tries at it get rarer (the wait doubles each time), so the live does not see-saw.
    #[test]
    fn a_step_up_that_does_not_hold_waits_longer_next_time() {
        let rungs = ladder(1920, 1080, 30, 5000, Keep::Sharpness);
        let mut g = Governor::new(rungs.clone());
        let capacity = f64::from(rungs[1].kbps + OVERHEAD_KBPS) * 1.05;
        let mut link = Link { capacity_kbps: capacity, queued_bits: 0.0 };
        let t0 = Instant::now();
        let mut log = Vec::new();
        run(&mut g, &mut link, t0, 0.0, 300.0, capacity, &mut log);
        let tops: Vec<f64> = log.iter().filter(|(_, to)| *to == 0).map(|(t, _)| *t).collect();
        assert!(tops.len() <= 4, "at most a few tries at the top in five minutes: {log:?}");
        assert!(tops.windows(2).all(|w| w[1] - w[0] > 25.0), "each try waits longer: {tops:?} {log:?}");
        assert_eq!(g.at, 1, "{log:?}");
    }

    /// A governed live's top rung: the recording's picture up to 1080 lines, its rate or the asked one, at most 6 Mbit/s
    /// when not asked.
    #[test]
    fn the_live_ladder_starts_at_the_recordings_picture() {
        let auto = GovernorAsk::default();
        let r = live_ladder((2560, 1440), 60, 0, &auto);
        assert_eq!((r[0].width, r[0].height, r[0].fps, r[0].kbps), (1920, 1080, 60, AUTO_TOP_KBPS));
        assert_eq!(live_ladder((1280, 720), 30, 2500, &auto)[0].kbps, 2500, "the recording's own rate when lower");
        assert_eq!(live_ladder((1920, 1080), 60, 12_000, &GovernorAsk { kbps: 4500, ..auto })[0].kbps, 4500, "the asked one");
        let wide = live_ladder((3840, 1080), 30, 0, &auto);
        assert_eq!((wide[0].width, wide[0].height), (1920, 540), "no wider than 1920");
        assert_eq!(live_ladder((1920, 1080), 60, 0, &GovernorAsk { keep: Keep::Smoothness, ..auto })[3].fps, 60);
    }

    /// No connection, no learning: nothing changes while every destination is reconnecting; at the bottom it stays.
    #[test]
    fn without_a_connection_or_at_the_bottom_nothing_changes() {
        let mut g = Governor::new(ladder(1280, 720, 30, 3000, Keep::Sharpness));
        let now = Instant::now();
        assert_eq!(g.tick(now, &Health { backlog_ms: 9000, dropped: 5, send_kbps: 0, connected: false }), None);
        let last = g.rungs.len() - 1;
        let mut t = now;
        for _ in 0..40 {
            t += Duration::from_millis(250);
            g.tick(t, &Health { backlog_ms: 9000, dropped: 3, send_kbps: 0, connected: true });
        }
        assert_eq!(g.at, last);
        assert_eq!(g.tick(t + Duration::from_secs(2), &Health { backlog_ms: 9000, dropped: 3, send_kbps: 0, connected: true }), None);
    }
}
