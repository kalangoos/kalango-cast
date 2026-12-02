//! Whether a piece of sound holds someone speaking: a voice-activity measure on signal grounds, before the voice
//! model is asked (it writes words out of anything it is given: a notification, a melody, a drum, a game's engine).
//!
//! Two ways a piece is speech:
//! - **a voice**: a pitch in the human range (60–700 Hz: men, women, children) with harmonics (never a pure tone)
//!   whose loudness pattern by harmonic changes from vowel to vowel (the mouth moves its formants; a synthetic tone or
//!   an instrument keeps one timbre whatever its pitch), a pitch that keeps moving (intonation) instead of sitting on
//!   exact notes or swinging in a vibrato, broken into syllables (never voiced for over 1.3 s on end, as a siren, an
//!   engine or a held note is), and not struck (a drum's sharp hits with a dull spectrum). Clearly periodic, or less so
//!   (a room's echo, music under it) when its syllables also look like speech's;
//! - **a whisper**: no pitch, but syllables of noise in the speech band, 3 to 9 a second, rising softly, each with its
//!   own spectrum (vowels and consonants), with little energy under 300 Hz.
//!
//! The pitch of each 10 ms frame comes from YIN (de Cheveigné and Kawahara, 2002) on the piece at 16 kHz, the spectrum
//! from a 32 ms Hann window; the measures are taken over the frames that sound (at most 30 dB under the piece's
//! loudest ones), so one short sentence and then silence counts like speech all through.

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
/// The voice's pitch range (a child's or a high voice reaches 700 Hz).
const VOICE_LOW_HZ: f64 = 60.0;
const VOICE_HIGH_HZ: f64 = 700.0;
/// A frame is voiced under this aperiodicity (YIN's normalised difference at the period) and with a neighbour at
/// about the same pitch (under a semitone away): a pitch that jumps around from frame to frame is noise.
const VOICED_APERIODICITY: f64 = 0.45;
/// Clearly periodic (the middle of a vowel).
const CORE_APERIODICITY: f64 = 0.15;
/// Frames more than this under the piece's loudest (its 98th percentile) do not sound.
const SOUNDING_RANGE_DB: f64 = 30.0;
/// Nothing under this level sounds at all (dBFS of a frame).
const SOUNDING_FLOOR_DBFS: f64 = -65.0;
/// The loudest frames of a piece that holds speech reach at least this (dBFS): a quiet voice at -52 dBFS is still
/// someone talking to the microphone.
const LOUDEST_FLOOR_DBFS: f64 = -58.0;
/// Hann window of the spectrum (512 samples, 32 ms).
const SPECTRUM: usize = 512;
/// A harmonic counts when it is at most this under the strongest one.
const HARMONIC_RANGE_DB: f64 = 35.0;
/// The spectrum's bands (Hz): 0–1 under 300 Hz, 2–9 the speech band (300 Hz–4 kHz), 10–11 the sibilants.
const BANDS: [f64; 14] = [60.0, 150.0, 300.0, 500.0, 750.0, 1000.0, 1400.0, 1900.0, 2500.0, 3200.0, 4000.0, 5000.0, 6500.0, 8000.0];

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
    /// Frames voiced over the voice's range (a whistle, a bird, a violin's high notes).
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
    /// The longest run of voiced frames (s).
    pub longest_s: f64,
    /// How periodically the pitch swings around its own course (a vibrato, 4.5–8 Hz), in runs of 0.4 s or more: 0–1.
    pub vibrato: f64,
    /// How much the syllables' pitch differs from one to the next (semitones; 9 when there are fewer than 3).
    pub contour_spread: f64,
    /// How much the loudness pattern of the 1st to 6th harmonics changes over the voiced frames (dB).
    pub timbre_change: f64,
    /// Syllables of speech-band energy (peaks 6 dB over their surroundings, 10 dB over the piece's floor).
    pub syllables: usize,
    /// Of them, a second of sound.
    pub syllable_rate: f64,
    /// Share of the syllables that rise like a hit (over 9 dB in 10 ms).
    pub sharp_onsets: f64,
    /// How much the spectrum's shape changes in 30 ms (median over the frames that sound).
    pub flux: f64,
    /// How different the syllables' spectra are from one another.
    pub syllable_variety: f64,
    /// Share of the frames that sound which are periodic (voiced at any pitch).
    pub tonal: f64,
    /// Share of the energy under 300 Hz (median over the frames that sound).
    pub low: f64,
    /// How long the piece sounds (s): its frames over the floor and at most 30 dB under its loudest.
    pub sounding_s: f64,
}

impl Voice {
    /// Whether these measures are speech's (each bound is where nearly all speech falls; a piece with few voiced
    /// frames has noisier measures and is given more room).
    pub fn is_speech(&self) -> bool {
        self.loudest_dbfs >= LOUDEST_FLOOR_DBFS && (self.is_voice() || self.is_whisper())
    }

