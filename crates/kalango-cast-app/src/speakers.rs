//! Who is speaking (the Director's "Quem está falando"), without a model: LFM3 has no diarization, so turns are told
//! from the voice itself. Each speech step of a captions piece (32 ms at 16 kHz, where the speech detector says 0.5 or
//! more) gives its timbre (MFCC c2 to c12, each weighed by how much it varies in speech: c0 is the loudness, which the
//! gate changes, and c1 the tilt, which follows the sound more than the voice) and its pitch (autocorrelation).
//!
//! The speech is cut into segments at its pauses ([`PAUSE`] steps or more: people take turns at pauses), and each
//! segment — its mean timbre and median pitch — is the nearest voice heard so far in the session when within
//! [`NEW_VOICE`]; a new voice when it is farther from every one and long enough to say so ([`NEW_SEGMENT`]); the voice
//! before when it is too short to judge ([`MIN_SEGMENT`]). Voices that come within [`SAME_VOICE`] of each other are one
//! (the later one's steps go to the earlier). Labels are given as the live goes (no look past the piece being heard), so
//! the first voice heard is 0.
//!
//! One voice's sentences differ about as much as two voices of the same kind do (what is said moves the timbre), so a new
//! voice is only a guess until it has said more: the first voice is a person at [`ESTABLISHED_MS`] of speech; a later
//! one at [`SURE_MS`], and only when it is still [`SURE_VOICE`] or more from every person (else it was that person, and
//! its steps go to them). Played again, a clip would otherwise give each of its sentences the speech to be a person.
//!
//! Measured on dialogues of Kokoro voices (docs/MODELO-VAD.md, "Quem está falando"). Known limits: a change of speaker
//! without a pause is not cut (the segment goes to one of them); short replies before a second voice is known go to the
//! first; two voices of the same kind (two men of similar pitch) are told apart less often.

/// Samples at 16 kHz per detector step (32 ms), as `cast_vad`.
pub const FRAME: usize = 512;
const RATE: f32 = 16_000.0;
const STEP_MS: u32 = 32;
/// Speech, as the captions' gate counts it.
const SPEECH: f32 = 0.5;
/// A pause of more than this many steps (160 ms) between two speech steps starts a new segment.
const PAUSE: usize = 5;
/// The farthest (timbre distance plus [`PITCH_WEIGHT`] per octave) a segment may be from a voice and still be it.
const NEW_VOICE: f32 = 1.1;
const PITCH_WEIGHT: f32 = 2.0;
/// Two voices this near are one.
const SAME_VOICE: f32 = 1.0;
/// A voice after the first is a person only this far or more from every person, once it has [`SURE_MS`] of speech.
const SURE_VOICE: f32 = 1.1;
/// Speech steps a segment needs to be a new voice (1.28 s), and to be judged at all (0.32 s).
const NEW_SEGMENT: usize = 40;
const MIN_SEGMENT: usize = 10;
/// A voice follows what it says (its centre moves), weighing its last this many steps (12.8 s: a few sentences, so
/// that one sentence does not take it far).
const MEMORY: u32 = 400;
/// Voices told apart at most.
pub const MAX_SPEAKERS: usize = 4;
/// The first voice with this much speech is surely one, a person (less may be a stray segment): what
/// [`Speakers::count`] counts.
pub const ESTABLISHED_MS: u32 = 5000;
/// The speech a later voice needs to be judged a person or one already known.
const SURE_MS: u32 = 6500;
/// Pauses up to this many steps (1 s) inside one voice's speech are one turn.
const GAP_BRIDGE: usize = 31;
/// Mel filters (from [`FMIN`] to [`FMAX`] Hz), cepstral coefficients kept (c2 to c12), and the autocorrelation peak a
/// voiced step reaches.
const MELS: usize = 26;
const FMIN: f32 = 60.0;
const FMAX: f32 = 7600.0;
const CEPS: usize = 11;
const VOICED: f32 = 0.45;
/// Pitch lags: 70 to 400 Hz; the shortest lag within this share of the best is the period (twice it is as high).
const LAG_MIN: usize = 40;
const LAG_MAX: usize = 230;
const OCTAVE: f32 = 0.85;
/// How much each of c2 to c12 varies over speech (measured on the dev dialogues): each is divided by it.
const SPREAD: [f32; CEPS] = [15.31, 12.4, 11.09, 7.79, 7.57, 6.48, 5.67, 5.43, 4.7, 4.09, 3.86];

/// A stretch of one voice in the piece: from `start_ms` to `end_ms` (the piece's time), the `speaker`th voice of the
/// session (0: the first heard).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Turn {
    pub start_ms: u32,
    pub end_ms: u32,
    pub speaker: usize,
}

/// One speech step: where it is in the piece, its timbre and its pitch (log2 Hz; NaN when unvoiced).
#[derive(Clone, Copy)]
struct Step {
    at: usize,
    ceps: [f32; CEPS],
    pitch: f32,
}

