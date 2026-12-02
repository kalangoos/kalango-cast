//! Whether a piece of sound holds someone speaking: a voice-activity measure on signal grounds, before the voice
//! model is asked (it writes words out of anything it is given: a notification, a melody, a drum).
//!
//! Speech is a voice: a pitch in the human range (60–480 Hz) that is clearly periodic for a good part of its frames
//! (vowels), with harmonics (a vocal tract, never a pure tone), whose pitch keeps moving (intonation) instead of
//! sitting on the exact notes of a melody or a chord. The pitch of each 10 ms frame comes from YIN (de Cheveigné and
//! Kawahara, 2002) on the piece at 16 kHz; the measures below are taken over the frames that sound (at most 30 dB under
//! the piece's loudest ones), so one short sentence and then silence counts like speech all through.
//!
//! What each measure turns away: no voiced frames in the voice range (noise, a fan, steps, keys, shots, claps, birds,
//! whistling, most notifications); a pitch held on exact values (melodies, chords, chimes, humming); a pure tone (a
//! sine blip, an electronic drum); frames only loosely periodic (struck drums and percussion).

/// The rate the measure works at (the piece averaged down from 48 kHz stereo, as the voice model gets it).
const FS: usize = 16_000;
/// 10 ms between frames.
const HOP: usize = 160;
/// 20 ms of sound per frame.
const WINDOW: usize = 320;
/// The shortest and the longest period looked for: 2 kHz (a pitch over the voice's is recognised as such) to 70 Hz.
const MIN_LAG: usize = 8;
const MAX_LAG: usize = 230;
/// YIN's threshold on the normalised difference: the first dip under it is the period.
const YIN_THRESHOLD: f64 = 0.2;
/// The voice's pitch range.
const VOICE_LOW_HZ: f64 = 60.0;
const VOICE_HIGH_HZ: f64 = 480.0;
/// A frame is voiced under this aperiodicity (YIN's normalised difference at the period) and with a neighbour at
/// about the same pitch (under a semitone away): a pitch that jumps around from frame to frame is noise.
const VOICED_APERIODICITY: f64 = 0.45;
/// Clearly periodic (the middle of a vowel).
const CORE_APERIODICITY: f64 = 0.15;
/// Frames more than this under the piece's loudest (its 98th percentile) do not sound.
const SOUNDING_RANGE_DB: f64 = 30.0;
/// Nothing under this level sounds at all (dBFS of a frame).
const SOUNDING_FLOOR_DBFS: f64 = -55.0;
/// The loudest frames of a piece that holds speech reach at least this (dBFS).
const LOUDEST_FLOOR_DBFS: f64 = -50.0;
/// Hann window of the spectrum (512 samples, 32 ms) used to count harmonics.
const SPECTRUM: usize = 512;
/// A harmonic counts when it is at most this under the strongest one.
const HARMONIC_RANGE_DB: f64 = 35.0;

/// One frame: its level (RMS), pitch (Hz) and aperiodicity (0 periodic … 1 noise).
#[derive(Clone, Copy, Debug)]
struct Frame {
    rms: f64,
    f0: f64,
    aperiodicity: f64,
}

/// What the measure found in a piece (see [`is_speech`]).
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Voice {
    /// Frames voiced in the voice's range.
    pub voiced: usize,
    /// Of them, clearly periodic.
    pub core: usize,
    /// Frames voiced over the voice's range (a whistle, a bird, a notification).
    pub high: usize,
    /// Runs of at least 5 voiced frames (50 ms).
    pub runs: usize,
    /// How much the pitch sits on exact values: for each voiced frame, the share of the others within 0.1 semitone
    /// among those within a semitone (≈1 for notes, ≈0.1–0.3 for a moving voice); the mean.
    pub concentration: f64,
    /// Share of voiced frames held steady: 5 or more of their voiced neighbours (±100 ms) at the same pitch (±0.1 st).
    pub steady: f64,
    /// Median, over the voiced frames, of the harmonics (2nd to 12th, under 4 kHz) within 35 dB of the strongest.
    pub harmonics: f64,
    /// Median aperiodicity of the voiced frames.
    pub aperiodicity: f64,
    /// The level of the loudest frames (98th percentile, dBFS).
    pub loudest_dbfs: f64,
}

