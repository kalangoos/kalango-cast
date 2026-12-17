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
//! `cast_capture::audio`) gives nothing, and its track is silence.
//!
//! Every track goes out from here, on one grid: each source's samples are placed at their media time, and every 20 ms
//! the mix and each source's 20 ms go out together, the source's silent where it gave nothing. So the mix is the sum of
//! what its tracks hold, sample by sample, and nothing else: what comes too late for its 20 ms is in neither.
//!
//! **Invariants** (the class test in `recorder.rs` runs every combination of them):
//!
//! 1. At every sample, a source is in the mix iff it is summed and on its own track then: a mute, the panic key or a
//!    pause takes a voice out of both at the same sample; a source back after it was gone is in both from its first
//!    sample (the mix stays [`BACK`] behind the one ahead).
//! 2. A source's track holds that source only; a source not allowed is in no track, the mix included.
//! 3. Every track starts at the recording's start, with the mix, and is as long: silence where its source gave nothing
//!    (none plugged in, gone a while, gone for good), never shorter, never a hole; its ISO file the same. With no source
//!    giving anything, the recording's clock lets them out ([`Mixdown::tick`], [`LATE`] behind it), to its end.
//! 4. The mix never stops for a source that stopped giving (or never gave): what it has not given when the one ahead
//!    is [`WAIT`] past it is silence, and the mix goes on (the live with it) that far behind; a source silent for
//!    [`GONE`] (unplugged, never there) is not waited for at all, and the mix is back at the pace of the others.
//! 5. Below [`CEILING`] the mix is the plain sum, each source at its own level; above, a limiter brings it under the
//!    ceiling smoothly (instant attack, a release of [`RELEASE_S`]): never over it, never a jump the sum did not have.
//! 6. Nothing is allocated per 20 ms: each source's samples wait in a ring made once.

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
/// mix no longer waits for it, so that it is not [`WAIT`] behind for the rest of the recording (the live with it).
pub(crate) const GONE: u64 = RATE * 2;

/// How far (samples) behind the source ahead the tracks always go out: a source back after it was gone (nothing waits
/// for it) gives from about where the others are, late by one period of the sound server at most (1024 samples
/// usually, 4096 for the largest most devices take): its first sample has not gone out yet, and it is on its track and
/// in the mix from there. Older than that, it is in neither.
pub(crate) const BACK: u64 = RATE * 100 / 1000;

/// What each source keeps before it goes out: 1 s (a whole number of 20 ms, more than [`WAIT`] and [`BACK`]).
const RING: u64 = RATE;

/// How far (samples) behind the recording's clock the tracks go out at the latest, whatever the sources gave: far more
/// than a source's own delay (a period of the sound server, its device's latency), so that the clock never takes the
/// place of a sound still coming; within what a source keeps ([`RING`]).
pub(crate) const LATE: u64 = RING - BACK;

/// The mix's ceiling: −1 dBFS.
pub(crate) const CEILING: f32 = 0.891_250_9;

/// The limiter's release, s.
const RELEASE_S: f32 = 0.1;

/// The track of the mix in what [`Mixdown`] gives out; source `k`'s is `k + 1`.
pub(crate) const MIX: usize = 0;

/// Which of a recording's sources are summed into its mix: all, but a program's when the computer's sound is there
/// (what the program plays is in it already: summed, it would be heard twice as loud). Each stays a track of its own.
pub(crate) fn summed(targets: &[(AudioTarget, String)]) -> Vec<bool> {
    let computer = targets.iter().any(|(t, _)| matches!(t, AudioTarget::Desktop { .. }));
    targets.iter().map(|(t, _)| !(computer && matches!(t, AudioTarget::App { .. }))).collect()
}

/// The sample (per channel, at 48 kHz) of media time `ns`.
pub(crate) fn sample_at(ns: u64) -> u64 {
    ((ns as u128 * RATE as u128 + 500_000_000) / 1_000_000_000) as u64
}