/// What a voice (or a segment) sounds like, how many speech steps it has (0: merged into another), and whether it is
/// surely a person (see the module's doc).
#[derive(Clone, Copy, Debug)]
struct Voice {
    ceps: [f32; CEPS],
    pitch: f32,
    steps: u32,
    sure: bool,
}

impl Voice {
    fn distance(&self, o: &Voice) -> f32 {
        let d = self.ceps.iter().zip(&o.ceps).map(|(a, b)| (a - b) * (a - b)).sum::<f32>().sqrt();
        if self.pitch.is_nan() || o.pitch.is_nan() {
            d
        } else {
            d + PITCH_WEIGHT * (self.pitch - o.pitch).abs()
        }
    }

    /// Takes in a segment judged to be it (its last [`MEMORY`] steps weigh, the segment at most as much).
    fn learn(&mut self, s: &Voice) {
        let (n, w) = (self.steps.min(MEMORY) as f32, s.steps.min(MEMORY) as f32);
        for (c, x) in self.ceps.iter_mut().zip(&s.ceps) {
            *c = (*c * n + x * w) / (n + w);
        }
        if !s.pitch.is_nan() {
            self.pitch = if self.pitch.is_nan() { s.pitch } else { (self.pitch * n + s.pitch * w) / (n + w) };
        }
        self.steps += s.steps;
    }
}

/// A radix-2 FFT of a fixed size (its twiddles and bit reversal made once).
struct Fft {
    n: usize,
    cos: Vec<f32>,
    sin: Vec<f32>,
    rev: Vec<usize>,
}

impl Fft {
    fn new(n: usize) -> Fft {
        let bits = n.trailing_zeros();
        let rev = (0..n).map(|i| i.reverse_bits() >> (usize::BITS - bits)).collect();
        let (cos, sin) = (0..n / 2).map(|k| (-2.0 * std::f32::consts::PI * k as f32 / n as f32).sin_cos()).map(|(s, c)| (c, s)).unzip();
        Fft { n, cos, sin, rev }
    }

    /// In place, forward.
    fn run(&self, re: &mut [f32], im: &mut [f32]) {
        for i in 0..self.n {
            let j = self.rev[i];
            if j > i {
                re.swap(i, j);
                im.swap(i, j);
            }
        }
        let mut len = 2;
        while len <= self.n {
            let step = self.n / len;
            for start in (0..self.n).step_by(len) {
                for k in 0..len / 2 {
                    let (c, s) = (self.cos[k * step], self.sin[k * step]);
                    let (a, b) = (start + k, start + k + len / 2);
                    let (tr, ti) = (re[b] * c - im[b] * s, re[b] * s + im[b] * c);
                    re[b] = re[a] - tr;
                    im[b] = im[a] - ti;
                    re[a] += tr;
                    im[a] += ti;
                }
            }
            len *= 2;
        }
    }
}

/// The speaker turns of a captions session: the voices heard so far and the buffers (reused from piece to piece).
pub struct Speakers {
    voices: Vec<Voice>,
    /// The voice the last piece ended with.
    last: Option<usize>,
    steps: Vec<Step>,
    labels: Vec<Option<usize>>,
    pitches: Vec<f32>,
    fft512: Fft,
    fft1024: Fft,
    hann: Vec<f32>,
    /// The mel filters: first bin and weights.
    mel: Vec<(usize, Vec<f32>)>,
    dct: Vec<[f32; MELS]>,
    re: Vec<f32>,
    im: Vec<f32>,
}

impl Default for Speakers {
    fn default() -> Speakers {
        Speakers::new()
    }
}

impl Speakers {
    pub fn new() -> Speakers {
        let hann = (0..FRAME).map(|i| 0.5 - 0.5 * (2.0 * std::f32::consts::PI * i as f32 / FRAME as f32).cos()).collect();
        let hz2mel = |f: f32| 2595.0 * (1.0 + f / 700.0).log10();
        let mel2hz = |m: f32| 700.0 * (10f32.powf(m / 2595.0) - 1.0);
        let (lo, hi) = (hz2mel(FMIN), hz2mel(FMAX));
        let edge = |i: usize| mel2hz(lo + (hi - lo) * i as f32 / (MELS + 1) as f32) / RATE * FRAME as f32;
        let mel = (0..MELS)
            .map(|i| {
                let (l, c, r) = (edge(i), edge(i + 1), edge(i + 2));
                let first = l.ceil().max(0.0) as usize;
                let last = (r.floor() as usize).min(FRAME / 2);
                let w = (first..=last).map(|k| ((k as f32 - l) / (c - l)).min((r - k as f32) / (r - c)).max(0.0)).collect();
                (first, w)
            })
            .collect();
        // DCT-II rows for c2 to c12
        let dct = (2..CEPS + 2)
            .map(|k| {
                let mut row = [0.0; MELS];
                for (n, x) in row.iter_mut().enumerate() {
                    *x = (std::f32::consts::PI / MELS as f32 * (n as f32 + 0.5) * k as f32).cos();
                }
                row
            })
            .collect();
        Speakers {
            voices: Vec::with_capacity(MAX_SPEAKERS),
            last: None,
            steps: Vec::with_capacity(4 * 1000 / STEP_MS as usize + 1),
            labels: Vec::with_capacity(4 * 1000 / STEP_MS as usize + 1),
            pitches: Vec::with_capacity(4 * 1000 / STEP_MS as usize + 1),
            fft512: Fft::new(FRAME),
            fft1024: Fft::new(2 * FRAME),
            hann,
            mel,
            dct,
            re: vec![0.0; 2 * FRAME],
            im: vec![0.0; 2 * FRAME],
        }
    }

