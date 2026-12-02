//! How long a frame takes and how much it allocates, and where tract spends the time. Opt-in, in the optimised
//! build:
//!
//! ```sh
//! cargo test --release -p cast-segment --features threads --test benchmark -- --ignored --nocapture
//! ```
//!
//! Without `--features threads` only the single-thread numbers are measured.

use std::collections::BTreeMap;
use std::time::{Duration, Instant};

use cast_segment::Segmenter;
use tract_onnx::prelude::*;
// tract's evaluation of one node of the graph (what a plain run calls for each node)
use tract_onnx::tract_hir::tract_core::plan::eval as run_node;

const MODEL: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/model/selfie_segmenter_landscape.onnx");

const RUNS: usize = 100;
const WARM_UP: usize = 10;

/// A frame with some texture (a diagonal gradient): the time does not depend on the content.
fn frame(width: usize, height: usize) -> Vec<u8> {
    let mut data = Vec::with_capacity(width * height * 4);
    for y in 0..height {
        for x in 0..width {
            data.extend_from_slice(&[(x * 255 / width) as u8, (y * 255 / height) as u8, ((x + y) % 256) as u8, 255]);
        }
    }
    data
}

fn milliseconds(duration: Duration) -> f64 {
    duration.as_secs_f64() * 1000.0
}

/// The thread counts measured: a second thread only with the `threads` feature.
const THREADS: &[usize] = if cfg!(feature = "threads") { &[1, 2] } else { &[1] };

fn segmenter(threads: usize) -> Segmenter {
    #[cfg(feature = "threads")]
    let segmenter = Segmenter::with_threads(threads);
    #[cfg(not(feature = "threads"))]
    let segmenter = {
        assert_eq!(threads, 1, "more threads need the `threads` feature");
        Segmenter::new()
    };
    segmenter.expect("model")
}

#[test]
#[ignore = "benchmark: cargo test --release -p cast-segment --test benchmark -- --ignored --nocapture"]
fn milliseconds_per_frame() {
    let model = std::fs::metadata(MODEL).map(|m| m.len()).unwrap_or(0);
    println!("embedded model: {model} bytes; build: {}", if cfg!(debug_assertions) { "debug" } else { "release" });
    if !cfg!(feature = "threads") {
        println!("(single thread only: build with --features threads to measure 2)");
    }
    for &threads in THREADS {
        let started = Instant::now();
        let mut segmenter = segmenter(threads);
        println!("{threads} thread(s): load and plan {:.1} ms", milliseconds(started.elapsed()));
        for (width, height) in [(256, 144), (1280, 720), (1920, 1080)] {
            let image = frame(width, height);
            let stride = width * 4;
            for _ in 0..WARM_UP {
                segmenter.segment(&image, width as u32, height as u32, stride);
            }
            let mut times: Vec<Duration> = (0..RUNS)
                .map(|_| {
                    let started = Instant::now();
                    std::hint::black_box(segmenter.segment(&image, width as u32, height as u32, stride));
                    started.elapsed()
                })
                .collect();
            times.sort();
            // counted on this thread only: with 2 threads, the pool's allocations are not in the count
            let allocations = allocation_counter::measure(|| {
                segmenter.segment(&image, width as u32, height as u32, stride);
            });
            println!(
                "  {width:4}×{height:<4} median {:6.3} ms (min {:6.3}, p90 {:6.3}); per frame: {} allocations, \
                 {} KiB, peak {} KiB",
                milliseconds(times[RUNS / 2]),
                milliseconds(times[0]),
                milliseconds(times[RUNS * 9 / 10]),
                allocations.count_total,
                allocations.bytes_total / 1024,
                allocations.bytes_max / 1024,
            );
            assert_eq!(segmenter.last_error(), None);
        }
    }
}

/// The network's time by tract operator (summed over the nodes of each kind): where to look when it must get faster.
#[test]
#[ignore = "benchmark: cargo test --release -p cast-segment --test benchmark -- --ignored --nocapture"]
fn milliseconds_per_operator() {
    let plan = tract_onnx::onnx()
        .model_for_path(MODEL)
        .and_then(|model| model.into_optimized())
        .and_then(|model| model.into_runnable_with_options(&RunOptions::default()))
        .expect("model");
    let mut state = TypedSimpleState::new(&plan).expect("state");
    let input = Tensor::zero::<f32>(&[1, 3, 144, 256]).expect("input");
    let mut times: BTreeMap<String, (Duration, usize)> = BTreeMap::new();
    for run in 0..WARM_UP + RUNS {
        let counted = run >= WARM_UP;
        state
            .run_plan_with_eval(tvec![input.clone().into_tvalue()], |context, op_state, node, inputs| {
                let started = Instant::now();
                let outputs = run_node(context, op_state, node, inputs);
                if counted {
                    let entry = times.entry(node.op().name().to_string()).or_default();
                    entry.0 += started.elapsed();
                    entry.1 += 1;
                }
                outputs
            })
            .expect("run");
    }
    let mut rows: Vec<_> = times.into_iter().collect();
    rows.sort_by_key(|(_, (time, _))| std::cmp::Reverse(*time));
    let total: Duration = rows.iter().map(|(_, (time, _))| *time).sum();
    println!("network alone: {:.3} ms per run", milliseconds(total) / RUNS as f64);
    for (name, (time, count)) in rows {
        println!("  {name:28} {:6.3} ms ({} nodes)", milliseconds(time) / RUNS as f64, count / RUNS);
    }
}