    /// A voice ([`crate::voice`]): clearly periodic, or less so with syllables like speech's.
    fn is_voice(&self) -> bool {
        let few = ((100.0 - self.voiced as f64) / 80.0).clamp(0.0, 1.0);
        let a_voice = self.voiced >= 15
            && self.runs >= 1
            && self.high as f64 <= 2.0 * self.voiced as f64
            && self.harmonics >= 2.5
            && self.timbre_change >= 4.5 - 0.6 * few
            && self.longest_s <= 1.3
            && self.vibrato <= 0.5
            && !(self.contour_spread < 0.03 && self.runs >= 4)
            && !(self.sharp_onsets >= 0.45 && self.flux < 0.95);
        let clear = self.aperiodicity <= 0.28 && self.core >= 5 && self.concentration <= 0.33 + 0.20 * few && self.steady <= 0.45 + 0.15 * few;
        let muffled = self.aperiodicity <= 0.37
            && self.concentration <= 0.45 + 0.25 * few
            && self.steady <= 0.60 + 0.15 * few
            && (2.0..=9.0).contains(&self.syllable_rate)
            && self.flux >= 0.95
            && self.syllable_variety >= 2.2
            && self.sharp_onsets <= 0.35;
        a_voice && (clear || muffled)
    }

    /// A whisper ([`crate::voice`]).
    fn is_whisper(&self) -> bool {
        self.tonal <= 0.35
            && self.syllables >= 3
            && (3.0..=9.0).contains(&self.syllable_rate)
            && self.sharp_onsets <= 0.2
            && self.syllable_variety >= 2.0
            && self.low <= 0.5
            && self.flux >= 0.75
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

/// The power spectrum (bins 0 to 256, 31,25 Hz each) of the frame starting at `at` (Hann window, 512 samples).
fn power_spectrum(x: &[f64], at: usize) -> Vec<f64> {
    let mut re = [0.0f64; SPECTRUM];
    let mut im = [0.0f64; SPECTRUM];
    for (i, r) in re.iter_mut().enumerate() {
        let hann = 0.5 - 0.5 * (2.0 * std::f64::consts::PI * i as f64 / (SPECTRUM - 1) as f64).cos();
        *r = x.get(at + i).copied().unwrap_or(0.0) * hann;
    }
    fft(&mut re, &mut im);
    (0..=SPECTRUM / 2).map(|b| re[b] * re[b] + im[b] * im[b]).collect()
}

/// The energy of each band of [`BANDS`] in a power spectrum.
fn band_energies(power: &[f64]) -> [f64; BANDS.len() - 1] {
    let bin_hz = FS as f64 / SPECTRUM as f64;
    let mut out = [0.0; BANDS.len() - 1];
    for (b, p) in power.iter().enumerate() {
        let hz = b as f64 * bin_hz;
        if let Some(k) = (0..BANDS.len() - 1).find(|k| hz >= BANDS[*k] && hz < BANDS[k + 1]) {
            out[k] += p;
        }
    }
    out
}

/// The loudness (dB) of the harmonics of `f0` in a power spectrum, the 1st up to `count` (and under `top_hz`): the
/// strongest bin within a third of `f0` of each (-200 dB when no bin is there).
fn harmonic_peaks(power: &[f64], f0: f64, count: usize, top_hz: f64) -> Vec<f64> {
    let bin_hz = FS as f64 / SPECTRUM as f64;
    let mut peaks = Vec::with_capacity(count);
    for k in 1..=count {
        let centre = k as f64 * f0;
        if centre >= top_hz {
            break;
        }
        let (lo, hi) = (((centre - f0 / 3.0) / bin_hz).ceil().max(0.0) as usize, ((centre + f0 / 3.0) / bin_hz).floor() as usize);
        let peak = (lo..=hi.min(SPECTRUM / 2)).map(|b| power[b]).fold(0.0f64, f64::max);
        peaks.push(10.0 * (peak + 1e-20).log10());
    }
    peaks
}

/// How many harmonics (2nd to 12th, under 4 kHz) of `f0` a spectrum has within 35 dB of its strongest.
fn harmonics(power: &[f64], f0: f64) -> usize {
    let peaks = harmonic_peaks(power, f0, 12, 4000.0);
    let top = peaks.iter().copied().fold(f64::NEG_INFINITY, f64::max);
    peaks.iter().skip(1).filter(|p| **p >= top - HARMONIC_RANGE_DB).count()
}

/// Runs of `true` in `mask`: (start, length).
fn runs_of(mask: &[bool]) -> Vec<(usize, usize)> {
    let mut out = Vec::new();
    let mut start = 0;
    for (i, v) in mask.iter().chain(std::iter::once(&false)).enumerate() {
        if *v && (i == 0 || !mask[i - 1]) {
            start = i;
        }
        if !*v && i > 0 && mask[i - 1] {
            out.push((start, i - start));
        }
    }
    out
}

/// The mean of each row's pairwise distances (Euclidean over its values, or root mean square with `rms`).
fn mean_distance(rows: &[Vec<f64>], rms: bool) -> f64 {
    let mut sum = 0.0;
    let mut pairs = 0usize;
    for i in 0..rows.len() {
        for j in i + 1..rows.len() {
            let d2: f64 = rows[i].iter().zip(&rows[j]).map(|(a, b)| (a - b) * (a - b)).sum();
            sum += if rms { (d2 / rows[i].len() as f64).sqrt() } else { d2.sqrt() };
            pairs += 1;
        }
    }
    if pairs == 0 {
        0.0
    } else {
        sum / pairs as f64
    }
}

/// Each row minus its own mean (the shape, not the level).
fn centred(mut row: Vec<f64>) -> Vec<f64> {
    let mean = row.iter().sum::<f64>() / row.len().max(1) as f64;
    row.iter_mut().for_each(|v| *v -= mean);
    row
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

/// The syllables in a speech-band envelope (dB, one value a frame): its peaks that sound, 10 dB over the piece's floor
/// (its 10th percentile) and 6 dB over the lowest point on both sides within 250 ms, 80 ms apart at least.
fn syllable_peaks(env: &[f64], sounding: &[bool]) -> Vec<usize> {
    let n = env.len();
    let base = percentile(env, 10.0);
    let mut peaks: Vec<usize> = Vec::new();
    for i in 1..n.saturating_sub(1) {
        let e = env[i];
        if e >= env[i - 1] && e > env[i + 1] && e > base + 10.0 && sounding[i] {
            let left = env[i.saturating_sub(25)..=i].iter().copied().fold(f64::INFINITY, f64::min);
            let right = env[i..=(i + 25).min(n - 1)].iter().copied().fold(f64::INFINITY, f64::min);
            if e - left.max(right) >= 6.0 && peaks.last().is_none_or(|l| i - l >= 8) {
                peaks.push(i);
            }
        }
    }
    peaks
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
    let runs = runs_of(&voiced);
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
    // the vibrato: in runs of 0.4 s or more, the pitch around its 250 ms mean, how periodic at 4,5-8 Hz (lags of 12 to
    // 22 frames), weighed by how long the run is (full from 0.8 s)
    let mut vibrato = 0.0f64;
    for &(start, len) in runs.iter().filter(|(_, len)| *len >= 40) {
        let run = &st[start..start + len];
        let mean_at = |i: usize| (0..25).map(|k| run[(i + k).saturating_sub(12).min(len - 1)]).sum::<f64>() / 25.0;
        let mut wobble: Vec<f64> = (0..len).map(|i| run[i] - mean_at(i)).collect();
        let m = wobble.iter().sum::<f64>() / len as f64;
        wobble.iter_mut().for_each(|w| *w -= m);
        let energy: f64 = wobble.iter().map(|w| w * w).sum();
        if energy <= 1e-9 {
            continue;
        }
        let best = (12..=22).map(|lag| wobble.iter().zip(&wobble[lag..]).map(|(a, b)| a * b).sum::<f64>() / energy).fold(f64::NEG_INFINITY, f64::max);
        vibrato = vibrato.max(best * (len as f64 / 80.0).min(1.0));
    }
    let syllable_pitches: Vec<f64> =
        runs.iter().filter(|(_, len)| *len >= 6).map(|&(s, len)| st[s..s + len].iter().sum::<f64>() / len as f64).collect();
    let contour_spread = if syllable_pitches.len() >= 3 {
        let m = syllable_pitches.iter().sum::<f64>() / syllable_pitches.len() as f64;
        (syllable_pitches.iter().map(|p| (p - m) * (p - m)).sum::<f64>() / syllable_pitches.len() as f64).sqrt()
    } else {
        9.0
    };
    // the spectrum of every frame: its bands; and the voiced frames' harmonics
    let mut bands = Vec::with_capacity(n);
    let mut harmonic_counts = Vec::with_capacity(idx.len());
    let mut profiles = Vec::with_capacity(idx.len());
    for i in 0..n {
        let power = power_spectrum(&x, i * HOP);
        bands.push(band_energies(&power));
        if voiced[i] {
            harmonic_counts.push(harmonics(&power, frames[i].f0) as f64);
            let mut profile = harmonic_peaks(&power, frames[i].f0, 8, 7900.0);
            profile.resize(6, -200.0);
            profiles.push(profile);
        }
    }
    // the harmonics' loudness pattern (1st to 6th) over the voiced frames with 4 of them within 40 dB, every 3rd
    let timbre_change = if idx.len() >= 10 {
        let shapes: Vec<Vec<f64>> = profiles
            .iter()
            .filter(|p| {
                let top = p.iter().copied().fold(f64::NEG_INFINITY, f64::max);
                p.iter().filter(|v| **v > top - 40.0).count() >= 4
            })
            .step_by(3)
            .map(|p| {
                let top = p.iter().copied().fold(f64::NEG_INFINITY, f64::max);
                centred(p.iter().map(|v| v.max(top - 40.0)).collect())
            })
            .collect();
        if shapes.len() >= 4 {
            mean_distance(&shapes, true)
        } else {
            0.0
        }
    } else {
        0.0
    };
    // the syllables: peaks of speech-band (300 Hz-4 kHz) energy, smoothed over 30 ms
    let raw: Vec<f64> = bands.iter().map(|b| 10.0 * (b[2..10].iter().sum::<f64>() + 1e-12).log10()).collect();
    let speech_band: Vec<f64> = (0..n).map(|i| (raw[i.saturating_sub(1)] + raw[i] + raw[(i + 1).min(n - 1)]) / 3.0).collect();
    let peaks = syllable_peaks(&speech_band, &sounding);
    let sounding_s = (sounding.iter().filter(|s| **s).count() as f64 / 100.0).max(0.05);
    let sharp_onsets = if peaks.is_empty() {
        1.0
    } else {
        peaks
            .iter()
            .filter(|&&p| {
                let from = p.saturating_sub(6).max(1) - 1;
                speech_band[from..=p].windows(2).map(|w| w[1] - w[0]).fold(f64::NEG_INFINITY, f64::max) > 9.0
            })
            .count() as f64
            / peaks.len() as f64
    };
    let shape = |b: &[f64; BANDS.len() - 1]| centred(b[2..12].iter().map(|e| (e + 1e-12).log10()).collect());
    let syllable_variety = if peaks.len() >= 3 { mean_distance(&peaks.iter().map(|p| shape(&bands[*p])).collect::<Vec<_>>(), false) } else { 0.0 };
    let shapes: Vec<Vec<f64>> = bands.iter().map(shape).collect();
    let flux = median(
        (0..n.saturating_sub(3))
            .filter(|i| sounding[*i] && sounding[i + 3])
            .map(|i| shapes[i].iter().zip(&shapes[i + 3]).map(|(a, b)| (a - b) * (a - b)).sum::<f64>().sqrt())
            .collect(),
    );
    let sounding_frames = sounding.iter().filter(|s| **s).count();
    let tonal = (0..n).filter(|i| voiced_any[*i] && sounding[*i]).count() as f64 / sounding_frames.max(1) as f64;
    let low = if sounding_frames == 0 {
        1.0
    } else {
        median((0..n).filter(|i| sounding[*i]).map(|i| (bands[i][0] + bands[i][1]) / (bands[i][..12].iter().sum::<f64>() + 1e-12)).collect())
    };
    Voice {
        voiced: idx.len(),
        core: idx.iter().filter(|i| frames[**i].aperiodicity < CORE_APERIODICITY).count(),
        high,
        runs: runs.iter().filter(|(_, len)| *len >= 5).count(),
        concentration,
        steady: steady_frames as f64 / idx.len().max(1) as f64,
        harmonics: median(harmonic_counts),
        aperiodicity: if idx.is_empty() { 1.0 } else { median(idx.iter().map(|i| frames[*i].aperiodicity).collect()) },
        loudest_dbfs: loudest,
        longest_s: runs.iter().map(|(_, len)| *len).max().unwrap_or(0) as f64 / 100.0,
        vibrato,
        contour_spread,
        timbre_change,
        syllables: peaks.len(),
        syllable_rate: peaks.len() as f64 / sounding_s,
        sharp_onsets,
        flux,
        syllable_variety,
        tonal,
        low,
        sounding_s: sounding_frames as f64 / 100.0,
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

    /// A whisper: each syllable a burst of noise through the mouth's two formants, gliding from one vowel to the next,
    /// rising and falling softly, and an "s" (the noise's high part) after every other one. Peak at `level`.
    pub(crate) fn whispered(level: f32) -> Vec<f32> {
        let mut seed = 17u64;
        let (mut y1, mut y2, mut z1, mut z2, mut hx, mut hy) = (0f32, 0f32, 0f32, 0f32, 0f32, 0f32);
        // a two-pole resonator at `f` (bandwidth `bw`), its state in (s1, s2)
        let res = |f: f32, bw: f32, s1: &mut f32, s2: &mut f32, x: f32| {
            let r = (-std::f32::consts::PI * bw / RATE as f32).exp();
            let y = x + 2.0 * r * (TAU * f / RATE as f32).cos() * *s1 - r * r * *s2;
            *s2 = *s1;
            *s1 = y;
            y
        };
        let mono: Vec<f32> = (0..RATE * 4)
            .map(|i| {
                let t = i as f32 / RATE as f32;
                let (k, at) = ((t / 0.25) as usize, t % 0.25);
                let (from, to) = (VOWELS[k % VOWELS.len()], VOWELS[(k + 2) % VOWELS.len()]);
                let g = (at / 0.25).min(1.0);
                let (f1, f2) = (from.0 + (to.0 - from.0) * g, from.1 + (to.1 - from.1) * g);
                let n = noise(&mut seed);
                let vowel = res(f1, 150.0, &mut y1, &mut y2, n) + 0.8 * res(f2, 200.0, &mut z1, &mut z2, n);
                let high = 0.9 * (hy + n - hx);
                (hx, hy) = (n, high);
                let env = if at < 0.19 { (at / 0.19 * std::f32::consts::PI).sin().powi(2) } else { 0.0 };
                let s = if k % 2 == 1 && at >= 0.19 { high * ((at - 0.19) / 0.06 * std::f32::consts::PI).sin() } else { 0.0 };
                vowel * env * 0.02 + s * 0.15
            })
            .collect();
        let peak = mono.iter().fold(0f32, |m, v| m.max(v.abs()));
        mono.iter().flat_map(|v| [v / peak * level, v / peak * level]).collect()
    }

    /// `pcm` through a room: an echo whose tail lasts `rt60` s, its first reflection as loud as the voice.
    pub(crate) fn in_a_room(pcm: &[f32], rt60: f32) -> Vec<f32> {
        let mut seed = 23u64;
        let taps = (rt60 * RATE as f32) as usize;
        let ir: Vec<f32> = (0..taps).map(|i| noise(&mut seed) * (-6.9 * i as f32 / taps as f32).exp()).collect();
        let norm = ir.iter().map(|x| x * x).sum::<f32>().sqrt();
        let mono: Vec<f32> = pcm.chunks_exact(2).map(|c| c[0]).collect();
        // sparse convolution (every 8th tap, scaled): enough for a room, fast enough for a test
        let mut wet = mono.clone();
        for (j, h) in ir.iter().enumerate().step_by(8) {
            let g = h / norm * 8f32.sqrt();
            for i in j..mono.len() {
                wet[i] += mono[i - j] * g;
            }
        }
        wet.iter().flat_map(|v| [*v, *v]).collect()
    }

    /// A synthetic sound: `pitch(t)` Hz with the harmonics `amps` (the same loudness pattern whatever the pitch, as
    /// a synthesizer's), times `env(t)`, 4 s of 48 kHz stereo at about `level` (peak).
    fn synth(pitch: impl Fn(f32) -> f32, amps: &[f32], env: impl Fn(f32) -> f32, level: f32) -> Vec<f32> {
        let mut phase = 0f32;
        let raw: Vec<f32> = (0..RATE * 4)
            .map(|i| {
                let t = i as f32 / RATE as f32;
                let f = pitch(t);
                phase = (phase + TAU * f / RATE as f32) % (TAU * 1000.0);
                amps.iter().enumerate().filter(|(k, _)| (*k + 1) as f32 * f < 20_000.0).map(|(k, a)| a * (phase * (k + 1) as f32).sin()).sum::<f32>()
                    * env(t)
            })
            .collect();
        let peak = raw.iter().fold(0f32, |m, v| m.max(v.abs())).max(1e-9);
        raw.iter().flat_map(|v| [v / peak * level, v / peak * level]).collect()
    }

    /// A voice is speech: a whole piece of it, one short sentence then silence or silence then a sentence, quiet or
    /// loud (the measures are the piece's own), over noise as loud as it, in a room, high, and whispered.
    #[test]
    fn a_voice_is_speech_however_it_reaches_the_microphone() {
        assert!(is_speech(&voice(0.0, 16, 0.3)), "{:?}", measure(&voice(0.0, 16, 0.3)));
        assert!(is_speech(&voice(0.0, 3, 0.3)), "one short sentence, then silence");
        assert!(is_speech(&voice(2.5, 3, 0.3)), "silence, then a short sentence");
        assert!(is_speech(&voice(0.0, 16, 0.01)), "quiet");
        // far from the microphone: its loudest frames at -52 dBFS still are someone talking; at -60 dBFS (the voice still
        // measured as one) it is too far away to be
        let quiet = measure(&voice(0.0, 16, 0.3 * 10f32.powf(-37.0 / 20.0)));
        assert!((quiet.loudest_dbfs + 52.0).abs() < 0.5 && quiet.is_speech(), "{quiet:?}");
        let far = measure(&voice(0.0, 16, 0.3 * 10f32.powf(-45.0 / 20.0)));
        assert!(far.voiced >= 15 && far.loudest_dbfs < -58.0 && !far.is_speech(), "{far:?}");
        let v = voice(0.0, 16, 0.3);
        let rms = |v: &[f32]| (v.iter().map(|x| x * x).sum::<f32>() / v.len() as f32).sqrt();
        let (mut seed, k) = (9u64, rms(&v) * 3f32.sqrt());
        let mix: Vec<f32> = v.iter().map(|x| x + noise(&mut seed) * k).collect();
        assert!(is_speech(&mix), "over noise as loud as it: {:?}", measure(&mix));
        let room = measure(&in_a_room(&v, 0.5));
        assert!(room.is_speech() && room.aperiodicity > CORE_APERIODICITY, "in a room (its echo): {room:?}");
        let high = measure(&voice_with(0.0, 16, 0.3, false, 4.4));
        assert!(high.is_speech() && high.voiced > 100, "a high voice, about 550 Hz (a child's): {high:?}");
        let whisper = measure(&whispered(0.3));
        assert!(whisper.is_speech() && whisper.voiced < 50 && whisper.is_whisper(), "whispered (no pitch): {whisper:?}");
        assert!(whisper.sharp_onsets <= 0.2, "its syllables rise softly: {whisper:?}");
        // syllables: about one or two peaks of the speech band each (a consonant, a vowel), never every wiggle
        let v = measure(&voice(0.0, 16, 0.3));
        assert!((12..=32).contains(&v.syllables) && v.vibrato < 0.2, "{v:?}");
    }

    /// What is not a voice is not speech, even with a voice's rhythm and a moving pitch: a tone that glides like one
    /// (no harmonics), a whistle, a melody or a held note, bursts of noise, silence; and a game's sounds: a lead with a
    /// vibrato, a siren, an engine, a call repeated just alike, drums.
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
        let saw: Vec<f32> = (1..=20).map(|k| 1.0 / k as f32).collect();
        // notes every half second with a 6 Hz vibrato: the pitch moves all the time, the timbre never does
        let lead = measure(&synth(
            |t| 196.0 * 2f32.powf((t * 2.0) as u32 as f32 % 5.0 * 2.0 / 12.0) * 2f32.powf(0.5 * (TAU * 6.0 * t).sin() / 12.0),
            &saw,
            |t| 0.5 + 0.5 * (t * 2.0 % 1.0),
            0.3,
        ));
        assert!(lead.timbre_change < 4.0 && !lead.is_speech(), "a lead changing notes: {lead:?}");
        // one note held with a 5,5 Hz vibrato, articulated every half second (a sax, a violin)
        let vibrato = measure(&synth(
            |t| 196.0 * 2f32.powf(0.6 * (TAU * 5.5 * t).sin() / 12.0),
            &saw,
            |t| 0.4 + 0.6 * (t * 2.0 % 1.0 * std::f32::consts::PI).sin().sqrt(),
            0.3,
        ));
        assert!(vibrato.vibrato > 0.5 && !vibrato.is_speech(), "a held note with a vibrato: {vibrato:?}");
        let siren = measure(&synth(|t| 300.0 + 170.0 * (0.5 + 0.5 * (TAU * t / 2.0).sin()), &[1.0, 0.5, 0.3, 0.2, 0.1], |_| 1.0, 0.3));
        assert!(siren.longest_s > 1.3 && !siren.is_speech(), "a siren: {siren:?}");
        let engine = measure(&synth(
            |t| 45.0 + 145.0 * (std::f32::consts::PI * t / 3.0).sin().powi(2),
            &(1..30).map(|k| 1.0 / (k as f32).powf(0.7)).collect::<Vec<_>>(),
            |_| 1.0,
            0.3,
        ));
        assert!(engine.longest_s > 1.3 && !engine.is_speech(), "an engine revving: {engine:?}");
        // a bark: a falling call, the same each time
        let bark = measure(&synth(
            |t| 520.0 - 220.0 * (t % 0.6 / 0.16).min(1.0),
            &[1.0, 0.8, 0.6, 0.5, 0.4, 0.3, 0.2],
            |t| if t % 0.6 < 0.16 { (t % 0.6 / 0.16 * std::f32::consts::PI).sin() } else { 0.0 },
            0.3,
        ));
        assert!(bark.timbre_change < 4.0 && !bark.is_speech(), "a call repeated: {bark:?}");
        // drums: a hit of noise, then a tone falling as it dies away, at a voice's rhythm
        let mut seed = 31u64;
        let drums: Vec<f32> = (0..RATE * 4)
            .flat_map(|i| {
                let at = (i % (RATE / 4)) as f32 / RATE as f32;
                let tone = (TAU * (90.0 + 120.0 * (-at * 30.0).exp()) * at).sin() * (-at * 12.0).exp();
                let v = (noise(&mut seed) * (-at * 80.0).exp() + tone) * 0.3;
                [v, v]
            })
            .collect();
        let drums = measure(&drums);
        assert!(drums.sharp_onsets >= 0.45 && !drums.is_speech(), "drums, struck: {drums:?}");
    }

    /// Each bound of the measures is where speech ends (a piece with few voiced frames has more room): the voice's,
    /// clear or muffled, and the whisper's.
    #[test]
    fn each_bound_is_where_speech_ends() {
        let clear = Voice {
            voiced: 200,
            core: 150,
            high: 0,
            runs: 10,
            concentration: 0.15,
            steady: 0.05,
            harmonics: 8.0,
            aperiodicity: 0.05,
            loudest_dbfs: -20.0,
            longest_s: 0.5,
            vibrato: 0.1,
            contour_spread: 2.0,
            timbre_change: 7.0,
            syllables: 15,
            syllable_rate: 5.0,
            sharp_onsets: 0.1,
            flux: 1.3,
            syllable_variety: 3.0,
            tonal: 0.7,
            low: 0.2,
            sounding_s: 3.0,
        };
        assert!(clear.is_voice() && !clear.is_whisper());
        let with = |base: &Voice, f: &dyn Fn(&mut Voice)| {
            let mut v = base.clone();
            f(&mut v);
            v.is_speech()
        };
        let edge = |base: &Voice, inside: &dyn Fn(&mut Voice), outside: &dyn Fn(&mut Voice), what: &str| {
            assert!(with(base, inside), "{what}: inside");
            assert!(!with(base, outside), "{what}: outside");
        };
        edge(&clear, &|v| v.loudest_dbfs = -57.9, &|v| v.loudest_dbfs = -58.1, "loudest");
        edge(&clear, &|v| v.voiced = 15, &|v| v.voiced = 14, "voiced");
        edge(&clear, &|v| v.runs = 1, &|v| v.runs = 0, "runs");
        edge(&clear, &|v| v.high = 400, &|v| v.high = 401, "high");
        edge(&clear, &|v| v.harmonics = 2.5, &|v| v.harmonics = 2.0, "harmonics");
        edge(&clear, &|v| v.longest_s = 1.3, &|v| v.longest_s = 1.31, "longest");
        edge(&clear, &|v| v.vibrato = 0.5, &|v| v.vibrato = 0.51, "vibrato");
        edge(&clear, &|v| (v.contour_spread, v.runs) = (0.03, 4), &|v| (v.contour_spread, v.runs) = (0.029, 4), "contour");
        assert!(with(&clear, &|v| (v.contour_spread, v.runs) = (0.0, 3)), "contour: three runs say nothing");
        edge(&clear, &|v| (v.sharp_onsets, v.flux) = (0.449, 0.9), &|v| (v.sharp_onsets, v.flux) = (0.45, 0.949), "struck");
        assert!(with(&clear, &|v| (v.sharp_onsets, v.flux) = (0.9, 0.95)), "struck: sharp but a changing spectrum");
        edge(&clear, &|v| v.aperiodicity = 0.28, &|v| (v.aperiodicity, v.syllable_rate) = (0.281, 1.0), "clear aperiodicity");
        edge(&clear, &|v| v.core = 5, &|v| (v.core, v.syllable_rate) = (4, 1.0), "core");
        // few voiced frames get room on the timbre, the concentration and the steadiness
        for (voiced, timbre, conc, steady) in [(200, 4.5, 0.33, 0.45), (60, 4.2, 0.43, 0.525), (20, 3.9, 0.53, 0.60)] {
            let at = |v: &mut Voice| v.voiced = voiced;
            edge(&clear, &|v| (at(v), v.timbre_change = timbre + 0.001).1, &|v| (at(v), v.timbre_change = timbre - 0.001).1, "timbre");
            edge(
                &clear,
                &|v| (at(v), v.concentration = conc - 0.001).1,
                &|v| (at(v), v.concentration = conc + 0.001, v.syllable_rate = 1.0).1,
                "concentration",
            );
            edge(&clear, &|v| (at(v), v.steady = steady - 0.001).1, &|v| (at(v), v.steady = steady + 0.001, v.syllable_rate = 1.0).1, "steady");
        }
        // muffled: less periodic, with syllables like speech's
        let muffled = Voice { aperiodicity: 0.33, core: 2, concentration: 0.40, steady: 0.5, ..clear.clone() };
        assert!(muffled.is_voice());
        edge(&muffled, &|v| v.aperiodicity = 0.37, &|v| v.aperiodicity = 0.371, "muffled aperiodicity");
        edge(&muffled, &|v| v.concentration = 0.449, &|v| v.concentration = 0.451, "muffled concentration");
        edge(&muffled, &|v| v.steady = 0.6, &|v| v.steady = 0.601, "muffled steadiness");
        edge(&muffled, &|v| v.syllable_rate = 2.0, &|v| v.syllable_rate = 1.99, "muffled rate, low");
        edge(&muffled, &|v| v.syllable_rate = 9.0, &|v| v.syllable_rate = 9.01, "muffled rate, high");
        edge(&muffled, &|v| v.flux = 0.95, &|v| v.flux = 0.949, "muffled flux");
        edge(&muffled, &|v| v.syllable_variety = 2.2, &|v| v.syllable_variety = 2.19, "muffled variety");
        edge(&muffled, &|v| v.sharp_onsets = 0.35, &|v| v.sharp_onsets = 0.351, "muffled onsets");
        // a whisper: no voice at all
        let whisper =
            Voice { voiced: 0, core: 0, runs: 0, harmonics: 0.0, timbre_change: 0.0, tonal: 0.1, sharp_onsets: 0.1, flux: 1.0, ..clear.clone() };
        assert!(!whisper.is_voice() && whisper.is_whisper());
        edge(&whisper, &|v| v.tonal = 0.35, &|v| v.tonal = 0.351, "whisper tonal");
        edge(&whisper, &|v| v.syllables = 3, &|v| v.syllables = 2, "whisper syllables");
        edge(&whisper, &|v| v.syllable_rate = 3.0, &|v| v.syllable_rate = 2.99, "whisper rate, low");
        edge(&whisper, &|v| v.syllable_rate = 9.0, &|v| v.syllable_rate = 9.01, "whisper rate, high");
        edge(&whisper, &|v| v.sharp_onsets = 0.2, &|v| v.sharp_onsets = 0.201, "whisper onsets");
        edge(&whisper, &|v| v.syllable_variety = 2.0, &|v| v.syllable_variety = 1.99, "whisper variety");
        edge(&whisper, &|v| v.low = 0.5, &|v| v.low = 0.501, "whisper low");
        edge(&whisper, &|v| v.flux = 0.75, &|v| v.flux = 0.749, "whisper flux");
        edge(&whisper, &|v| v.loudest_dbfs = -57.9, &|v| v.loudest_dbfs = -58.1, "whisper loudest");
    }

    /// What sounds is the piece's own: at most 30 dB under its loudest frames and over -65 dBFS. A short sentence with
    /// a fan 40 dB under it sounds for the sentence only; a quiet one (its loudest at -50 dBFS) over noise at -70 dBFS
    /// too.
    #[test]
    fn what_sounds_is_the_piece_s_own() {
        let mut seed = 41u64;
        let sentence = voice(0.0, 4, 0.3);
        let fan: Vec<f32> = sentence.iter().map(|_| noise(&mut seed) * 0.3 * 10f32.powf(-40.0 / 20.0)).collect();
        let v = measure(&sentence.iter().zip(&fan).map(|(a, b)| a + b).collect::<Vec<_>>());
        assert!(v.sounding_s > 0.5 && v.sounding_s < 1.2, "the sentence, not the fan: {v:?}");
        let quiet = voice(0.0, 4, 0.3 * 10f32.powf(-35.0 / 20.0));
        let floor: Vec<f32> = quiet.iter().map(|_| noise(&mut seed) * 10f32.powf(-70.0 / 20.0) * 3f32.sqrt()).collect();
        let v = measure(&quiet.iter().zip(&floor).map(|(a, b)| a + b).collect::<Vec<_>>());
        assert!(v.loudest_dbfs < -45.0 && v.sounding_s < 1.2, "not the noise under -65 dBFS: {v:?}");
    }

    /// Runs of voiced frames count from 50 ms: blips of 30 ms are not syllables; the middle of a vowel is clearly
    /// periodic, a voice in loud noise much less so.
    #[test]
    fn syllables_are_runs_and_vowels_are_clearly_periodic() {
        let blips = measure(&synth(|_| 150.0, &[1.0, 0.5, 0.3, 0.2], |t| if t % 0.2 < 0.03 { 1.0 } else { 0.0 }, 0.3));
        assert_eq!(blips.runs, 0, "{blips:?}");
        let v = voice(0.0, 16, 0.3);
        assert!(measure(&v).core * 4 > measure(&v).voiced * 3, "a clean voice: mostly clear");
        let rms = |v: &[f32]| (v.iter().map(|x| x * x).sum::<f32>() / v.len() as f32).sqrt();
        let (mut seed, k) = (9u64, rms(&v) * 3f32.sqrt() * 10f32.powf(3.0 / 20.0));
        let loud = measure(&v.iter().map(|x| x + noise(&mut seed) * k).collect::<Vec<_>>());
        assert!(loud.core * 2 < loud.voiced, "3 dB of noise over it: few clear frames: {loud:?}");
    }

    /// A syllable is a peak of the speech band that stands 6 dB over its surroundings (250 ms on each side) and 10 dB
    /// over the floor, 80 ms from the last: the wiggles of a sound that goes on are not syllables.
    #[test]
    fn syllables_stand_out_of_their_surroundings() {
        // silence (-60), then a sound that goes on at -20 with 2 dB wiggles every 100 ms, then three bumps of 8 dB
        let mut env = vec![-60.0; 40];
        env.extend((0..200).map(|i| -20.0 + if i % 10 == 5 { 2.0 } else { 0.0 }));
        env.extend((0..90).map(|i| -20.0 + if i % 30 == 15 { 8.0 } else { 0.0 }));
        env.extend(vec![-60.0; 40]);
        let sounding: Vec<bool> = env.iter().map(|e| *e > -50.0).collect();
        assert_eq!(syllable_peaks(&env, &sounding), [255, 285, 315]);
        // 50 ms apart: the second is not another syllable
        let mut close = vec![-60.0; 60];
        for at in [20, 25] {
            close[at] = -20.0;
        }
        assert_eq!(syllable_peaks(&close, &[true; 60]), [20]);
    }

    /// A frame is voiced when it sounds, is periodic enough and a neighbour sits at about its pitch: a pitch that
    /// jumps from frame to frame is not a voice.
    #[test]
    fn a_voiced_frame_has_a_neighbour_at_its_pitch() {
        let f = |f0: f64, aperiodicity: f64| Frame { rms: 0.1, f0, aperiodicity };
        let gliding_then_jumping = [f(100.0, 0.1), f(103.0, 0.1), f(106.0, 0.1), f(300.0, 0.1), f(110.0, 0.1), f(330.0, 0.1)];
        assert_eq!(voicing(&gliding_then_jumping, &[true; 6]), [true, true, true, false, false, false]);
        // two semitones away is not a neighbour (a semitone is the most a voice glides in 10 ms)
        let two_semitones = 2f64.powf(2.0 / 12.0);
        assert_eq!(voicing(&[f(100.0, 0.1), f(100.0 * two_semitones, 0.1), f(100.0, 0.1)], &[true; 3]), [false; 3]);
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
        assert!((f0 - 150.0).abs() < 0.1 && ap < 0.05, "{f0} {ap}");
        // between two lags (16000 / 233 = 68,67): found between them, not at the nearest (235 Hz)
        let y: Vec<f64> = (0..4000).map(|i| ((i as f64) * 233.0 * std::f64::consts::TAU / FS as f64).sin()).collect();
        let (f, _) = yin(&y, 800, &mut diff);
        assert!((f - 233.0).abs() < 0.3, "{f}");
        assert_eq!(harmonics(&power_spectrum(&x, 800), f0), 4, "2nd to 5th");
        let pure: Vec<f64> = (0..4000).map(|i| ((i as f64) * 150.0 * std::f64::consts::TAU / FS as f64).sin()).collect();
        assert_eq!(harmonics(&power_spectrum(&pure, 800), 150.0), 0);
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
            println!("{}\t{}\t{v:?}", p.file_stem().unwrap().to_string_lossy(), v.is_speech());
        }
        println!("speech: {passed} of {}", files.len());
    }
}