    /// Voices heard so far that are surely voices ([`ESTABLISHED_MS`] of speech or more).
    #[cfg(test)]
    pub fn count(&self) -> usize {
        (0..self.voices.len()).filter(|k| self.heard_ms(*k) >= ESTABLISHED_MS).count()
    }

    /// How much speech voice `speaker` has had in the session once it is surely a person (0 before, and once it was
    /// found to be another voice).
    pub fn heard_ms(&self, speaker: usize) -> u32 {
        self.voices.get(speaker).filter(|v| v.sure).map_or(0, |v| v.steps * STEP_MS)
    }

    /// The turns in a piece: `mono16k` at 16 kHz (brought up or not: loudness is not looked at), `probabilities` the
    /// speech detector's, one per [`FRAME`].
    pub fn hear(&mut self, mono16k: &[f32], probabilities: &[f32]) -> Vec<Turn> {
        let n = (mono16k.len() / FRAME).min(probabilities.len());
        self.steps.clear();
        for (i, p) in probabilities.iter().enumerate().take(n) {
            if *p >= SPEECH {
                let step = self.step(&mono16k[i * FRAME..(i + 1) * FRAME], i);
                self.steps.push(step);
            }
        }
        self.labels.clear();
        self.labels.resize(n, None);
        if self.steps.is_empty() {
            return Vec::new();
        }
        // segments: cut at the pauses
        let mut prev = self.last;
        let mut a = 0;
        while a < self.steps.len() {
            let mut b = a + 1;
            while b < self.steps.len() && self.steps[b].at - self.steps[b - 1].at <= PAUSE {
                b += 1;
            }
            let seg = self.segment(a, b);
            let label = self.judge(&seg, prev);
            for s in &self.steps[a..b] {
                self.labels[s.at] = label;
            }
            prev = label.or(prev);
            a = b;
        }
        // voices that came near each other are one: the later one's steps go to the earlier (to a person, if only the
        // later is one)
        while let Some((i, j)) = self.near_pair() {
            self.merge(i, j);
        }
        self.settle();
        // steps before the first voice: the next label
        let mut next = None;
        for s in self.steps.iter().rev() {
            match self.labels[s.at] {
                Some(l) => next = Some(l),
                None => self.labels[s.at] = next,
            }
        }
        self.last = self.steps.iter().rev().find_map(|s| self.labels[s.at]).or(self.last);
        // turns: one voice's steps, pauses up to GAP_BRIDGE inside
        let mut turns: Vec<Turn> = Vec::new();
        for s in &self.steps {
            let Some(k) = self.labels[s.at] else { continue };
            let (start, end) = (s.at as u32 * STEP_MS, (s.at as u32 + 1) * STEP_MS);
            match turns.last_mut() {
                Some(t) if t.speaker == k && start <= t.end_ms + GAP_BRIDGE as u32 * STEP_MS => t.end_ms = end,
                _ => turns.push(Turn { start_ms: start, end_ms: end, speaker: k }),
            }
        }
        turns
    }

    /// What the steps `a..b` sound like: their mean timbre, their median pitch (of 3 voiced steps or more).
    fn segment(&mut self, a: usize, b: usize) -> Voice {
        let seg = &self.steps[a..b];
        let mut ceps = [0.0f32; CEPS];
        for s in seg {
            for (c, x) in ceps.iter_mut().zip(&s.ceps) {
                *c += x;
            }
        }
        ceps.iter_mut().for_each(|c| *c /= seg.len() as f32);
        self.pitches.clear();
        self.pitches.extend(seg.iter().map(|s| s.pitch).filter(|p| !p.is_nan()));
        let k = self.pitches.len();
        let pitch = if k >= 3 {
            self.pitches.sort_by(f32::total_cmp);
            if k % 2 == 1 {
                self.pitches[k / 2]
            } else {
                0.5 * (self.pitches[k / 2 - 1] + self.pitches[k / 2])
            }
        } else {
            f32::NAN
        };
        Voice { ceps, pitch, steps: seg.len() as u32, sure: false }
    }