/// Places the sources' samples by their media time and lets out, every 20 ms in order and without holes, the mix (their
/// sum) and each source's own 20 ms.
pub(crate) struct Mixdown {
    /// For each source: whether it is summed ([`summed`]).
    summed: Vec<bool>,
    /// For each source: the sample after the last one it gave (the mix's first sound, for one that gave nothing yet).
    ends: Vec<u64>,
    /// The first sample of the next 20 ms to go out (a whole number of 20 ms from the recording's start).
    base: u64,
    /// Something was given, or the clock went past [`LATE`]: the tracks go out from the recording's start.
    started: bool,
    /// Each source's samples from `base` on: source `k`'s sample `s` at `(k * RING + s % RING) * CH` (made once).
    rings: Vec<f32>,
    /// The mix's 20 ms going out (made once).
    out: Vec<f32>,
    limiter: Limiter,
}

impl Mixdown {
    pub(crate) fn new(summed: Vec<bool>) -> Mixdown {
        Mixdown {
            ends: vec![0; summed.len()],
            rings: vec![0.0; summed.len() * RING as usize * CH],
            summed,
            base: 0,
            started: false,
            out: vec![0.0; FRAME as usize * CH],
            limiter: Limiter::new(),
        }
    }

    /// Source `source`'s samples (interleaved stereo), the first at sample `at` of media time (each source's follow on
    /// from where its last ended, or from later: what is between is silence). `out` gets each 20 ms that is whole now,
    /// in order: its track ([`MIX`], or `k + 1` for source `k`), its media time and its samples.
    pub(crate) fn add(&mut self, source: usize, at: u64, pcm: &[f32], out: &mut impl FnMut(usize, u64, &[f32])) {
        if source >= self.summed.len() || pcm.is_empty() {
            return;
        }
        let end = at + (pcm.len() / CH) as u64;
        if !self.started {
            // every track from the recording's start (the clock starts them in its first second, at the latest)
            self.started = true;
            // the others are waited for from this first sound on (one that never comes, until it is gone)
            self.ends.fill(at);
        }
        // what would not fit goes out first: a source this far ahead has the others' part as silence
        while end > self.base + RING {
            self.emit(out);
        }
        // (what is already out is in no track: too late for its 20 ms)
        let ring = &mut self.rings[source * RING as usize * CH..(source + 1) * RING as usize * CH];
        for s in at.max(self.base)..end {
            let (r, i) = ((s % RING) as usize * CH, (s - at) as usize * CH);
            ring[r..r + CH].copy_from_slice(&pcm[i..i + CH]);
        }
        self.ends[source] = self.ends[source].max(end);
        self.ready(out);
    }

    /// The sample after the last one any source gave.
    fn lead(&self) -> u64 {
        self.ends.iter().max().copied().unwrap_or(0)
    }

    /// Lets out each 20 ms [`BACK`] behind the one ahead that every source summed has given, or that the one ahead is
    /// [`WAIT`] past: what a source has not given by then (it stopped, or never gave anything) is silence in it, and the
    /// mix goes on that far behind; one silent for [`GONE`] is not waited for, nor one not summed (its track only: the
    /// live, which carries the mix, never waits for it). A source back from a pause in its sound gives from about where
    /// the one ahead is: placed again from its first sample.
    fn ready(&mut self, out: &mut impl FnMut(usize, u64, &[f32])) {
        loop {
            let (next, lead) = (self.base + FRAME, self.lead());
            let waited = |(e, summed): (&u64, &bool)| *summed && *e < next && lead < next + WAIT && *e + GONE >= lead;
            if lead < next + BACK || self.ends.iter().zip(&self.summed).any(waited) {
                return;
            }
            self.emit(out);
        }
    }

    /// The recording's clock is at sample `now`: what is [`LATE`] behind it goes out, whatever the sources gave (none
    /// gives anything: every track is silence there, the mix too, and the live with it).
    pub(crate) fn tick(&mut self, now: u64, out: &mut impl FnMut(usize, u64, &[f32])) {
        let until = now.saturating_sub(LATE);
        if until < FRAME || self.summed.is_empty() {
            return;
        }
        // (the sources that never gave are waited for from the start, until they are gone)
        self.started = true;
        while self.base + FRAME <= until {
            self.emit(out);
        }
    }