impl Voice {
    /// Whether these measures are speech's (each bound is where nearly all speech falls; a piece with few voiced
    /// frames has noisier measures and is given more room).
    pub fn is_speech(&self) -> bool {
        let few = ((100.0 - self.voiced as f64) / 80.0).clamp(0.0, 1.0);
        self.loudest_dbfs >= LOUDEST_FLOOR_DBFS
            && self.voiced >= 15
            && self.runs >= 1
            && self.high <= self.voiced
            && self.core >= 5
            && self.aperiodicity <= 0.28
            && self.harmonics >= 2.5
            && self.concentration <= 0.33 + 0.20 * few
            && self.steady <= 0.45 + 0.15 * few
    }
}

/// Whether `pcm` (48 kHz stereo float, as captured) holds someone speaking.
pub fn is_speech(pcm: &[f32]) -> bool {
    measure(pcm).is_speech()
}

/// 16 kHz mono: each 3 stereo frames averaged into one (as the WAV the voice model gets).
fn mono_16k(pcm: &[f32]) -> Vec<f64> {
    pcm.chunks_exact(6).map(|c| (f64::from(c[0] + c[1]) + f64::from(c[2] + c[3]) + f64::from(c[4] + c[5])) * 0.5 / 3.0).collect()
}

fn dbfs(rms: f64) -> f64 {
    20.0 * (rms + 1e-9).log10()
}

/// Semitones over 100 Hz.
fn semitones(hz: f64) -> f64 {
    12.0 * (hz.max(1.0) / 100.0).log2()
}

/// The `p` percentile of `v` (linear between the two nearest, as numpy's).
fn percentile(v: &[f64], p: f64) -> f64 {
    if v.is_empty() {
        return f64::NEG_INFINITY;
    }
    let mut s = v.to_vec();
    s.sort_by(f64::total_cmp);
    let at = p / 100.0 * (s.len() - 1) as f64;
    let (lo, hi) = (at.floor() as usize, at.ceil() as usize);
    s[lo] + (s[hi] - s[lo]) * (at - lo as f64)
}

fn median(mut v: Vec<f64>) -> f64 {
    if v.is_empty() {
        return 0.0;
    }
    v.sort_by(f64::total_cmp);
    let n = v.len();
    if n % 2 == 1 {
        v[n / 2]
    } else {
        (v[n / 2 - 1] + v[n / 2]) / 2.0
    }
}

/// YIN on the frame starting at `at`: its pitch and aperiodicity.
fn yin(x: &[f64], at: usize, diff: &mut [f64; MAX_LAG + 1]) -> (f64, f64) {
    let a = &x[at..at + WINDOW];
    for (lag, d) in diff.iter_mut().enumerate() {
        let b = &x[at + lag..at + lag + WINDOW];
        *d = a.iter().zip(b).map(|(p, q)| (p - q) * (p - q)).sum();
    }
    // cumulative mean normalised difference
    let mut norm = [1.0f64; MAX_LAG + 1];
    let mut sum = 0.0;
    for lag in 1..=MAX_LAG {
        sum += diff[lag];
        norm[lag] = diff[lag] * lag as f64 / sum.max(1e-20);
    }
    let mut best = None;
    let mut lag = MIN_LAG;
    while lag < MAX_LAG {
        if norm[lag] < YIN_THRESHOLD {
            while lag + 1 < MAX_LAG && norm[lag + 1] < norm[lag] {
                lag += 1;
            }
            best = Some(lag);
            break;
        }
        lag += 1;
    }
    let b = best.unwrap_or_else(|| (MIN_LAG..MAX_LAG).min_by(|p, q| norm[*p].total_cmp(&norm[*q])).unwrap_or(MIN_LAG));
    let (y0, y1, y2) = (norm[b - 1], norm[b], norm[b + 1]);
    let den = y0 - 2.0 * y1 + y2;
    let shift = if den > 0.0 { 0.5 * (y0 - y2) / den } else { 0.0 };
    (FS as f64 / (b as f64 + shift), norm[b])
}