    /// Which voice a segment is (see the module's doc); None before any voice is known.
    fn judge(&mut self, seg: &Voice, prev: Option<usize>) -> Option<usize> {
        let len = seg.steps as usize;
        let nearest =
            self.voices.iter().enumerate().filter(|(_, v)| v.steps > 0).map(|(k, v)| (k, v.distance(seg))).min_by(|a, b| a.1.total_cmp(&b.1));
        let room = self.voices.len() < MAX_SPEAKERS || self.voices.iter().any(|v| v.steps == 0 && !v.sure);
        match nearest {
            None if len >= NEW_SEGMENT => self.add(seg),
            None => None,
            Some((_, d)) if d >= NEW_VOICE && len >= NEW_SEGMENT && room => self.add(seg),
            Some(_) if len < MIN_SEGMENT && prev.is_some() => prev,
            Some((k, _)) => {
                if len >= MIN_SEGMENT {
                    self.voices[k].learn(seg);
                }
                Some(k)
            }
        }
    }

    /// A new voice: in a place never used, or in that of a voice found to be another before it was a person (its number
    /// never shown); None when there is no such place.
    fn add(&mut self, seg: &Voice) -> Option<usize> {
        if self.voices.len() < MAX_SPEAKERS {
            self.voices.push(*seg);
            return Some(self.voices.len() - 1);
        }
        let k = self.voices.iter().position(|v| v.steps == 0 && !v.sure)?;
        self.voices[k] = *seg;
        Some(k)
    }

    /// Two voices within [`SAME_VOICE`] of each other: the one that stays (the earlier, or the person) first.
    fn near_pair(&self) -> Option<(usize, usize)> {
        let live = |k: &usize| self.voices[*k].steps > 0;
        for i in (0..self.voices.len()).filter(live) {
            for j in (i + 1..self.voices.len()).filter(live) {
                if self.voices[j].distance(&self.voices[i]) < SAME_VOICE {
                    return Some(if self.voices[j].sure && !self.voices[i].sure { (j, i) } else { (i, j) });
                }
            }
        }
        None
    }

    /// Voice `j` is voice `i`: its steps (and this piece's labels) go to `i`.
    fn merge(&mut self, i: usize, j: usize) {
        let (n1, n2) = (self.voices[i].steps.min(MEMORY) as f32, self.voices[j].steps.min(MEMORY) as f32);
        let other = self.voices[j];
        let v = &mut self.voices[i];
        for (c, x) in v.ceps.iter_mut().zip(&other.ceps) {
            *c = (*c * n1 + x * n2) / (n1 + n2);
        }
        v.steps += other.steps;
        v.sure |= other.sure;
        self.voices[j].steps = 0;
        for l in self.labels.iter_mut().filter(|l| **l == Some(j)) {
            *l = Some(i);
        }
    }

    /// Voices with enough speech become persons (see the module's doc): the first at [`ESTABLISHED_MS`]; a later one at
    /// [`SURE_MS`] when [`SURE_VOICE`] or more from every person, else it is the nearest.
    fn settle(&mut self) {
        for j in 0..self.voices.len() {
            let v = self.voices[j];
            if v.steps == 0 || v.sure {
                continue;
            }
            let person = (0..self.voices.len())
                .filter(|k| self.voices[*k].sure && self.voices[*k].steps > 0)
                .map(|k| (k, self.voices[k].distance(&v)))
                .min_by(|a, b| a.1.total_cmp(&b.1));
            match person {
                None if v.steps * STEP_MS >= ESTABLISHED_MS => self.voices[j].sure = true,
                Some((k, d)) if v.steps * STEP_MS >= SURE_MS && d < SURE_VOICE => self.merge(k, j),
                Some(_) if v.steps * STEP_MS >= SURE_MS => self.voices[j].sure = true,
                _ => {}
            }
        }
    }