    /// The end, the clock at sample `now`: everything given goes out, every track to the same end, the clock's or the
    /// last sample given (the last 20 ms padded with silence).
    pub(crate) fn finish(&mut self, now: u64, out: &mut impl FnMut(usize, u64, &[f32])) {
        let end = self.lead().max(now);
        if self.summed.is_empty() || end == 0 {
            return;
        }
        self.started = true;
        while self.base < end {
            self.emit(out);
        }
    }

    fn emit(&mut self, out: &mut impl FnMut(usize, u64, &[f32])) {
        // (`base` and the ring are whole 20 ms: a slot never wraps)
        let (len, from) = (FRAME as usize * CH, (self.base % RING) as usize * CH);
        let pts = self.base * 1_000_000_000 / RATE;
        self.out.fill(0.0);
        for (k, summed) in self.summed.iter().enumerate() {
            let at = k * RING as usize * CH + from;
            let slot = &mut self.rings[at..at + len];
            if *summed {
                self.out.iter_mut().zip(slot.iter()).for_each(|(m, s)| *m += *s);
            }
            out(k + 1, pts, slot);
            slot.fill(0.0);
        }
        self.limiter.run(&mut self.out);
        out(MIX, pts, &self.out);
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
        let mut out = |track: usize, pts: u64, pcm: &[f32]| {
            if track == MIX {
                got.push((pts, pcm.to_vec()))
            }
        };
        // one from 0, the other from 5 ms (240 samples) on
        for k in 0..10u64 {
            m.add(0, k * FRAME, &frame(0.25), &mut out);
            m.add(1, 240 + k * FRAME, &frame(0.125), &mut out);
        }
        m.finish(0, &mut out);
        let pts: Vec<u64> = got.iter().map(|(p, _)| *p).collect();
        assert_eq!(pts, (0..11).map(|k| k * 20_000_000).collect::<Vec<_>>(), "every 20 ms, in order, to the last sample given");
        let all: Vec<f32> = got.iter().flat_map(|(_, p)| p.iter().step_by(2).copied()).collect();
        assert!(all[..240].iter().all(|s| *s == 0.25));
        assert!(all[240..9600].iter().all(|s| *s == 0.375), "both");
        assert!(all[9600..9840].iter().all(|s| *s == 0.125));
        assert!(all[9840..].iter().all(|s| *s == 0.0));
    }

    /// Each source goes out on the mix's grid, from its start to its end, silence where it gave nothing (before its
    /// first sound, in a gap, after it stopped): the mix, at every sample, is the sum of what its tracks hold.
    #[test]
    fn every_track_goes_out_with_the_mix_and_the_mix_is_their_sum() {
        let mut m = Mixdown::new(vec![true, true, false]);
        let mut got: Vec<Vec<(u64, f32)>> = vec![Vec::new(); 4];
        let mut out = |track: usize, pts: u64, pcm: &[f32]| got[track].extend(pcm.iter().step_by(2).map(|s| (pts, *s)));
        // the first all along, the second from 300 ms to 600 ms, the third (not summed) from 100 ms on
        for k in 0..50u64 {
            m.add(0, k * FRAME, &frame(0.25), &mut out);
            if (15..30).contains(&k) {
                m.add(1, k * FRAME + 7, &frame(0.125), &mut out);
            }
            if k >= 5 {
                m.add(2, k * FRAME + 3, &frame(0.5), &mut out);
            }
        }
        m.finish(0, &mut out);
        let len = got[MIX].len();
        assert!(len >= 50 * FRAME as usize, "the mix is short: {len}");
        for (t, v) in got.iter().enumerate() {
            assert_eq!(v.len(), len, "track {t} as long as the mix");
            assert_eq!(v.first().map(|x| x.0), Some(0), "track {t} starts with the mix");
        }
        for (p, ((mix, a), b)) in got[MIX].iter().zip(&got[1]).zip(&got[2]).enumerate() {
            assert_eq!(mix.1, a.1 + b.1, "the mix at {p} is the sum of the tracks summed");
        }
        assert!(got[2][..15 * FRAME as usize + 7].iter().all(|x| x.1 == 0.0) && got[2][30 * FRAME as usize + 7..].iter().all(|x| x.1 == 0.0));
        assert!(got[2][15 * FRAME as usize + 7..30 * FRAME as usize + 7].iter().all(|x| x.1 == 0.125));
        assert!(got[3][5 * FRAME as usize + 3..50 * FRAME as usize + 3].iter().all(|x| x.1 == 0.5), "a source not summed has its track");
    }