/// In-place radix-2 FFT (`re`/`im` of a power-of-two length).
fn fft(re: &mut [f64], im: &mut [f64]) {
    let n = re.len();
    let mut j = 0;
    for i in 1..n {
        let mut bit = n >> 1;
        while j & bit != 0 {
            j ^= bit;
            bit >>= 1;
        }
        j |= bit;
        if i < j {
            re.swap(i, j);
            im.swap(i, j);
        }
    }
    let mut len = 2;
    while len <= n {
        let angle = -2.0 * std::f64::consts::PI / len as f64;
        for k in 0..len / 2 {
            let (wi, wr) = (angle * k as f64).sin_cos();
            for start in (0..n).step_by(len) {
                let (p, q) = (start + k, start + k + len / 2);
                let (tr, ti) = (re[q] * wr - im[q] * wi, re[q] * wi + im[q] * wr);
                re[q] = re[p] - tr;
                im[q] = im[p] - ti;
                re[p] += tr;
                im[p] += ti;
            }
        }
        len <<= 1;
    }
}

/// How many harmonics (2nd to 12th, under 4 kHz) of `f0` the frame starting at `at` has within 35 dB of its strongest.
fn harmonics(x: &[f64], at: usize, f0: f64) -> usize {
    let mut re = [0.0f64; SPECTRUM];
    let mut im = [0.0f64; SPECTRUM];
    for (i, r) in re.iter_mut().enumerate() {
        let hann = 0.5 - 0.5 * (2.0 * std::f64::consts::PI * i as f64 / (SPECTRUM - 1) as f64).cos();
        *r = x.get(at + i).copied().unwrap_or(0.0) * hann;
    }
    fft(&mut re, &mut im);
    let bin_hz = FS as f64 / SPECTRUM as f64;
    let mut peaks = Vec::with_capacity(12);
    for k in 1..=12 {
        let centre = k as f64 * f0;
        if centre >= 4000.0 {
            break;
        }
        let (lo, hi) = (((centre - f0 / 3.0) / bin_hz).ceil().max(0.0) as usize, ((centre + f0 / 3.0) / bin_hz).floor() as usize);
        let peak = (lo..=hi.min(SPECTRUM / 2)).map(|b| re[b] * re[b] + im[b] * im[b]).fold(0.0f64, f64::max);
        peaks.push(10.0 * (peak + 1e-20).log10());
    }
    let top = peaks.iter().copied().fold(f64::NEG_INFINITY, f64::max);
    peaks.iter().skip(1).filter(|p| **p >= top - HARMONIC_RANGE_DB).count()
}

/// Which frames are voiced: they sound, are periodic enough, and a neighbour sits at about the same pitch (under a
/// semitone away): a pitch that jumps around from frame to frame is noise that happens to look periodic.
fn voicing(frames: &[Frame], sounding: &[bool]) -> Vec<bool> {
    let n = frames.len();
    let st: Vec<f64> = frames.iter().map(|f| semitones(f.f0)).collect();
    let candidate: Vec<bool> = (0..n).map(|i| sounding[i] && frames[i].aperiodicity < VOICED_APERIODICITY).collect();
    let mut near = vec![false; n];
    for i in 0..n.saturating_sub(1) {
        if (st[i + 1] - st[i]).abs() < 1.0 {
            near[i + 1] |= candidate[i];
            near[i] |= candidate[i + 1];
        }
    }
    (0..n).map(|i| candidate[i] && near[i]).collect()
}

