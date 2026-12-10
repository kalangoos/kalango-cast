//! The recording's mix: the one sound everyone hears.
//!
//! **Model.** A recording captures S sounds, its sources, each allowed by the person: the computer's, the microphone,
//! each media file of its scenes, each program's. Its MP4 has 1 + S sound tracks (none without a source):
//!
//! - the **first** is the **mix**, the only one enabled (`tkhd`), so the one players, sites and editors that take one
//!   track play: the sum, sample by sample at its media time, of every source [`summed`] (all of them, but a program's
//!   when the computer's sound is there: that one has it already, and it would be heard twice);
//! - the **others** are the sources, each alone, in the recorder's order, named after it ("Microfone", "Som do
//!   computador", "Som de Firefox"), for editing; each also goes to its ISO file.
//!
//! The live carries the mix alone; a clip (the replay buffer, a format's file) has the recording's tracks.
//!
//! What a source gives is taken once, where it comes in ([`crate::recorder`]): muted (the microphone by its own mute,
//! the others with the computer's; the panic key mutes both), it is silence from that moment; in a pause nothing of any
//! is taken; a microphone that gives nothing (none plugged in, or the sound server linked it to an output, see
//! `cast_capture::audio`) gives nothing, and its track is silence. The mix sums those very 20 ms, the ones its own track
//! encodes: it can never hear what that track does not.
//!
//! **Invariants** (the class test in `recorder.rs` runs every combination of them):
//!
//! 1. At every sample, a source is in the mix iff it is summed and heard on its own track then: a mute, the panic key or
//!    a pause takes a voice out of both at the same sample.
//! 2. A source's track holds that source only; a source not allowed is in no track, the mix included.
//! 3. The mix never stops for a source that stopped giving (or never gave): what it has not given when the one ahead
//!    is [`WAIT`] past it is silence in the mix, which goes on (the live with it) that far behind; a source silent for
//!    [`GONE`] (unplugged, never there) is not waited for at all, and the mix is back at the pace of the others.
//! 4. Below [`CEILING`] the mix is the plain sum, each source at its own level; above, a limiter brings it under the
//!    ceiling smoothly (instant attack, a release of [`RELEASE_S`]): never over it, never a jump the sum did not have.
//! 5. Nothing is allocated per 20 ms: the sum is kept in a ring made once.

use cast_capture::AudioTarget;
use cast_encode::opus::FRAME_SAMPLES;

/// Samples (per channel) a second.
const RATE: u64 = 48_000;
/// Interleaved channels.
const CH: usize = 2;
/// 20 ms, in samples (per channel).
const FRAME: u64 = FRAME_SAMPLES as u64;

/// How far (samples) a source may be behind the one ahead before the mix goes on without it: a few of the sound
/// server's largest periods (8192 samples), so that one that is merely late is always summed.
pub(crate) const WAIT: u64 = RATE * 400 / 1000;

/// A source that gave nothing for this long (samples) while another went on is gone (unplugged, or never there): the
/// mix no longer waits for it, so that it is not [`WAIT`] behind for the rest of the recording (the live with it). Back,
/// it is summed again from where the mix is (what it gives for moments already out is on its own track only).
pub(crate) const GONE: u64 = RATE * 2;

/// What is summed before it goes out: 1 s (a whole number of 20 ms, more than [`WAIT`]).
const RING: u64 = RATE;

/// The mix's ceiling: −1 dBFS.
pub(crate) const CEILING: f32 = 0.891_250_9;

/// The limiter's release, s.
const RELEASE_S: f32 = 0.1;

/// Which of a recording's sources are summed into its mix: all, but a program's when the computer's sound is there
/// (what the program plays is in it already: summed, it would be heard twice as loud). Each stays a track of its own.
pub(crate) fn summed(targets: &[(AudioTarget, String)]) -> Vec<bool> {
    let computer = targets.iter().any(|(t, _)| matches!(t, AudioTarget::Desktop { .. }));
    targets.iter().map(|(t, _)| !(computer && matches!(t, AudioTarget::App { .. }))).collect()
}

/// The sample (per channel, at 48 kHz) of media time `ns`.
fn sample_at(ns: u64) -> u64 {
    ((ns as u128 * RATE as u128 + 500_000_000) / 1_000_000_000) as u64
}