    /// With no source giving anything (every device unplugged, none there), the recording's clock lets every track out,
    /// silent, from the start, [`LATE`] behind it, and to its end at the end; a source that comes later is placed at its
    /// own time, in its track and in the mix.
    #[test]
    fn the_clock_lets_every_track_out_when_no_sound_comes() {
        let mut m = Mixdown::new(vec![true, true]);
        let got: std::cell::RefCell<Vec<Vec<f32>>> = std::cell::RefCell::new(vec![Vec::new(); 3]);
        let mut out = |track: usize, _: u64, pcm: &[f32]| got.borrow_mut()[track].extend(pcm.iter().step_by(2));
        for k in 0..300u64 {
            m.tick(k * RATE / 100, &mut out);
        }
        let now = 299 * RATE / 100;
        let lens: Vec<usize> = got.borrow().iter().map(Vec::len).collect();
        assert!(lens.iter().all(|n| *n as u64 == (now - LATE) / FRAME * FRAME), "{lens:?}");
        assert!(got.borrow().iter().flatten().all(|s| *s == 0.0), "silence");
        // the second comes, at 3 s
        for k in 0..50u64 {
            m.add(1, 3 * RATE + k * FRAME, &frame(0.5), &mut out);
            m.tick(3 * RATE + (k + 1) * FRAME, &mut out);
        }
        m.finish(3 * RATE + 50 * FRAME + 7, &mut out);
        let got = got.into_inner();
        let len = got[MIX].len();
        assert_eq!(len as u64, 3 * RATE + 51 * FRAME, "to the clock's end, in whole 20 ms");
        assert!(got.iter().all(|t| t.len() == len), "every track to the same end");
        assert!(got[2][3 * RATE as usize..(3 * RATE + 50 * FRAME) as usize].iter().all(|s| *s == 0.5));
        assert_eq!(got[MIX], got[2], "the mix: the one that gave");
        assert!(got[1].iter().all(|s| *s == 0.0), "the other: silence to the end");
    }

    /// A source that is late (within the wait) is waited for; one that stopped giving is not, for longer than the wait:
    /// the mix goes on with silence in its place, and what it gives when it comes back is summed again.
    #[test]
    fn a_late_source_is_waited_for_and_a_stopped_one_is_not() {
        let mut m = Mixdown::new(vec![true, true]);
        let got: std::cell::RefCell<Vec<(u64, f32)>> = Default::default();
        let mut out = |track: usize, pts: u64, pcm: &[f32]| {
            if track == MIX {
                got.borrow_mut().push((pts, pcm[0]))
            }
        };
        m.add(1, 0, &frame(0.125), &mut out);
        for k in 0..10u64 {
            m.add(0, k * FRAME, &frame(0.25), &mut out);
        }
        assert_eq!(*got.borrow(), [(0, 0.375)], "the second is 180 ms late: waited for");
        for k in 10..60u64 {
            m.add(0, k * FRAME, &frame(0.25), &mut out);
        }
        // it stopped at 20 ms: what is more than 400 ms behind the first goes out without it
        assert_eq!(got.borrow().len() as u64, (60 * FRAME - WAIT) / FRAME, "{got:?}");
        assert!(got.borrow()[1..].iter().all(|(_, s)| *s == 0.25));
        // back (its own time: 1.2 s on), it is summed again
        let before = got.borrow().len();
        for k in 60..80u64 {
            m.add(0, k * FRAME, &frame(0.25), &mut out);
            m.add(1, k * FRAME, &frame(0.125), &mut out);
        }
        m.finish(0, &mut out);
        let got = got.into_inner();
        assert!(got[before..].iter().all(|(_, s)| *s == 0.25 || *s == 0.375));
        assert_eq!(got.iter().filter(|(p, _)| *p >= 1_200_000_000).map(|(_, s)| *s).collect::<Vec<_>>(), vec![0.375; 20]);
        assert_eq!(got.len(), 80, "nothing twice, no hole");
    }