/// The measures of a piece (48 kHz stereo float).
pub fn measure(pcm: &[f32]) -> Voice {
    let x = mono_16k(pcm);
    if x.len() < WINDOW + MAX_LAG + 1 + HOP {
        return Voice { loudest_dbfs: f64::NEG_INFINITY, ..Voice::default() };
    }
    let n = (x.len() - WINDOW - MAX_LAG) / HOP;
    let mut frames: Vec<Frame> = (0..n)
        .map(|i| {
            let a = &x[i * HOP..i * HOP + WINDOW];
            Frame { rms: (a.iter().map(|v| v * v).sum::<f64>() / WINDOW as f64).sqrt(), f0: 0.0, aperiodicity: 1.0 }
        })
        .collect();
    let levels: Vec<f64> = frames.iter().map(|f| dbfs(f.rms)).collect();
    let loudest = percentile(&levels, 98.0);
    let sounding: Vec<bool> = levels.iter().map(|l| *l > SOUNDING_FLOOR_DBFS.max(loudest - SOUNDING_RANGE_DB)).collect();
    // the pitch only of the frames that sound (the rest is never looked at)
    let mut diff = [0.0f64; MAX_LAG + 1];
    for (i, f) in frames.iter_mut().enumerate() {
        if sounding[i] {
            (f.f0, f.aperiodicity) = yin(&x, i * HOP, &mut diff);
        }
    }
    let st: Vec<f64> = frames.iter().map(|f| semitones(f.f0)).collect();
    let voiced_any = voicing(&frames, &sounding);
    let voiced: Vec<bool> = (0..n).map(|i| voiced_any[i] && (VOICE_LOW_HZ..=VOICE_HIGH_HZ).contains(&frames[i].f0)).collect();
    let high = (0..n).filter(|i| voiced_any[*i] && frames[*i].f0 > VOICE_HIGH_HZ).count();
    let idx: Vec<usize> = (0..n).filter(|i| voiced[*i]).collect();
    let mut runs = 0;
    let mut run = 0;
    for v in voiced.iter().chain(std::iter::once(&false)) {
        if *v {
            run += 1;
        } else {
            if run >= 5 {
                runs += 1;
            }
            run = 0;
        }
    }
    let pitches: Vec<f64> = idx.iter().map(|i| st[*i]).collect();
    let concentration = if pitches.is_empty() {
        1.0
    } else {
        pitches
            .iter()
            .map(|p| {
                let close = pitches.iter().filter(|q| (*q - p).abs() < 0.1).count() as f64;
                let near = pitches.iter().filter(|q| (*q - p).abs() < 1.0).count() as f64;
                close / near
            })
            .sum::<f64>()
            / pitches.len() as f64
    };
    let steady_frames = idx
        .iter()
        .filter(|i| {
            let (lo, hi) = (i.saturating_sub(10), (*i + 11).min(n));
            (lo..hi).filter(|j| j != *i && voiced[*j] && (st[*j] - st[**i]).abs() < 0.1).count() >= 5
        })
        .count();
    Voice {
        voiced: idx.len(),
        core: idx.iter().filter(|i| frames[**i].aperiodicity < CORE_APERIODICITY).count(),
        high,
        runs,
        concentration,
        steady: steady_frames as f64 / idx.len().max(1) as f64,
        harmonics: median(idx.iter().map(|i| harmonics(&x, i * HOP, frames[*i].f0) as f64).collect()),
        aperiodicity: if idx.is_empty() { 1.0 } else { median(idx.iter().map(|i| frames[*i].aperiodicity).collect()) },
        loudest_dbfs: loudest,
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    const RATE: usize = 48_000;
    const TAU: f32 = std::f32::consts::TAU;

    /// White noise in [-1, 1) (xorshift).
    pub(crate) fn noise(seed: &mut u64) -> f32 {
        *seed ^= *seed << 13;
        *seed ^= *seed >> 7;
        *seed ^= *seed << 17;
        (*seed >> 11) as f32 / (1u64 << 53) as f32 * 2.0 - 1.0
    }

    /// The pitch of the test voice at `t` s: about 125 Hz, gliding up and down as intonation does (`times` scales it).
    fn intonation(t: f32, times: f32) -> f32 {
        125.0 * times * 2f32.powf((3.0 * (t * 0.7 * TAU).sin() + 1.5 * (t * 2.9 * TAU + 1.0).sin()) / 12.0)
    }

    /// How a syllable sounds at `at` s into it (0.25 s each): a consonant (a burst of noise, 40 ms), a vowel (150 ms,
    /// rising and falling), then a gap. (consonant level, vowel level).
    fn syllable_shape(at: f32) -> (f32, f32) {
        if at < 0.04 {
            (0.3, 0.0)
        } else if at < 0.19 {
            (0.0, ((at - 0.04) / 0.15 * std::f32::consts::PI).sin())
        } else {
            (0.0, 0.0)
        }
    }

    /// The vowels' two formants (Hz), one per syllable in turn.
    const VOWELS: [(f32, f32); 5] = [(700.0, 1200.0), (400.0, 2000.0), (300.0, 900.0), (500.0, 1700.0), (650.0, 1050.0)];

    /// A test voice: `syllables` syllables, 4 a second from `from_s`, at about `level` (peak), 4 s of 48 kHz stereo.
    /// Each vowel has a moving pitch and the harmonics of a voice shaped by its formants; `pure` keeps only the
    /// fundamental (a tone that glides like a voice), `times` moves the pitch (8: a whistle's range).
    pub(crate) fn voice_with(from_s: f32, syllables: usize, level: f32, pure: bool, times: f32) -> Vec<f32> {
        sounds(from_s, syllables, level, pure, |t, _| intonation(t, times))
    }

    /// [`voice_with`] with any pitch: `pitch(t, syllable)` in Hz.
    pub(crate) fn sounds(from_s: f32, syllables: usize, level: f32, pure: bool, pitch: impl Fn(f32, usize) -> f32) -> Vec<f32> {
        let (mut seed, mut phase) = (3u64, 0.0f32);
        let mut out = Vec::with_capacity(RATE * 4 * 2);
        for i in 0..RATE * 4 {
            let t = i as f32 / RATE as f32;
            let k = ((t - from_s) / 0.25).floor();
            let f0 = pitch(t, k.max(0.0) as usize);
            phase = (phase + TAU * f0 / RATE as f32) % (TAU * 1000.0);
            let n = noise(&mut seed);
            let v = if t >= from_s && (k as usize) < syllables {
                let (consonant, vowel) = syllable_shape((t - from_s) % 0.25);
                let (f1, f2) = VOWELS[k as usize % VOWELS.len()];
                let mut s = 0.0;
                if vowel > 0.0 {
                    let top = if pure { 1 } else { (4000.0 / f0) as usize };
                    for h in 1..=top.max(1) {
                        let f = h as f32 * f0;
                        let a = 1.0 / (1.0 + ((f - f1) / 90.0).powi(2)) + 0.6 / (1.0 + ((f - f2) / 140.0).powi(2)) + 0.1 * 150.0 / f;
                        s += a * (phase * h as f32).sin();
                    }
                }
                (s * 0.5 * vowel + n * consonant) * level
            } else {
                0.0
            };
            out.extend_from_slice(&[v, v]);
        }
        out
    }

    /// [`voice_with`]: a voice with harmonics in its own range.
    pub(crate) fn voice(from_s: f32, syllables: usize, level: f32) -> Vec<f32> {
        voice_with(from_s, syllables, level, false, 1.0)
    }

    /// A voice is speech: a whole piece of it, one short sentence then silence or silence then a sentence, quiet or
    /// loud (the measures are the piece's own), and over noise as loud as it.
    #[test]
    fn a_voice_is_speech_at_any_level_and_however_short() {
        assert!(is_speech(&voice(0.0, 16, 0.3)), "{:?}", measure(&voice(0.0, 16, 0.3)));
        assert!(is_speech(&voice(0.0, 3, 0.3)), "one short sentence, then silence");
        assert!(is_speech(&voice(2.5, 3, 0.3)), "silence, then a short sentence");
        assert!(is_speech(&voice(0.0, 16, 0.01)), "quiet");
        // the quietest that is still someone speaking to the microphone: its loudest frames at -49 dBFS; at -52 dBFS
        // (the voice still measured as one) it is too far away to be
        assert!(is_speech(&voice(0.0, 16, 0.006)));
        let far = measure(&voice(0.0, 16, 0.0045));
        assert!(far.voiced >= 15 && far.loudest_dbfs < -50.0 && !far.is_speech(), "{far:?}");
        let v = voice(0.0, 16, 0.3);
        let rms = |v: &[f32]| (v.iter().map(|x| x * x).sum::<f32>() / v.len() as f32).sqrt();
        let (mut seed, k) = (9u64, rms(&v) * 3f32.sqrt());
        let mix: Vec<f32> = v.iter().map(|x| x + noise(&mut seed) * k).collect();
        assert!(is_speech(&mix), "over noise as loud as it: {:?}", measure(&mix));
    }

    /// What is not a voice is not speech, even with a voice's rhythm: a tone that glides like one (no harmonics), a
    /// whistle (over the voice's range), a melody or a held note (the pitch sits on exact values), bursts of noise (no
    /// pitch), silence.
    #[test]
    fn sounds_that_are_not_a_voice_are_not_speech() {
        let pure = measure(&voice_with(0.0, 16, 0.3, true, 1.0));
        assert!(pure.voiced >= 15 && pure.harmonics < 1.0 && !pure.is_speech(), "a tone gliding like a voice: {pure:?}");
        let whistle = measure(&voice_with(0.0, 16, 0.3, false, 8.0));
        assert!(whistle.high > 100 && whistle.voiced == 0 && !whistle.is_speech(), "a whistle: {whistle:?}");
        let scale = [0.0f32, 2.0, 4.0, 5.0, 7.0, 9.0, 11.0];
        let melody = measure(&sounds(0.0, 16, 0.3, false, |_, k| 125.0 * 2f32.powf(scale[k % 7] / 12.0)));
        assert!(melody.concentration > 0.6 && melody.steady > 0.9 && !melody.is_speech(), "a melody: {melody:?}");
        let held = measure(&sounds(0.0, 16, 0.3, false, |_, _| 150.0));
        assert!(held.steady > 0.9 && !held.is_speech(), "one note, struck to a voice's rhythm: {held:?}");
        let mut seed = 4u64;
        let bursts: Vec<f32> = (0..RATE * 4)
            .flat_map(|i| {
                let v = noise(&mut seed) * syllable_shape(i as f32 / RATE as f32 % 0.25).1 * 0.3;
                [v, v]
            })
            .collect();
        assert!(measure(&bursts).voiced < 15 && !is_speech(&bursts), "bursts of noise: {:?}", measure(&bursts));
        assert!(!is_speech(&vec![0.0; RATE * 4 * 2]), "silence");
        assert!(!is_speech(&[]), "nothing");
    }

    /// Each bound of the measures is where speech ends (a piece with few voiced frames has more room).
    #[test]
    fn each_bound_is_where_speech_ends() {
        let speech = Voice {
            voiced: 200,
            core: 150,
            high: 0,
            runs: 10,
            concentration: 0.15,
            steady: 0.05,
            harmonics: 8.0,
            aperiodicity: 0.05,
            loudest_dbfs: -20.0,
        };
        assert!(speech.is_speech());
        let with = |f: &dyn Fn(&mut Voice)| {
            let mut v = speech.clone();
            f(&mut v);
            v.is_speech()
        };
        assert!(with(&|v| v.loudest_dbfs = -49.9) && !with(&|v| v.loudest_dbfs = -50.1), "loudest");
        assert!(with(&|v| v.voiced = 15) && !with(&|v| v.voiced = 14), "voiced");
        assert!(with(&|v| v.runs = 1) && !with(&|v| v.runs = 0), "runs");
        assert!(with(&|v| v.high = 200) && !with(&|v| v.high = 201), "high");
        assert!(with(&|v| v.core = 5) && !with(&|v| v.core = 4), "core");
        assert!(with(&|v| v.aperiodicity = 0.279) && !with(&|v| v.aperiodicity = 0.281), "aperiodicity");
        assert!(with(&|v| v.harmonics = 2.5) && !with(&|v| v.harmonics = 2.0), "harmonics");
        // many voiced frames: concentration up to 0.33, steady up to 0.45; half as many (60): 0.43 and 0.525; few (20
        // and under): 0.53 and 0.60
        for (voiced, conc, steady) in [(200, 0.33, 0.45), (100, 0.33, 0.45), (60, 0.43, 0.525), (20, 0.53, 0.60), (15, 0.53, 0.60)] {
            assert!(with(&|v| (v.voiced, v.concentration) = (voiced, conc - 0.001)), "concentration at {voiced}");
            assert!(!with(&|v| (v.voiced, v.concentration) = (voiced, conc + 0.001)), "concentration at {voiced}");
            assert!(with(&|v| (v.voiced, v.steady) = (voiced, steady - 0.001)), "steady at {voiced}");
            assert!(!with(&|v| (v.voiced, v.steady) = (voiced, steady + 0.001)), "steady at {voiced}");
        }
    }

    /// A frame is voiced when it sounds, is periodic enough and a neighbour sits at about its pitch: a pitch that
    /// jumps from frame to frame is not a voice.
    #[test]
    fn a_voiced_frame_has_a_neighbour_at_its_pitch() {
        let f = |f0: f64, aperiodicity: f64| Frame { rms: 0.1, f0, aperiodicity };
        let gliding_then_jumping = [f(100.0, 0.1), f(103.0, 0.1), f(106.0, 0.1), f(300.0, 0.1), f(110.0, 0.1), f(330.0, 0.1)];
        assert_eq!(voicing(&gliding_then_jumping, &[true; 6]), [true, true, true, false, false, false]);
        assert_eq!(voicing(&[f(100.0, 0.5), f(100.0, 0.1), f(100.0, 0.1)], &[true, true, false]), [false; 3], "noisy, or silent");
        assert_eq!(voicing(&[f(100.0, 0.44), f(100.0, 0.44)], &[true; 2]), [true; 2]);
    }

    /// YIN finds the pitch of a voice-like tone, and the harmonics are counted.
    #[test]
    fn the_pitch_and_the_harmonics_of_a_frame() {
        let x: Vec<f64> = (0..4000)
            .map(|i| (0..5).map(|h| ((i as f64) * 150.0 * (h + 1) as f64 * std::f64::consts::TAU / FS as f64).sin() / (h + 1) as f64).sum())
            .collect();
        let mut diff = [0.0; MAX_LAG + 1];
        let (f0, ap) = yin(&x, 800, &mut diff);
        assert!((f0 - 150.0).abs() < 1.0 && ap < 0.05, "{f0} {ap}");
        assert_eq!(harmonics(&x, 800, f0), 4, "2nd to 5th");
        let pure: Vec<f64> = (0..4000).map(|i| ((i as f64) * 150.0 * std::f64::consts::TAU / FS as f64).sin()).collect();
        assert_eq!(harmonics(&pure, 800, 150.0), 0);
        assert_eq!(percentile(&[1.0, 2.0, 3.0, 4.0, 5.0], 50.0), 3.0);
        assert_eq!(percentile(&[0.0, 10.0], 98.0), 9.8);
        assert_eq!(median(vec![3.0, 1.0, 2.0, 10.0]), 2.5);
    }

    /// Each piece (raw float stereo 48 kHz, `*.f32`) in the folders of KALANGO_CAST_CORPUS (separated by `:`), with its
    /// measures and whether it is speech: `KALANGO_CAST_CORPUS=… cargo test -p kalango-cast-app voice -- --ignored
    /// --nocapture`.
    #[test]
    #[ignore = "needs a corpus of pieces: KALANGO_CAST_CORPUS"]
    fn a_corpus_of_pieces() {
        let dirs = std::env::var("KALANGO_CAST_CORPUS").expect("KALANGO_CAST_CORPUS");
        let mut files: Vec<std::path::PathBuf> = dirs
            .split(':')
            .flat_map(|d| std::fs::read_dir(d).unwrap().flatten().map(|e| e.path()))
            .filter(|p| p.extension().is_some_and(|e| e == "f32"))
            .collect();
        files.sort();
        let mut passed = 0;
        for p in &files {
            let raw = std::fs::read(p).unwrap();
            let pcm: Vec<f32> = raw.chunks_exact(4).map(|b| f32::from_le_bytes([b[0], b[1], b[2], b[3]])).collect();
            let v = measure(&pcm);
            passed += usize::from(v.is_speech());
            println!(
                "{}\t{}\tvoiced={} core={} high={} runs={} conc={:.2} steady={:.2} harm={:.1} ap={:.2} loudest={:.1}",
                p.file_stem().unwrap().to_string_lossy(),
                v.is_speech(),
                v.voiced,
                v.core,
                v.high,
                v.runs,
                v.concentration,
                v.steady,
                v.harmonics,
                v.aperiodicity,
                v.loudest_dbfs
            );
        }
        println!("speech: {passed} of {}", files.len());
    }
}