/// Sums the sources' 20 ms by their media time, sample by sample, into the mix's 20 ms, in order and without holes.
pub(crate) struct Mixdown {
    /// For each source: whether it is summed ([`summed`]).
    summed: Vec<bool>,
    /// For each source summed: the sample after the last one it gave (the mix's first sound, for one that gave nothing
    /// yet); None for one not summed.
    ends: Vec<Option<u64>>,
    /// The first sample of the next 20 ms to go out (a whole number of 20 ms from the recording's start).
    base: u64,
    /// Something was summed: the mix starts [`WAIT`] before the first sound (the writer puts silence before it).
    started: bool,
    /// The sum from `base` on: sample `s` at `(s % RING) * CH` (made once).
    ring: Vec<f32>,
    /// The 20 ms going out (made once).
    out: Vec<f32>,
    limiter: Limiter,
}

impl Mixdown {
    pub(crate) fn new(summed: Vec<bool>) -> Mixdown {
        Mixdown {
            ends: summed.iter().map(|s| s.then_some(0)).collect(),
            summed,
            base: 0,
            started: false,
            ring: vec![0.0; RING as usize * CH],
            out: vec![0.0; FRAME as usize * CH],
            limiter: Limiter::new(),
        }
    }

    /// Source `source`'s 20 ms (interleaved stereo, as its own track encodes them), its first sample at media time
    /// `pts_ns`. `out` gets each 20 ms of the mix that is whole now, in order: its media time and its samples.
    pub(crate) fn add(&mut self, source: usize, pts_ns: u64, pcm: &[f32], out: &mut impl FnMut(u64, &[f32])) {
        if !self.summed.get(source).copied().unwrap_or(false) {
            return;
        }
        let start = sample_at(pts_ns);
        let end = start + (pcm.len() / CH) as u64;
        if !self.started {
            // (a source that starts a little earlier but comes later is summed whole)
            self.started = true;
            self.base = start.saturating_sub(WAIT) / FRAME * FRAME;
            // the others are waited for from this first sound on (one that never comes, until it is gone)
            for e in self.ends.iter_mut().flatten() {
                *e = start;
            }
        }
        // what would not fit goes out first: a source this far ahead has the others' part as silence
        while end > self.base + RING {
            self.emit(out);
        }
        // (what is already out, a source that came back late, is left out of the mix: it is on its own track)
        for s in start.max(self.base)..end {
            let (r, i) = ((s % RING) as usize * CH, (s - start) as usize * CH);
            self.ring[r] += pcm[i];
            self.ring[r + 1] += pcm[i + 1];
        }
        if let Some(e) = self.ends[source].as_mut() {
            *e = (*e).max(end);
        }
        self.ready(out);
    }

    /// The sample after the last one any source gave.
    fn lead(&self) -> u64 {
        self.ends.iter().flatten().max().copied().unwrap_or(0)
    }

    /// Lets out each 20 ms every source has given, or that the one ahead is [`WAIT`] past: what a source has not given
    /// by then (it stopped, or never gave anything) is silence in it, and the mix goes on that far behind; one silent for
    /// [`GONE`] is not waited for. A source back from a pause in its sound gives from about where the one ahead is:
    /// summed again from its first sample.
    fn ready(&mut self, out: &mut impl FnMut(u64, &[f32])) {
        loop {
            let (next, lead) = (self.base + FRAME, self.lead());
            let waited = |e: u64| e < next && lead < next + WAIT && e + GONE >= lead;
            if lead < next || self.ends.iter().flatten().any(|&e| waited(e)) {
                return;
            }
            self.emit(out);
        }
    }

    /// The end: everything summed goes out (the last 20 ms padded with silence).
    pub(crate) fn finish(&mut self, out: &mut impl FnMut(u64, &[f32])) {
        let lead = self.lead();
        while self.base < lead {
            self.emit(out);
        }
    }

    fn emit(&mut self, out: &mut impl FnMut(u64, &[f32])) {
        // (`base` and the ring are whole 20 ms: a slot never wraps)
        let from = (self.base % RING) as usize * CH;
        let slot = &mut self.ring[from..from + FRAME as usize * CH];
        self.out.copy_from_slice(slot);
        slot.fill(0.0);
        self.limiter.run(&mut self.out);
        out(self.base * 1_000_000_000 / RATE, &self.out);
        self.base += FRAME;
    }
}

/// Keeps the mix under [`CEILING`]: a peak follower (instant attack, exponential release, both channels together) and
/// the gain that brings it to the ceiling. Below the ceiling the gain is 1, exactly; the gain moves with the follower,
/// which moves with the sound, so it never jumps on its own.
struct Limiter {
    env: f32,
    release: f32,
}

impl Limiter {
    fn new() -> Limiter {
        Limiter { env: 0.0, release: (-1.0 / (RELEASE_S * RATE as f32)).exp() }
    }

