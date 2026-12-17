//! Speech detection for Kalango Cast's live captions: [Silero VAD](https://github.com/snakers4/silero-vad) 6.2.1 (MIT,
//! Silero Team), embedded in the binary and run on the CPU with tract (pure Rust). A trained voice-activity detector:
//! for each 32 ms of sound at 16 kHz, the probability that someone is speaking. It replaces a hand-made rule over
//! pitch and harmonics that did not generalise to sounds it had not been tuned on (docs/MODELO-VAD.md).
//!
//! The model is `silero_vad_op18_ifless.onnx` from the silero-vad 6.2.1 package, unchanged (its authors' export
//! without the `If` that picks 8 or 16 kHz, which tract cannot type; the other two exports of the package do not run
//! in tract). Its SHA-256 is checked by a test, and its numbers match the package's own run (another test).

use std::sync::Arc;

use tract_onnx::prelude::*;
use tract_onnx::tract_core::tract_linalg::multithread::Executor;

/// The model's bytes (2,8 MB).
const MODEL: &[u8] = include_bytes!("../model/silero_vad_op18_ifless.onnx");
/// The rate the model takes.
pub const RATE: usize = 16_000;
/// Samples per step (32 ms at 16 kHz).
pub const FRAME: usize = 512;
/// Milliseconds per step.
pub const FRAME_MS: u32 = 32;
/// Samples of the step before that go in with each step (the model's context, as the package gives it).
const CONTEXT: usize = 64;
/// The model's recurrent state: (2, batch 1, 128).
const STATE: [usize; 3] = [2, 1, 128];

/// The detector: the optimised model and its buffers, run on the calling thread (one per thread).
pub struct Vad {
    state: TypedSimpleState,
    /// The step's input [1, CONTEXT + FRAME], refilled in place.
    input: Arc<Tensor>,
    rate: TValue,
}

impl std::fmt::Debug for Vad {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Vad").finish_non_exhaustive()
    }
}

impl Vad {
    /// Loads the embedded model (tens of milliseconds) and runs it once (a model tract cannot run fails here).
    pub fn new() -> Result<Vad, String> {
        let options = RunOptions { executor: Some(Executor::SingleThread), ..RunOptions::default() };
        let plan = tract_onnx::onnx()
            .model_for_read(&mut &MODEL[..])
            .and_then(|m| m.into_optimized())
            .and_then(|m| m.into_runnable_with_options(&options))
            .map_err(|e| format!("speech detection: could not prepare the model: {e:#}"))?;
        let state = TypedSimpleState::new(&plan).map_err(|e| format!("speech detection: {e:#}"))?;
        let input = Tensor::zero::<f32>(&[1, CONTEXT + FRAME]).map_err(|e| format!("speech detection: {e:#}"))?;
        let mut vad = Vad { state, input: Arc::new(input), rate: tensor0(RATE as i64).into() };
        let mut out = Vec::new();
        vad.probabilities(&[0.0; FRAME], &mut out).map_err(|e| format!("speech detection: the model does not run: {e}"))?;
        Ok(vad)
    }

    /// The speech probability (0 to 1) of each whole 32 ms step of `pcm` (16 kHz mono, -1 to 1), from a fresh state
    /// (each call is a sound of its own), into `out` (cleared first).
    pub fn probabilities(&mut self, pcm: &[f32], out: &mut Vec<f32>) -> Result<(), String> {
        out.clear();
        let mut recurrent: TValue = Tensor::zero::<f32>(&STATE).map_err(|e| e.to_string())?.into();
        for step in pcm.as_chunks::<FRAME>().0 {
            {
                // the last 64 samples of the step before (zeros before the first), then this step
                let input = Arc::get_mut(&mut self.input).ok_or("speech detection: the input is still in use")?;
                let mut view = input.try_as_plain_ram_mut().map_err(|e| e.to_string())?;
                let window = view.as_slice_mut::<f32>().map_err(|e| e.to_string())?;
                window.copy_within(FRAME.., 0);
                window[CONTEXT..].copy_from_slice(step);
            }
            let result = self
                .state
                .run(tvec![TValue::from_const(Arc::clone(&self.input)), self.rate.clone(), recurrent])
                .map_err(|e| format!("speech detection: {e:#}"))?;
            let p = result[0].try_as_plain_ram().and_then(|v| v.as_slice::<f32>().map(|s| s.first().copied())).map_err(|e| e.to_string())?;
            out.push(p.unwrap_or(0.0).clamp(0.0, 1.0));
            recurrent = result[1].clone();
        }
        // the next sound starts with no context
        if let Some(mut view) = Arc::get_mut(&mut self.input).and_then(|i| i.try_as_plain_ram_mut().ok()) {
            if let Ok(w) = view.as_slice_mut::<f32>() {
                w.fill(0.0);
            }
        }
        Ok(())
    }
}