    /// A source gone for [`GONE`] (unplugged, or never there) is no longer waited for: until then the mix is at most
    /// [`WAIT`] behind the one ahead, after it, [`BACK`].
    #[test]
    fn a_source_gone_is_not_waited_for() {
        for gives in [true, false] {
            let mut m = Mixdown::new(vec![true, true]);
            let n = std::cell::Cell::new(0u64);
            let mut out = |track: usize, _: u64, _: &[f32]| {
                if track == MIX {
                    n.set(n.get() + 1)
                }
            };
            // the second gives 20 ms and goes, or never gives anything
            if gives {
                m.add(1, 0, &frame(0.125), &mut out);
            }
            for k in 0..200u64 {
                m.add(0, k * FRAME, &frame(0.25), &mut out);
                let (lead, behind) = ((k + 1) * FRAME, (k + 1 - n.get()) * FRAME);
                if lead <= GONE {
                    assert!(behind <= WAIT + FRAME, "{gives} {k}: {behind}");
                } else if lead > GONE + FRAME {
                    assert_eq!(behind, BACK, "{gives} {k}: gone, not waited for");
                }
            }
        }
    }

    /// A source back after it was gone, given in periods of the sound server (each a little after the other's of the
    /// same moment, of every size the devices take): from its first sample, it is in the mix as on its own track.
    #[test]
    fn a_source_back_after_it_was_gone_is_in_the_mix_from_its_first_sample() {
        for period in [256u64, 1024, 2048, 4096] {
            let mut m = Mixdown::new(vec![true, true]);
            let mut got: Vec<Vec<f32>> = vec![Vec::new(); 3];
            let mut out = |track: usize, _: u64, pcm: &[f32]| got[track].extend(pcm.iter().step_by(2));
            let back = 3 * RATE + 17;
            let buffer = |v: f32| vec![v; period as usize * CH];
            for k in 0..(5 * RATE / period) {
                let at = k * period;
                m.add(0, at, &buffer(0.25), &mut out);
                // the second gives its first 20 ms, is gone (longer than it is waited for), and is back
                if at < FRAME || at >= back / period * period {
                    let from = if at < FRAME { at } else { at.max(back) };
                    m.add(1, from, &buffer(0.125)[..((at + period - from) as usize * CH)], &mut out);
                }
            }
            m.finish(0, &mut out);
            let b = back as usize;
            assert!(got[2][b..b + RATE as usize].iter().all(|s| *s == 0.125), "{period}: the second's track, from its first sample back");
            assert!(got[1].len() >= got[MIX].len() && got[2].len() >= got[MIX].len(), "{period}: every track as long as the mix");
            for (p, ((mix, a), b)) in got[MIX].iter().zip(&got[1]).zip(&got[2]).enumerate() {
                assert_eq!(*mix, a + b, "{period}: the mix at {p} is its tracks' sum");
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
        let mut out = |track: usize, _: u64, pcm: &[f32]| {
            if track == MIX {
                mix.extend(pcm.iter().step_by(2))
            }
        };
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
            m.add(0, k * FRAME, &a, &mut out);
            m.add(1, k * FRAME, &b, &mut out);
        }
        m.finish(0, &mut out);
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
        let mut out = |_: usize, _: u64, pcm: &[f32]| n += pcm.len() as u64;
        for k in 0..50u64 {
            m.add(0, k * FRAME, &a, &mut out);
            m.add(1, k * FRAME + 48, &b, &mut out);
        }
        let before = crate::counting::allocations();
        let t = std::time::Instant::now();
        for k in 50..500u64 {
            m.add(0, k * FRAME, &a, &mut out);
            m.add(1, k * FRAME + 48, &b, &mut out);
        }
        let spent = t.elapsed();
        assert_eq!(crate::counting::allocations(), before);
        assert!(n > 0);
        // (what it costs: printed, for the record; a 20 ms frame of sound is 20 000 µs)
        eprintln!("the mix of 3 sources: {:.1} µs per 20 ms frame", spent.as_secs_f64() * 1e6 / 450.0);
    }
}