    fn run(&mut self, pcm: &mut [f32]) {
        for lr in pcm.as_chunks_mut::<CH>().0 {
            // (a broken sample never reaches the encoder)
            for s in lr.iter_mut().filter(|s| !s.is_finite()) {
                *s = 0.0;
            }
            let peak = lr.iter().fold(0f32, |m, s| m.max(s.abs()));
            self.env = peak.max(self.env * self.release);
            if self.env > CEILING {
                // (the clamp only takes the float's last bit of rounding off the peak)
                let g = CEILING / self.env;
                lr.iter_mut().for_each(|s| *s = (*s * g).clamp(-CEILING, CEILING));
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn frame(v: f32) -> Vec<f32> {
        vec![v; FRAME as usize * CH]
    }

    /// Sources that never line up are summed sample by sample, at their media time: where both gave, both are there.
    #[test]
    fn sources_are_summed_at_their_own_samples() {
        let mut m = Mixdown::new(vec![true, true]);
        let mut got: Vec<(u64, Vec<f32>)> = Vec::new();
        let mut out = |pts: u64, pcm: &[f32]| got.push((pts, pcm.to_vec()));
        // one from 0, the other from 5 ms (240 samples) on
        for k in 0..10u64 {
            m.add(0, k * 20_000_000, &frame(0.25), &mut out);
            m.add(1, 5_000_000 + k * 20_000_000, &frame(0.125), &mut out);
        }
        m.finish(&mut out);
        let pts: Vec<u64> = got.iter().map(|(p, _)| *p).collect();
        assert_eq!(pts, (0..11).map(|k| k * 20_000_000).collect::<Vec<_>>(), "every 20 ms, in order, to the last sample given");
        let all: Vec<f32> = got.iter().flat_map(|(_, p)| p.iter().step_by(2).copied()).collect();
        assert!(all[..240].iter().all(|s| *s == 0.25));
        assert!(all[240..9600].iter().all(|s| *s == 0.375), "both");
        assert!(all[9600..9840].iter().all(|s| *s == 0.125));
        assert!(all[9840..].iter().all(|s| *s == 0.0));
    }

    /// A source that is late (within the wait) is waited for; one that stopped giving is not, for longer than the wait:
    /// the mix goes on with silence in its place, and what it gives when it comes back is summed again.
    #[test]
    fn a_late_source_is_waited_for_and_a_stopped_one_is_not() {
        let mut m = Mixdown::new(vec![true, true]);
        let got: std::cell::RefCell<Vec<(u64, f32)>> = Default::default();
        let mut out = |pts: u64, pcm: &[f32]| got.borrow_mut().push((pts, pcm[0]));
        m.add(1, 0, &frame(0.125), &mut out);
        for k in 0..10u64 {
            m.add(0, k * 20_000_000, &frame(0.25), &mut out);
        }
        assert_eq!(*got.borrow(), [(0, 0.375)], "the second is 180 ms late: waited for");
        for k in 10..60u64 {
            m.add(0, k * 20_000_000, &frame(0.25), &mut out);
        }
        // it stopped at 20 ms: what is more than 400 ms behind the first goes out without it
        assert_eq!(got.borrow().len() as u64, (60 * FRAME - WAIT) / FRAME, "{got:?}");
        assert!(got.borrow()[1..].iter().all(|(_, s)| *s == 0.25));
        // back (its own time: 1.2 s on), it is summed again
        let before = got.borrow().len();
        for k in 60..80u64 {
            m.add(0, k * 20_000_000, &frame(0.25), &mut out);
            m.add(1, k * 20_000_000, &frame(0.125), &mut out);
        }
        m.finish(&mut out);
        let got = got.into_inner();
        assert!(got[before..].iter().all(|(_, s)| *s == 0.25 || *s == 0.375));
        assert_eq!(got.iter().filter(|(p, _)| *p >= 1_200_000_000).map(|(_, s)| *s).collect::<Vec<_>>(), vec![0.375; 20]);
        assert_eq!(got.len(), 80, "nothing twice, no hole");
    }

    /// A source gone for [`GONE`] (unplugged, or never there) is no longer waited for: until then the mix is at most
    /// [`WAIT`] behind the one ahead, after it, at its pace.
    #[test]
    fn a_source_gone_is_not_waited_for() {
        for gives in [true, false] {
            let mut m = Mixdown::new(vec![true, true]);
            let n = std::cell::Cell::new(0u64);
            let mut out = |_: u64, _: &[f32]| n.set(n.get() + 1);
            // the second gives 20 ms and goes, or never gives anything
            if gives {
                m.add(1, 0, &frame(0.125), &mut out);
            }
            for k in 0..200u64 {
                m.add(0, k * 20_000_000, &frame(0.25), &mut out);
                let (lead, behind) = ((k + 1) * FRAME, (k + 1 - n.get()) * FRAME);
                if lead <= GONE {
                    assert!(behind <= WAIT + FRAME, "{gives} {k}: {behind}");
                } else if lead > GONE + FRAME {
                    assert_eq!(behind, 0, "{gives} {k}: gone, not waited for");
                }
            }
        }
    }

    /// A program's sound is not summed with the computer's (which has it); without it, every source is.
    #[test]
    fn a_program_is_never_heard_twice() {
        let app = || (AudioTarget::App { app: cast_capture::AppSound { binary: String::new(), name: "Firefox".into() } }, String::new());
        let desktop = || (AudioTarget::Desktop { sink: None }, String::new());
        let mic = || (AudioTarget::Mic { source: None }, String::new());
        let media = || (AudioTarget::Media { path: "/v/a.mkv".into() }, String::new());
        assert_eq!(summed(&[desktop(), mic(), app(), media(), app()]), [true, true, false, true, false]);
        assert_eq!(summed(&[mic(), app(), app()]), [true, true, true], "without the computer's sound, each is heard");
        assert!(summed(&[]).is_empty());
    }

    /// Under the ceiling the mix is the plain sum; over it, never over the ceiling, and no sample jumps further than the
    /// sum did (no click); the gain comes back by itself, smoothly.
    #[test]
    fn the_limiter_keeps_under_the_ceiling_without_a_click() {
        let mut m = Mixdown::new(vec![true, true]);
        let mut mix: Vec<f32> = Vec::new();
        let mut out = |_: u64, pcm: &[f32]| mix.extend(pcm.iter().step_by(2));
        // two sines of 0.3, then of 0.7 (summed: 1.4), then of 0.3 again; 440 and 660 Hz
        let sine = |k: u64, f: f64, a: f64| -> Vec<f32> {
            (0..FRAME)
                .flat_map(|i| {
                    let s = (a * (2.0 * std::f64::consts::PI * f * (k * FRAME + i) as f64 / RATE as f64).sin()) as f32;
                    [s, s]
                })
                .collect()
        };
        let level = |k: u64| if (50..100).contains(&k) { 0.7 } else { 0.3 };
        let mut sum: Vec<f32> = Vec::new();
        for k in 0..200u64 {
            let (a, b) = (sine(k, 440.0, level(k)), sine(k, 660.0, level(k)));
            sum.extend(a.iter().zip(&b).step_by(2).map(|(x, y)| x + y));
            m.add(0, k * 20_000_000, &a, &mut out);
            m.add(1, k * 20_000_000, &b, &mut out);
        }
        m.finish(&mut out);
        assert_eq!(mix.len(), sum.len());
        assert!(mix.iter().all(|s| s.abs() <= CEILING), "never over the ceiling");
        assert_eq!(&mix[..50 * FRAME as usize], &sum[..50 * FRAME as usize], "under it: the plain sum");
        let step = |v: &[f32]| v.windows(2).map(|w| (w[1] - w[0]).abs()).fold(0f32, f32::max);
        assert!(step(&mix) <= step(&sum) * 1.0001, "a click: {} > {}", step(&mix), step(&sum));
        // a second after the loud part, the sum again
        assert_eq!(&mix[150 * FRAME as usize..], &sum[150 * FRAME as usize..], "the gain came back");
    }

    /// Nothing is allocated per 20 ms.
    #[test]
    fn the_mix_allocates_nothing_per_frame() {
        let mut m = Mixdown::new(vec![true, true, true]);
        let (a, b) = (frame(0.1), frame(0.2));
        let mut n = 0u64;
        let mut out = |_: u64, pcm: &[f32]| n += pcm.len() as u64;
        for k in 0..50u64 {
            m.add(0, k * 20_000_000, &a, &mut out);
            m.add(1, k * 20_000_000 + 1_000_000, &b, &mut out);
        }
        let before = crate::counting::allocations();
        let t = std::time::Instant::now();
        for k in 50..500u64 {
            m.add(0, k * 20_000_000, &a, &mut out);
            m.add(1, k * 20_000_000 + 1_000_000, &b, &mut out);
        }
        let spent = t.elapsed();
        assert_eq!(crate::counting::allocations(), before);
        assert!(n > 0);
        // (what it costs: printed, for the record; a 20 ms frame of sound is 20 000 µs)
        eprintln!("the mix of 2 sources: {:.1} µs per 20 ms frame", spent.as_secs_f64() * 1e6 / 450.0);
    }
}