/// The milliseconds of speech in `probabilities` (32 ms steps), found as the silero-vad package's
/// `get_speech_timestamps` finds it: speech starts at a step of at least `threshold`, ends at a step under
/// `threshold - 0.15`, and a stretch shorter than `min_ms` does not count.
pub fn speech_ms(probabilities: &[f32], threshold: f32, min_ms: u32) -> u32 {
    let end_below = threshold - 0.15;
    let (mut total, mut start) = (0u32, None::<usize>);
    for (i, &p) in probabilities.iter().chain(std::iter::once(&0.0)).enumerate() {
        match start {
            None if p >= threshold => start = Some(i),
            Some(s) if p < end_below || i == probabilities.len() => {
                let ms = (i - s) as u32 * FRAME_MS;
                if ms >= min_ms {
                    total += ms;
                }
                start = None;
            }
            _ => {}
        }
    }
    total
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The embedded model is the silero-vad 6.2.1 package's `silero_vad_op18_ifless.onnx`, byte for byte.
    #[test]
    fn the_model_is_the_published_one() {
        use sha2::Digest;
        let sum: String = sha2::Sha256::digest(MODEL).iter().map(|b| format!("{b:02x}")).collect();
        assert_eq!(sum, "7671cd04b004e9076da0d4a7b1a5aec36adf161c39230c1cb94a4fd5db6bbd28");
    }

    /// A vowel-like sound (harmonics of a gliding 120 Hz voice shaped by three formants, in syllables): tract's
    /// probabilities are the silero-vad package's own (its `load_silero_vad()` model, PyTorch, step by step), to 1e-3.
    #[test]
    fn tract_runs_the_model_as_the_package_does() {
        let pcm = vowels();
        let mut vad = Vad::new().unwrap();
        let mut p = Vec::new();
        vad.probabilities(&pcm, &mut p).unwrap();
        assert_eq!(p.len(), REFERENCE.len());
        for (i, (a, b)) in p.iter().zip(REFERENCE).enumerate() {
            assert!((a - b).abs() < 1e-3, "step {i}: tract {a}, package {b}");
        }
        // each call starts afresh: the same sound gives the same numbers
        let mut again = Vec::new();
        vad.probabilities(&pcm, &mut again).unwrap();
        assert_eq!(p, again);
    }

    /// The probabilities of every piece of the folders of KALANGO_CAST_CORPUS (separated by `:`; raw float stereo
    /// 48 kHz, `*.f32`, as the captions get them), averaged down to 16 kHz mono as the captions do, each into
    /// KALANGO_CAST_VAD_OUT/<name>.f32 (raw float, one per 32 ms): for measuring the gate on a corpus.
    #[test]
    #[ignore = "needs KALANGO_CAST_CORPUS and KALANGO_CAST_VAD_OUT"]
    fn probabilities_of_a_corpus() {
        let out = std::path::PathBuf::from(std::env::var("KALANGO_CAST_VAD_OUT").unwrap());
        std::fs::create_dir_all(&out).unwrap();
        let mut vad = Vad::new().unwrap();
        let (t0, mut pieces, mut p) = (std::time::Instant::now(), 0, Vec::new());
        for dir in std::env::var("KALANGO_CAST_CORPUS").unwrap().split(':') {
            for e in std::fs::read_dir(dir).unwrap().flatten() {
                let path = e.path();
                if path.extension().is_none_or(|x| x != "f32") {
                    continue;
                }
                let raw = std::fs::read(&path).unwrap();
                let st: Vec<f32> = raw.as_chunks::<4>().0.iter().map(|b| f32::from_le_bytes(*b)).collect();
                let mono: Vec<f32> =
                    st.as_chunks::<6>().0.iter().map(|c| ((c[0] + c[1]) * 0.5 + (c[2] + c[3]) * 0.5 + (c[4] + c[5]) * 0.5) / 3.0).collect();
                vad.probabilities(&mono, &mut p).unwrap();
                std::fs::write(out.join(path.file_name().unwrap()), p.iter().flat_map(|v| v.to_le_bytes()).collect::<Vec<u8>>()).unwrap();
                pieces += 1;
            }
        }
        eprintln!("{pieces} pieces in {:?}", t0.elapsed());
    }

    /// Silence and a steady tone are not speech.
    #[test]
    fn silence_and_a_tone_are_not_speech() {
        let mut vad = Vad::new().unwrap();
        let mut p = Vec::new();
        vad.probabilities(&vec![0.0; RATE * 2], &mut p).unwrap();
        assert_eq!(p.len(), RATE * 2 / FRAME);
        assert!(p.iter().all(|&v| v < 0.1), "{p:?}");
        let tone: Vec<f32> = (0..RATE * 2).map(|i| (i as f32 * 440.0 * std::f32::consts::TAU / RATE as f32).sin() * 0.3).collect();
        vad.probabilities(&tone, &mut p).unwrap();
        assert!(p.iter().all(|&v| v < 0.1), "{p:?}");
        assert_eq!(speech_ms(&p, 0.5, 250), 0);
    }

    /// Speech stretches as the package counts them: from a step at the threshold to one under it by 0.15, the short
    /// ones left out.
    #[test]
    fn speech_is_counted_in_stretches() {
        let p = [0.1, 0.6, 0.4, 0.36, 0.2, 0.9, 0.95, 0.1, 0.1, 0.7, 0.7, 0.7, 0.7, 0.7, 0.7, 0.7, 0.7];
        // 0.6 0.4 0.36 (ends at 0.2): 3 steps; 0.9 0.95: 2 steps; the last 8 steps run to the end
        assert_eq!(speech_ms(&p, 0.5, 0), (3 + 2 + 8) * FRAME_MS);
        assert_eq!(speech_ms(&p, 0.5, 96), (3 + 8) * FRAME_MS, "the 64 ms stretch is too short");
        assert_eq!(speech_ms(&p, 0.8, 0), 2 * FRAME_MS);
        assert_eq!(speech_ms(&[], 0.5, 0), 0);
    }

    /// 2 s at 16 kHz: harmonics of a voice gliding around 120 Hz, shaped by formants at 700, 1200 and 2600 Hz, in
    /// syllables (4 a second). The same formula is in docs/MODELO-VAD.md, with the script that made [`REFERENCE`].
    fn vowels() -> Vec<f32> {
        use std::f64::consts::TAU;
        let mut phase = 0.0f64;
        (0..RATE * 2)
            .map(|i| {
                let t = i as f64 / RATE as f64;
                let f0 = 120.0 + 15.0 * (TAU * 1.5 * t).sin();
                phase += TAU * f0 / RATE as f64;
                let mut x = 0.0;
                for h in 1..=30 {
                    let f = h as f64 * f0;
                    let a: f64 = [(700.0, 90.0), (1200.0, 110.0), (2600.0, 160.0)].iter().map(|(c, bw)| 1.0 / (1.0 + ((f - c) / bw).powi(2))).sum();
                    x += a * (h as f64 * phase).sin();
                }
                let syllables = (0.5 - 0.5 * (TAU * 4.0 * t).cos()).powi(2);
                (0.08 * x * syllables) as f32
            })
            .collect()
    }

    /// The package's probabilities for [`vowels`] (docs/MODELO-VAD.md has the script).
    #[rustfmt::skip]
    const REFERENCE: [f32; 62] = [
        0.0189554, 0.055349, 0.170618, 0.444049, 0.453559, 0.696077, 0.597267, 0.354339, 0.371866, 0.207759, 0.151383, 0.151563, 0.114217, 0.260955, 0.271024, 0.158139, 0.243602, 0.0761601, 0.0799486, 0.0468009, 0.0585466, 0.114456, 0.144797, 0.0743667, 0.0701706, 0.0401432, 0.0572577, 0.0305467, 0.0370626, 0.102806, 0.0473454, 0.0510929, 0.0229264, 0.0278384, 0.021863, 0.0609187, 0.0595474, 0.0385093, 0.0224932, 0.0435742, 0.0180534, 0.0179524, 0.040237, 0.0629504, 0.135283, 0.130246, 0.0491401, 0.0529168, 0.0218903, 0.0213532, 0.0219793, 0.0279319, 0.0582058, 0.0758468, 0.0463191, 0.0570357, 0.0107003, 0.0208149, 0.0366117, 0.0362316, 0.0569014, 0.0237316,
    ];
}
