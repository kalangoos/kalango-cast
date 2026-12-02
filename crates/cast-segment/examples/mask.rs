//! Writes the person mask of a picture, to look at it:
//!
//! ```sh
//! cargo run --release -p cast-segment --example mask -- frame.ppm mask.pgm
//! ```
//!
//! The input is a binary PPM (P6) of any size; the output is the mask as a binary PGM (P5) at the model's
//! resolution (white = person).

#[path = "../tests/support/ppm.rs"]
mod ppm;

use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::time::Instant;

use cast_segment::Segmenter;

fn main() -> ExitCode {
    let arguments: Vec<PathBuf> = std::env::args_os().skip(1).map(PathBuf::from).collect();
    let [input, output] = &arguments[..] else {
        eprintln!("usage: mask <frame.ppm> <mask.pgm>");
        return ExitCode::FAILURE;
    };
    match run(input, output) {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("mask: {e}");
            ExitCode::FAILURE
        }
    }
}

fn run(input: &Path, output: &Path) -> Result<(), String> {
    let frame = ppm::read(input)?;
    let mut segmenter = Segmenter::new()?;
    let (width, height) = segmenter.mask_size();
    let started = Instant::now();
    let mask = segmenter.segment(&frame.rgba, frame.width, frame.height, frame.width as usize * 4);
    let elapsed = started.elapsed();
    let mut pgm = format!("P5\n{width} {height}\n255\n").into_bytes();
    pgm.extend_from_slice(mask);
    std::fs::write(output, pgm).map_err(|e| format!("{}: {e}", output.display()))?;
    let person = mask.iter().filter(|&&m| m >= 128).count() as f64 / mask.len() as f64;
    println!(
        "{}: {}×{} → {width}×{height} mask in {:.2} ms, {:.1} % person",
        input.display(),
        frame.width,
        frame.height,
        elapsed.as_secs_f64() * 1000.0,
        person * 100.0
    );
    Ok(())
}