    /// The timbre and pitch of one step.
    fn step(&mut self, frame: &[f32], at: usize) -> Step {
        let (re, im) = (&mut self.re, &mut self.im);
        for i in 0..FRAME {
            re[i] = frame[i] * self.hann[i];
            im[i] = 0.0;
        }
        self.fft512.run(&mut re[..FRAME], &mut im[..FRAME]);
        let mut logmel = [0.0f32; MELS];
        for (m, (first, w)) in logmel.iter_mut().zip(&self.mel) {
            let e: f32 = w.iter().enumerate().map(|(j, x)| x * (re[first + j] * re[first + j] + im[first + j] * im[first + j])).sum();
            *m = (e + 1e-10).ln();
        }
        let mut ceps = [0.0f32; CEPS];
        for ((c, row), sd) in ceps.iter_mut().zip(&self.dct).zip(SPREAD) {
            *c = row.iter().zip(&logmel).map(|(a, b)| a * b).sum::<f32>() / sd;
        }
        // pitch: the autocorrelation (the power spectrum of the frame padded to 1024, transformed again: a real, even
        // spectrum's inverse is its forward transform scaled), normalised by the overlap
        let mean = frame.iter().sum::<f32>() / FRAME as f32;
        for i in 0..2 * FRAME {
            re[i] = if i < FRAME { frame[i] - mean } else { 0.0 };
            im[i] = 0.0;
        }
        self.fft1024.run(re, im);
        for i in 0..2 * FRAME {
            re[i] = re[i] * re[i] + im[i] * im[i];
            im[i] = 0.0;
        }
        self.fft1024.run(re, im);
        let ac0 = re[0];
        let mut pitch = f32::NAN;
        if ac0 > 0.0 {
            let ac = |l: usize| re[l] / ac0 * FRAME as f32 / (FRAME - l) as f32;
            let best = (LAG_MIN..LAG_MAX).map(ac).fold(f32::MIN, f32::max);
            // the shortest lag that is a peak within OCTAVE of the best
            let peak = |l: usize| {
                let v = ac(l);
                let before = if l > LAG_MIN { ac(l - 1) } else { -1.0 };
                let after = if l + 1 < LAG_MAX { ac(l + 1) } else { -1.0 };
                v >= OCTAVE * best && v >= before && v >= after
            };
            let lag = (LAG_MIN..LAG_MAX).find(|l| peak(*l)).unwrap_or(LAG_MIN);
            if ac(lag) > VOICED {
                let (a, b, c) = (ac(lag - 1), ac(lag), ac(lag + 1));
                let den = a - 2.0 * b + c;
                let d = if den != 0.0 { 0.5 * (a - c) / den } else { 0.0 };
                pitch = (RATE / (lag as f32 + d)).log2();
            }
        }
        Step { at, ceps, pitch }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A voice: a harmonic source at `f0` (wobbling a little) through formant resonances, in syllables (4 a second),
    /// `seconds` long.
    fn voice(f0: f32, formants: &[(f32, f32)], seconds: f32, seed: u32) -> Vec<f32> {
        let n = (seconds * RATE) as usize;
        let mut phase = 0.0f32;
        let mut out = Vec::with_capacity(n);
        for i in 0..n {
            let t = i as f32 / RATE;
            let f = f0 * (1.0 + 0.04 * (2.0 * std::f32::consts::PI * 0.7 * t + seed as f32).sin());
            phase += 2.0 * std::f32::consts::PI * f / RATE;
            let mut x = 0.0;
            let mut h = 1;
            while h as f32 * f < 7000.0 {
                let hf = h as f32 * f;
                let gain: f32 = formants.iter().map(|(c, bw)| 1.0 / (1.0 + ((hf - c) / bw).powi(2))).sum();
                x += gain / h as f32 * (h as f32 * phase).sin();
                h += 1;
            }
            let syl = (0.5 - 0.5 * (2.0 * std::f32::consts::PI * 4.0 * t).cos()).sqrt();
            out.push(0.05 * x * syl);
        }
        out
    }

    fn a(seconds: f32) -> Vec<f32> {
        voice(115.0, &[(650.0, 90.0), (1100.0, 110.0), (2500.0, 160.0)], seconds, 1)
    }

    fn b(seconds: f32) -> Vec<f32> {
        voice(215.0, &[(850.0, 100.0), (1700.0, 120.0), (3000.0, 180.0)], seconds, 2)
    }

    /// Speech where the samples are not silent.
    fn probabilities(x: &[f32]) -> Vec<f32> {
        x.chunks(FRAME)
            .filter(|c| c.len() == FRAME)
            .map(|c| if c.iter().map(|v| v * v).sum::<f32>() / FRAME as f32 > 1e-6 { 1.0 } else { 0.0 })
            .collect()
    }

    /// `parts` one after another with 0.3 s of silence between them, as one 4 s piece.
    fn piece(parts: &[Vec<f32>]) -> Vec<f32> {
        let mut out = Vec::new();
        for (k, p) in parts.iter().enumerate() {
            if k > 0 {
                out.extend(std::iter::repeat_n(0.0, 4800));
            }
            out.extend_from_slice(p);
        }
        out.resize(64_000, 0.0);
        out
    }

    #[test]
    fn one_voice_is_one_speaker() {
        let mut s = Speakers::new();
        for _ in 0..4 {
            let x = piece(&[a(1.5), a(2.0)]);
            let turns = s.hear(&x, &probabilities(&x));
            assert!(!turns.is_empty() && turns.iter().all(|t| t.speaker == 0), "{turns:?}");
        }
        assert_eq!(s.count(), 1);
    }

    #[test]
    fn two_voices_taking_turns_are_two_speakers_changing_where_they_do() {
        let mut s = Speakers::new();
        let mut all = Vec::new();
        let pieces = [piece(&[a(3.7)]), piece(&[b(3.7)]), piece(&[a(1.8), b(1.8)]), piece(&[b(1.5), a(2.2)])];
        for (k, p) in pieces.iter().enumerate() {
            for t in s.hear(p, &probabilities(p)) {
                all.push((k, t));
            }
        }
        let (first, second) = (all[0].1.speaker, all.iter().find(|(k, _)| *k == 1).unwrap().1.speaker);
        assert_ne!(first, second, "{all:?}");
        assert!(all.iter().filter(|(k, _)| *k == 0).all(|(_, t)| t.speaker == first), "{all:?}");
        assert!(all.iter().filter(|(k, _)| *k == 1).all(|(_, t)| t.speaker == second), "{all:?}");
        // the third piece: a, then b from 2.1 s on; the fourth: b, then a from 1.8 s on
        for (k, (x, y, at)) in [(2, (first, second, 2100)), (3, (second, first, 1800))] {
            let turns: Vec<Turn> = all.iter().filter(|(p, _)| *p == k).map(|(_, t)| *t).collect();
            assert_eq!(turns.len(), 2, "{turns:?}");
            assert_eq!((turns[0].speaker, turns[1].speaker), (x, y), "{turns:?}");
            assert!(turns[1].start_ms.abs_diff(at) <= 500, "{turns:?}");
        }
        assert_eq!(s.count(), 2);
    }

    /// A talker saying one phrase: syllables of [`voice`] (4 a second) with formants `scale` times a man's, each
    /// syllable's moved up to 10% by what it says (and its pitch up to 5%), as `phrase` and the syllable pick; `seconds`
    /// long. A sentence's mean timbre then differs from another's about as much as one voice's do in speech.
    fn talker(f0: f32, scale: f32, phrase: u32, seconds: f32) -> Vec<f32> {
        let mut out = Vec::new();
        for syllable in 0..(seconds * 4.0) as u32 {
            let seed = phrase.wrapping_mul(7919).wrapping_add(syllable).wrapping_add(1).wrapping_mul(2_654_435_761);
            let u = |k: u32| (seed.wrapping_add(k.wrapping_mul(40_503)).wrapping_mul(2_246_822_519).rotate_right(13) % 2001) as f32 / 1000.0 - 1.0;
            let formants: Vec<(f32, f32)> =
                [(650.0, 90.0), (1100.0, 110.0), (2500.0, 160.0)].iter().zip(1..).map(|((c, bw), k)| (c * scale * (1.0 + 0.1 * u(k)), *bw)).collect();
            out.extend(voice(f0 * (1.0 + 0.05 * u(9)), &formants, 0.25, syllable));
        }
        out
    }

    /// Phrases `phrases` of one talker (1.5 to 3 s each, 0.4 s apart).
    fn talk(f0: f32, scale: f32, phrases: std::ops::Range<u32>) -> Vec<f32> {
        let mut out = Vec::new();
        for p in phrases {
            out.extend(talker(f0, scale, p, 1.5 + (p * 7 % 4) as f32 * 0.5));
            out.extend(std::iter::repeat_n(0.0, 6400));
        }
        out
    }

    /// `stream` heard in 4 s pieces: the turns of each, and the voices the page would show (each once it is a person,
    /// as `captions::heard_voices`).
    fn hear_all(stream: &[f32]) -> (Vec<Turn>, Vec<usize>) {
        let mut s = Speakers::new();
        let (mut all, mut people) = (Vec::new(), Vec::new());
        for piece in stream.chunks(64_000) {
            let mut x = piece.to_vec();
            x.resize(64_000, 0.0);
            all.extend(s.hear(&x, &probabilities(&x)));
            for k in (0..MAX_SPEAKERS).filter(|k| s.heard_ms(*k) >= ESTABLISHED_MS) {
                if !people.contains(&k) {
                    people.push(k);
                }
            }
        }
        (all, people)
    }

    #[test]
    fn one_voice_saying_the_same_twice_or_other_things_is_one_person() {
        // a passage of 14 sentences, then the same passage again after a second (a clip played twice): each sentence
        // that once was taken for another voice came back to it, and that voice became a second person
        for (f0, scale) in [(115.0, 1.0), (210.0, 0.85)] {
            let passage = talk(f0, scale, 200..214);
            let mut stream = passage.clone();
            stream.extend(std::iter::repeat_n(0.0, 16_000));
            stream.extend_from_slice(&passage);
            let (turns, people) = hear_all(&stream);
            assert_eq!(people, [0], "{f0} Hz, twice: {turns:?}");
        }
        // other sentences, a minute of them: a second voice grew from one that was unlike the others
        for first in [250, 350] {
            let (turns, people) = hear_all(&talk(115.0, 1.0, first..first + 20));
            assert_eq!(people, [0], "from {first}: {turns:?}");
        }
    }

    #[test]
    fn two_talkers_taking_turns_are_two_people() {
        // as sure a voice is before it is a person, two talkers of the same kind (a little apart in pitch and timbre)
        // still are two
        for first in [0, 200] {
            let mut stream = Vec::new();
            for p in first..first + 16 {
                let (f0, scale) = if p % 2 == 0 { (115.0, 1.0) } else { (140.0, 0.92) };
                stream.extend(talk(f0, scale, p..p + 1));
            }
            let (turns, people) = hear_all(&stream);
            assert_eq!(people.len(), 2, "from {first}: {turns:?}");
        }
    }

    #[test]
    fn silence_has_no_turns() {
        let mut s = Speakers::new();
        let x = vec![0.0f32; 64_000];
        assert!(s.hear(&x, &probabilities(&x)).is_empty());
        assert!(s.hear(&[], &[]).is_empty());
        // speech the detector heard in digital silence: nothing breaks
        let turns = s.hear(&x, &[0.9; 125]);
        assert!(turns.iter().all(|t| t.end_ms <= 4000), "{turns:?}");
    }

    #[test]
    fn the_fft_is_right() {
        let f = Fft::new(8);
        let mut re = [1.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0];
        let mut im = [0.0; 8];
        f.run(&mut re, &mut im);
        assert!(re.iter().all(|x| (x - 1.0).abs() < 1e-6) && im.iter().all(|x| x.abs() < 1e-6));
        let mut re: Vec<f32> = (0..8).map(|i| (2.0 * std::f32::consts::PI * i as f32 / 8.0).cos()).collect();
        let mut im = vec![0.0; 8];
        f.run(&mut re, &mut im);
        assert!((re[1] - 4.0).abs() < 1e-4 && (re[7] - 4.0).abs() < 1e-4 && re[0].abs() < 1e-4);
    }

    #[test]
    fn the_pitch_is_found_without_octave_errors() {
        let mut s = Speakers::new();
        for (f0, formants) in
            [(115.0, [(650.0, 90.0), (1100.0, 110.0), (2500.0, 160.0)]), (215.0, [(850.0, 100.0), (1700.0, 120.0), (3000.0, 180.0)])]
        {
            let x = voice(f0, &formants, 1.0, 0);
            let got: Vec<f32> = (4..20).map(|i| s.step(&x[i * FRAME..(i + 1) * FRAME], i).pitch).filter(|p| !p.is_nan()).collect();
            assert!(got.len() >= 8, "{got:?}");
            for p in got {
                assert!((2f32.powf(p) / f0 - 1.0).abs() < 0.08, "{f0}: {}", 2f32.powf(p));
            }
        }
    }

    /// The turns over a corpus of dialogues (`$KALANGO_CAST_SPEAKERS_CORPUS`: `<name>.wav`, 48 kHz stereo float, and
    /// `<name>.json`, the true turns `[{voice, start_s, end_s}]`), heard as the captions hear them: 4 s pieces through the
    /// real speech detector (the captions' gate: Silero VAD). Over the steps the detector heard as speech inside a true
    /// turn, the share with the right voice (the best one-to-one mapping of labels to voices), the persons at the end, the
    /// people the page would have shown (every voice that once was a person), and the time per piece.
    /// `$KALANGO_CAST_SPEAKERS_ONLY` keeps the names that start with it.
    /// `cargo test --release -p kalango-cast-app --bin kalango-cast-app -- --ignored --nocapture speakers_on_a_corpus`
    #[test]
    #[ignore = "a measure on a corpus, not a check"]
    fn speakers_on_a_corpus() {
        let dir = std::path::PathBuf::from(std::env::var("KALANGO_CAST_SPEAKERS_CORPUS").expect("KALANGO_CAST_SPEAKERS_CORPUS"));
        let only = std::env::var("KALANGO_CAST_SPEAKERS_ONLY").unwrap_or_default();
        let mut names: Vec<String> = std::fs::read_dir(&dir)
            .unwrap()
            .flatten()
            .filter_map(|e| e.file_name().to_str().and_then(|n| n.strip_suffix(".wav")).map(str::to_string))
            .filter(|n| n.starts_with(&only))
            .collect();
        names.sort();
        let mut gate = crate::captions::Gate::new().unwrap();
        // per group: steps right, steps, dialogues with the voices counted right (at the end; as people shown: too many,
        // too few), dialogues
        let mut sums = std::collections::BTreeMap::<String, (usize, usize, usize, [usize; 3], usize)>::new();
        let mut times: Vec<f64> = Vec::new();
        for name in &names {
            let b = std::fs::read(dir.join(format!("{name}.wav"))).unwrap();
            let mut i = 12;
            let mut pcm: Vec<f32> = Vec::new();
            while i + 8 <= b.len() {
                let n = u32::from_le_bytes(b[i + 4..i + 8].try_into().unwrap()) as usize;
                if &b[i..i + 4] == b"data" {
                    pcm = b[i + 8..i + 8 + n].as_chunks::<4>().0.iter().map(|c| f32::from_le_bytes(*c)).collect();
                    break;
                }
                i += 8 + n + (n & 1);
            }
            let truth: serde_json::Value = serde_json::from_slice(&std::fs::read(dir.join(format!("{name}.json"))).unwrap()).unwrap();
            let mut voices: Vec<String> = truth.as_array().unwrap().iter().map(|t| t["voice"].as_str().unwrap().to_string()).collect();
            voices.sort();
            voices.dedup();
            let mut s = Speakers::new();
            // the people the page would show: every voice that once had ESTABLISHED_MS (as captions::heard_voices)
            let mut people: Vec<usize> = Vec::new();
            let (mut pred, mut speech): (Vec<i32>, Vec<bool>) = (Vec::new(), Vec::new());
            for piece in pcm.chunks(4 * 48_000 * 2) {
                if piece.len() < 48_000 {
                    break;
                }
                let steps = piece.len() / 2 / 3 / FRAME;
                let base = pred.len();
                pred.extend(std::iter::repeat_n(-1, steps));
                let heard = gate.hear(piece);
                if !heard.is_speech() {
                    speech.extend(std::iter::repeat_n(false, steps));
                    continue;
                }
                let (mono, p) = gate.heard_now();
                speech.extend((0..steps).map(|k| p.get(k).is_some_and(|x| *x >= 0.5)));
                let t0 = std::time::Instant::now();
                let turns = s.hear(mono, p);
                times.push(t0.elapsed().as_secs_f64() * 1000.0);
                for k in (0..MAX_SPEAKERS).filter(|k| s.heard_ms(*k) >= ESTABLISHED_MS) {
                    if !people.contains(&k) {
                        people.push(k);
                    }
                }
                for t in turns {
                    for k in (t.start_ms / STEP_MS) as usize..((t.end_ms / STEP_MS) as usize).min(steps) {
                        if speech[base + k] {
                            pred[base + k] = t.speaker as i32;
                        }
                    }
                }
            }
            let mut gt = vec![-1i32; pred.len()];
            for t in truth.as_array().unwrap() {
                let v = voices.iter().position(|x| x == t["voice"].as_str().unwrap()).unwrap() as i32;
                let (a, z) = (t["start_s"].as_f64().unwrap(), t["end_s"].as_f64().unwrap());
                let (a, z) = ((a * 1000.0 / 32.0).ceil() as usize, ((z * 1000.0 / 32.0) as usize).min(gt.len()));
                gt[a.min(z)..z].iter_mut().for_each(|g| *g = v);
            }
            let mask: Vec<bool> = (0..pred.len()).map(|i| gt[i] >= 0 && speech[i]).collect();
            let total = mask.iter().filter(|m| **m).count();
            // the best one-to-one mapping of the labels found to the true voices (at most 4 of each: every assignment)
            let mut labels: Vec<i32> = (0..pred.len()).filter(|i| mask[*i] && pred[*i] >= 0).map(|i| pred[i]).collect();
            labels.sort_unstable();
            labels.dedup();
            let conf = |l: i32, v: i32| (0..pred.len()).filter(|i| mask[*i] && pred[*i] == l && gt[*i] == v).count();
            let mut best = 0;
            let n = voices.len() as i32;
            let mut assign = vec![-1i32; labels.len()];
            fn search(k: usize, labels: &[i32], assign: &mut Vec<i32>, n: i32, conf: &dyn Fn(i32, i32) -> usize, best: &mut usize) {
                if k == labels.len() {
                    let got = labels.iter().zip(assign.iter()).filter(|(_, v)| **v >= 0).map(|(l, v)| conf(*l, *v)).sum();
                    *best = (*best).max(got);
                    return;
                }
                for v in -1..n {
                    if v >= 0 && assign[..k].contains(&v) {
                        continue;
                    }
                    assign[k] = v;
                    search(k + 1, labels, assign, n, conf, best);
                }
            }
            search(0, &labels, &mut assign, n, &conf, &mut best);
            let found5 = (0..MAX_SPEAKERS).filter(|k| s.heard_ms(*k) >= ESTABLISHED_MS).count();
            let shown = people.len();
            eprintln!(
                "{name}: {:.1}% of {total} steps, voices {} found {found5} shown {shown}",
                100.0 * best as f64 / total.max(1) as f64,
                voices.len()
            );
            let group = name.rsplit_once('-').map_or(name.as_str(), |x| x.0).split('-').take(2).collect::<Vec<_>>().join("-");
            let e = sums.entry(group).or_default();
            let people = [usize::from(shown == voices.len()), usize::from(shown > voices.len()), usize::from(shown < voices.len())];
            *e = (e.0 + best, e.1 + total, e.2 + usize::from(found5 == voices.len()), std::array::from_fn(|k| e.3[k] + people[k]), e.4 + 1);
        }
        for (g, (right, total, counted, [shown, more, fewer], n)) in &sums {
            eprintln!(
                "{g}: {:.1}% right, voices counted right in {counted} of {n}, people shown right in {shown} of {n} ({more} too many, {fewer} too few)",
                100.0 * *right as f64 / (*total).max(1) as f64
            );
        }
        times.sort_by(f64::total_cmp);
        if !times.is_empty() {
            eprintln!("per piece: median {:.2} ms, max {:.2} ms ({} pieces)", times[times.len() / 2], times[times.len() - 1], times.len());
        }
    }
}
