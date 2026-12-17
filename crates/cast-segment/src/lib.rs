//! Person segmentation for Kalango Cast's background blur: which pixels of a camera frame are the person.
//!
//! The model ships inside the binary (nothing is downloaded at run time): Google's MediaPipe selfie segmenter,
//! landscape variant (256×144, Apache-2.0), converted to ONNX — origin, licence, conversion and checks are in
//! `docs/MODELO-SEGMENTACAO.md`. Inference is pure Rust on the CPU (`tract-onnx`), planned and optimised once in
//! [`Segmenter::new`].
//!
//! [`Segmenter::segment`] takes a whole frame of any size (RGBA; [`Segmenter::segment_bgra`] for the capture's
//! BGRx) and shrinks it itself into the model's input, so the caller does not need a downscaled copy. The mask
//! comes back at the model's resolution ([`Segmenter::mask_size`]); the blur scales it up to the frame.
//!
//! The segmenter's own buffers (the input tensor, the shrink tables, the mask) are allocated once and reused;
//! tract still allocates the network's intermediate tensors on each run (counted by the benchmark in
//! `tests/benchmark.rs`).

use std::sync::Arc;

use tract_linalg::multithread::Executor;
use tract_onnx::prelude::*;
use tract_onnx::tract_hir::internal::{ensure, TractErrorContext};

/// The model, embedded: MediaPipe selfie segmenter (landscape), NCHW float32. Input `input` [1, 3, 144, 256], RGB
/// in [0, 1]; output `mask` [1, 1, 144, 256], the person probability in [0, 1].
const MODEL: &[u8] = include_bytes!("../model/selfie_segmenter_landscape.onnx");

/// Shrinking a frame averages at most this many source pixels per axis for each model pixel: an exact box filter
/// up to 4:1, a sub-sampled one beyond (a 1080p frame is 7.5:1), so the cost does not grow with the frame.
const MAX_TAPS: usize = 4;

/// Bytes per pixel of the frames [`Segmenter::segment`] reads (RGBA / BGRA / BGRx).
const PIXEL_BYTES: usize = 4;

/// The person segmenter: one optimised plan of the embedded model plus every buffer a frame needs.
pub struct Segmenter {
    state: TypedSimpleState,
    /// The model input [1, 3, height, width], refilled in place for each frame.
    input: Arc<Tensor>,
    width: usize,
    height: usize,
    mask: Vec<u8>,
    shrink: Shrink,
    last_error: Option<String>,
}

impl std::fmt::Debug for Segmenter {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Segmenter").field("mask_size", &self.mask_size()).field("last_error", &self.last_error).finish_non_exhaustive()
    }
}

impl Segmenter {
    /// Loads the embedded model and prepares it (optimised plan, one warm-up run) to run on the calling thread —
    /// the blur shares the CPU with capture and encoding, and for this small network a second thread does not pay
    /// (see the `threads` feature).
    pub fn new() -> Result<Segmenter, String> {
        Segmenter::with_executor(Executor::SingleThread)
    }

    /// Like [`Segmenter::new`], with the network's matrix products spread over `threads` threads of a pool owned
    /// by this segmenter (0 and 1 both mean the calling thread only). Needs the `threads` feature.
    #[cfg(feature = "threads")]
    pub fn with_threads(threads: usize) -> Result<Segmenter, String> {
        if threads <= 1 {
            return Segmenter::new();
        }
        let pool = rayon::ThreadPoolBuilder::new()
            .num_threads(threads)
            .thread_name(|n| format!("cast-segment-{n}"))
            .build()
            .map_err(|e| format!("segmentation: could not start {threads} threads: {e}"))?;
        Segmenter::with_executor(Executor::MultiThread(Arc::new(pool)))
    }

    fn with_executor(executor: Executor) -> Result<Segmenter, String> {
        // the executor is the plan's own, whatever tract's process-wide default is
        let options = RunOptions { executor: Some(executor), ..RunOptions::default() };
        let plan = tract_onnx::onnx()
            .model_for_read(&mut &MODEL[..])
            .and_then(|model| model.into_optimized())
            .and_then(|model| model.into_runnable_with_options(&options))
            .map_err(|e| format!("segmentation: could not prepare the model: {e:#}"))?;
        let (width, height) = model_size(&plan).map_err(|e| format!("segmentation: unexpected model: {e:#}"))?;
        let input = Tensor::zero::<f32>(&[1, 3, height, width]).map_err(|e| format!("segmentation: could not allocate the input: {e:#}"))?;
        let state = TypedSimpleState::new(&plan).map_err(|e| format!("segmentation: {e:#}"))?;
        let mut segmenter = Segmenter {
            state,
            input: Arc::new(input),
            width,
            height,
            mask: vec![0; width * height],
            shrink: Shrink::with_capacity(width, height),
            last_error: None,
        };
        // one run now: a model tract cannot execute fails here and not on the first frame, and the first frame
        // does not pay for the warm-up
        segmenter.infer().map_err(|e| format!("segmentation: the model does not run: {e:#}"))?;
        segmenter.mask.fill(0);
        Ok(segmenter)
    }

    /// The mask's resolution (the model's): width, height.
    pub fn mask_size(&self) -> (u32, u32) {
        (self.width as u32, self.height as u32)
    }

    /// The person mask of an RGBA frame (bytes R, G, B, A; alpha is ignored), `width`×`height` pixels with `stride`
    /// bytes from one row to the next. The frame may be any size: it is shrunk (box filter) into the model's
    /// input — or used as is when it already has [`Segmenter::mask_size`].
    ///
    /// Returns the mask at [`Segmenter::mask_size`], row by row without padding: 0 = background, 255 = person,
    /// values in between where the model is unsure (a soft edge to blend with; 128 is the 50 % line). The slice
    /// is the segmenter's own buffer, overwritten by the next call. If inference fails (it should not: the plan
    /// is fixed and was run in [`Segmenter::new`]) the previous mask stays and [`Segmenter::last_error`] says why.
    ///
    /// # Panics
    ///
    /// If the frame is empty, `stride` is shorter than a row (`width` × 4 bytes) or `rgba` is shorter than the
    /// frame (`stride` × (`height` − 1) + `width` × 4 bytes).
    pub fn segment(&mut self, rgba: &[u8], width: u32, height: u32, stride: usize) -> &[u8] {
        self.segment_with::<0, 2>(rgba, width, height, stride)
    }

    /// [`Segmenter::segment`] for frames in B, G, R, A/x byte order (the capture's BGRx).
    pub fn segment_bgra(&mut self, bgra: &[u8], width: u32, height: u32, stride: usize) -> &[u8] {
        self.segment_with::<2, 0>(bgra, width, height, stride)
    }

    /// Why the last [`Segmenter::segment`] kept the previous mask, if it did.
    pub fn last_error(&self) -> Option<&str> {
        self.last_error.as_deref()
    }

    /// `RED` and `BLUE` are the byte offsets of red and blue within a pixel (green is always 1).
    fn segment_with<const RED: usize, const BLUE: usize>(&mut self, frame: &[u8], width: u32, height: u32, stride: usize) -> &[u8] {
        check_frame(frame.len(), width, height, stride);
        self.shrink.prepare(width as usize, height as usize, stride, self.width, self.height);
        let result = self.fill_input::<RED, BLUE>(frame).and_then(|()| self.infer());
        self.last_error = result.err().map(|e| format!("{e:#}"));
        &self.mask
    }

    /// Shrinks the frame into the planar input tensor, scaled to [0, 1].
    fn fill_input<const RED: usize, const BLUE: usize>(&mut self, frame: &[u8]) -> TractResult<()> {
        // tract let go of the input at the end of the previous run, so this is the same buffer, not a copy
        let input = Arc::make_mut(&mut self.input);
        let mut view = input.try_as_plain_ram_mut()?;
        let data = view.as_slice_mut::<f32>()?;
        let plane = self.width * self.height;
        let (red, rest) = data.split_at_mut(plane);
        let (green, blue) = rest.split_at_mut(plane);
        let shrink = &self.shrink;
        for (y, row) in shrink.rows.iter().enumerate() {
            let row_scale = 1.0 / (255.0 * row.count as f32);
            let line = y * self.width;
            for (x, column) in shrink.columns.iter().enumerate() {
                let (mut r, mut g, mut b) = (0u32, 0u32, 0u32);
                for &row_offset in &row.offsets[..row.count] {
                    for &column_offset in &column.offsets[..column.count] {
                        let at = row_offset + column_offset;
                        // one bounds check per pixel: the channel indexes are constants below 4
                        let pixel = &frame[at..at + PIXEL_BYTES];
                        r += u32::from(pixel[RED]);
                        g += u32::from(pixel[1]);
                        b += u32::from(pixel[BLUE]);
                    }
                }
                let scale = row_scale / column.count as f32;
                red[line + x] = r as f32 * scale;
                green[line + x] = g as f32 * scale;
                blue[line + x] = b as f32 * scale;
            }
        }
        Ok(())
    }

    /// Runs the network on the input tensor and turns the person probability into the u8 mask.
    fn infer(&mut self) -> TractResult<()> {
        let outputs = self.state.run(tvec![TValue::from_const(Arc::clone(&self.input))])?;
        let output = outputs.first().context("the model gave no output")?;
        let view = output.try_as_plain_ram()?;
        let probability = view.as_slice::<f32>()?;
        ensure!(probability.len() == self.mask.len(), "mask of {} values, expected {}", probability.len(), self.mask.len());
        for (mask, &p) in self.mask.iter_mut().zip(probability) {
            // `as` saturates (and turns NaN into 0)
            *mask = (p * 255.0 + 0.5) as u8;
        }
        Ok(())
    }
}

/// The model's input resolution from the plan, checking the input and output are the shapes this crate fills.
fn model_size(plan: &TypedSimplePlan) -> TractResult<(usize, usize)> {
    let model = plan.model();
    let input = model.input_fact(0)?.shape.as_concrete().context("input shape is not fixed")?.to_vec();
    let output = model.output_fact(0)?.shape.as_concrete().context("output shape is not fixed")?.to_vec();
    ensure!(input.len() == 4 && input[0] == 1 && input[1] == 3, "input shape {input:?}, expected [1, 3, H, W]");
    ensure!(output == [1, 1, input[2], input[3]], "output shape {output:?} does not match the input {input:?}");
    Ok((input[3], input[2]))
}

/// The frame geometry checks of [`Segmenter::segment`] (see its `# Panics`).
fn check_frame(len: usize, width: u32, height: u32, stride: usize) {
    assert!(width > 0 && height > 0, "segmentation: empty frame ({width}×{height})");
    let row = width as usize * PIXEL_BYTES;
    assert!(stride >= row, "segmentation: stride of {stride} bytes is shorter than a row of {width} pixels");
    let needed = stride.checked_mul(height as usize - 1).and_then(|rows| rows.checked_add(row)).expect("segmentation: frame size overflows");
    assert!(len >= needed, "segmentation: {len} bytes for a {width}×{height} frame with stride {stride} ({needed} needed)");
}

/// Which source pixels each model pixel averages: byte offsets of up to [`MAX_TAPS`] columns and rows.
#[derive(Clone, Copy, Debug, Default)]
struct Taps {
    offsets: [usize; MAX_TAPS],
    count: usize,
}

impl Taps {
    /// The source pixels for output index `index` of `out` along an axis of `size` source pixels, `step` bytes
    /// apart: up to [`MAX_TAPS`] evenly spread over the output pixel's footprint (the nearest one when enlarging).
    fn new(index: usize, out: usize, size: usize, step: usize) -> Taps {
        let ratio = size as f64 / out as f64;
        let count = (ratio.ceil() as usize).clamp(1, MAX_TAPS);
        let mut taps = Taps { count, ..Taps::default() };
        for (k, offset) in taps.offsets[..count].iter_mut().enumerate() {
            let centre = (index as f64 + (k as f64 + 0.5) / count as f64) * ratio - 0.5;
            let source = (centre.round().max(0.0) as usize).min(size - 1);
            *offset = source * step;
        }
        taps
    }
}

/// The shrink tables for the current frame geometry, rebuilt only when it changes (in place: no allocation).
#[derive(Debug)]
struct Shrink {
    geometry: Option<(usize, usize, usize)>,
    columns: Vec<Taps>,
    rows: Vec<Taps>,
}

impl Shrink {
    fn with_capacity(width: usize, height: usize) -> Shrink {
        Shrink { geometry: None, columns: Vec::with_capacity(width), rows: Vec::with_capacity(height) }
    }

    fn prepare(&mut self, width: usize, height: usize, stride: usize, out_width: usize, out_height: usize) {
        if self.geometry == Some((width, height, stride)) {
            return;
        }
        self.columns.clear();
        self.columns.extend((0..out_width).map(|x| Taps::new(x, out_width, width, PIXEL_BYTES)));
        self.rows.clear();
        self.rows.extend((0..out_height).map(|y| Taps::new(y, out_height, height, stride)));
        self.geometry = Some((width, height, stride));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const RGBA: usize = 4;

    /// A frame of `width`×`height` RGBA pixels with `padding` extra bytes per row, filled by `colour(x, y)`.
    fn frame(width: usize, height: usize, padding: usize, colour: impl Fn(usize, usize) -> [u8; 3]) -> Vec<u8> {
        let stride = width * RGBA + padding;
        let mut data = vec![0xA5; stride * height];
        for y in 0..height {
            for x in 0..width {
                let [r, g, b] = colour(x, y);
                data[y * stride + x * RGBA..][..RGBA].copy_from_slice(&[r, g, b, 255]);
            }
        }
        data
    }

    /// A plain wall, slightly brighter to the right.
    fn wall(x: f32) -> [u8; 3] {
        let shade = 0.85 + 0.15 * x;
        [(170.0 * shade) as u8, (165.0 * shade) as u8, (150.0 * shade) as u8]
    }

    /// Where a drawn head-and-shoulders figure is, in coordinates relative to the frame (0..1): what it is
    /// (`None` = the wall) at a point. The figure: hair, face, neck and a shirt, centred, shoulders cut by the
    /// bottom edge — what a webcam sees.
    fn figure_at(u: f32, v: f32) -> Option<[u8; 3]> {
        // laid out on a 256×144 grid and scaled with the frame
        let (x, y) = (u * 256.0, v * 144.0);
        let (centre, shoulders) = (128.0, 80.0);
        let torso = ((x - centre) / 62.0).powi(2) + ((y - shoulders - 70.0) / 70.0).powi(2) < 1.0 && y > shoulders;
        let neck = (x - centre).abs() < 10.0 && y > shoulders - 14.0 && y <= shoulders + 4.0;
        let head = ((x - centre) / 21.0).powi(2) + ((y - shoulders + 34.0) / 27.0).powi(2) < 1.0;
        if head && y < shoulders - 46.0 {
            Some([50, 35, 25])
        } else if head {
            Some([215, 170, 140])
        } else if neck {
            Some([205, 160, 130])
        } else if torso {
            Some([45, 70, 130])
        } else {
            None
        }
    }

    fn figure_frame(width: usize, height: usize, padding: usize) -> Vec<u8> {
        frame(width, height, padding, |x, y| {
            let (u, v) = ((x as f32 + 0.5) / width as f32, (y as f32 + 0.5) / height as f32);
            figure_at(u, v).unwrap_or_else(|| wall(u))
        })
    }

    fn person_share(mask: &[u8]) -> f64 {
        mask.iter().filter(|&&m| m >= 128).count() as f64 / mask.len() as f64
    }

    #[test]
    fn the_embedded_model_loads_with_its_resolution() {
        let mut segmenter = Segmenter::new().expect("model");
        assert_eq!(segmenter.mask_size(), (256, 144));
        let image = figure_frame(256, 144, 0);
        assert_eq!(segmenter.segment(&image, 256, 144, 256 * RGBA).len(), 256 * 144);
        assert_eq!(segmenter.last_error(), None);
    }

    #[test]
    fn uniform_frames_have_no_person() {
        let mut segmenter = Segmenter::new().expect("model");
        for (width, height) in [(256, 144), (1280, 720), (640, 480)] {
            for grey in [0, 60, 128, 200, 255] {
                let image = frame(width, height, 0, |_, _| [grey, grey, grey]);
                let mask = segmenter.segment(&image, width as u32, height as u32, width * RGBA);
                let max = mask.iter().copied().max().unwrap_or(0);
                assert!(max < 32, "grey {grey} at {width}×{height}: mask up to {max}");
            }
        }
    }

    #[test]
    fn a_drawn_head_and_shoulders_is_a_person() {
        let mut segmenter = Segmenter::new().expect("model");
        // a 720p camera frame with padded rows: the whole path (shrink, channel order, stride) on the way
        let (width, height, padding) = (1280, 720, 64);
        let image = figure_frame(width, height, padding);
        let mask = segmenter.segment(&image, width as u32, height as u32, width * RGBA + padding).to_vec();
        let (mask_width, mask_height) = segmenter.mask_size();
        let (mut inside, mut outside) = ((0usize, 0usize), (0usize, 0usize));
        for y in 0..mask_height as usize {
            for x in 0..mask_width as usize {
                let (u, v) = ((x as f32 + 0.5) / mask_width as f32, (y as f32 + 0.5) / mask_height as f32);
                let person = mask[y * mask_width as usize + x] >= 128;
                let counter = if figure_at(u, v).is_some() { &mut inside } else { &mut outside };
                counter.0 += usize::from(person);
                counter.1 += 1;
            }
        }
        let inside = inside.0 as f64 / inside.1 as f64;
        let outside = outside.0 as f64 / outside.1 as f64;
        // measured: 0.999 of the figure is person, 0.003 of the wall
        assert!(inside > 0.95, "only {inside:.3} of the figure is person");
        assert!(outside < 0.02, "{outside:.3} of the wall is person");
    }

    #[test]
    fn the_same_colours_in_other_shapes_are_not_a_person() {
        let mut segmenter = Segmenter::new().expect("model");
        let image = frame(256, 144, 0, |x, y| match (x, y) {
            (20..120, 100..) => [45, 70, 130],
            (180..230, 20..60) => [215, 170, 140],
            _ => wall(x as f32 / 256.0),
        });
        let share = person_share(segmenter.segment(&image, 256, 144, 256 * RGBA));
        assert!(share < 0.005, "{share:.4} of a shirt-coloured and a skin-coloured block is person");
    }

    #[test]
    fn bgra_and_padded_rows_give_the_same_mask() {
        let mut segmenter = Segmenter::new().expect("model");
        let (width, height) = (640, 360);
        let rgba = figure_frame(width, height, 0);
        let expected = segmenter.segment(&rgba, width as u32, height as u32, width * RGBA).to_vec();

        let mut bgra = rgba.clone();
        bgra.as_chunks_mut::<RGBA>().0.iter_mut().for_each(|pixel| pixel.swap(0, 2));
        assert_eq!(segmenter.segment_bgra(&bgra, width as u32, height as u32, width * RGBA), &expected[..]);

        let padded = figure_frame(width, height, 40);
        assert_eq!(segmenter.segment(&padded, width as u32, height as u32, width * RGBA + 40), &expected[..]);
    }

    #[test]
    fn a_frame_twice_the_size_shrinks_to_the_same_mask() {
        let mut segmenter = Segmenter::new().expect("model");
        let small = figure_frame(256, 144, 0);
        let expected = segmenter.segment(&small, 256, 144, 256 * RGBA).to_vec();
        // every pixel doubled: the 2×2 box filter gives back the small frame
        let double = frame(512, 288, 0, |x, y| {
            let at = (y / 2) * 256 * RGBA + (x / 2) * RGBA;
            [small[at], small[at + 1], small[at + 2]]
        });
        let mask = segmenter.segment(&double, 512, 288, 512 * RGBA);
        let worst = mask.iter().zip(&expected).map(|(a, b)| a.abs_diff(*b)).max().unwrap_or(0);
        assert!(worst <= 1, "masks differ by up to {worst}");
    }

    #[test]
    fn buffers_are_reused_between_frames() {
        let mut segmenter = Segmenter::new().expect("model");
        let image = figure_frame(1280, 720, 0);
        let first = segmenter.segment(&image, 1280, 720, 1280 * RGBA).as_ptr();
        let input = segmenter.input.try_as_plain_ram().expect("plain").as_slice::<f32>().expect("f32").as_ptr();
        let columns = segmenter.shrink.columns.as_ptr();
        let second = segmenter.segment(&image, 1280, 720, 1280 * RGBA).as_ptr();
        assert_eq!(first, second, "mask reallocated");
        let again = segmenter.input.try_as_plain_ram().expect("plain").as_slice::<f32>().expect("f32").as_ptr();
        assert_eq!(input, again, "input tensor reallocated (tract kept a reference)");
        // another geometry rebuilds the tables in place
        segmenter.segment(&image, 640, 360, 1280 * RGBA);
        assert_eq!(columns, segmenter.shrink.columns.as_ptr(), "shrink tables reallocated");
    }

    #[test]
    fn our_part_of_a_frame_does_not_allocate() {
        let mut segmenter = Segmenter::new().expect("model");
        let image = figure_frame(1280, 720, 0);
        segmenter.segment(&image, 1280, 720, 1280 * RGBA);
        // what segment() does around tract's run: the tables (same geometry), the shrink, the mask
        let ours = allocation_counter::measure(|| {
            segmenter.shrink.prepare(1280, 720, 1280 * RGBA, 256, 144);
            segmenter.fill_input::<0, 2>(&image).expect("input");
        });
        assert_eq!(ours.count_total, 0, "{ours:?}");
        // the whole call: whatever tract allocates for the network's intermediate tensors, all given back
        let call = allocation_counter::measure(|| {
            segmenter.segment(&image, 1280, 720, 1280 * RGBA);
        });
        assert_eq!(call.count_current, 0, "{call:?}");
    }

    #[cfg(feature = "threads")]
    #[test]
    fn two_threads_give_the_same_mask() {
        let image = figure_frame(1280, 720, 0);
        let one = Segmenter::new().expect("model").segment(&image, 1280, 720, 1280 * RGBA).to_vec();
        let mut two = Segmenter::with_threads(2).expect("model");
        let worst = two.segment(&image, 1280, 720, 1280 * RGBA).iter().zip(&one).map(|(a, b)| a.abs_diff(*b)).max();
        assert!(worst.unwrap_or(0) <= 1, "masks differ by up to {worst:?}");
    }

    #[test]
    fn the_segmenter_can_move_to_another_thread() {
        fn is_send<T: Send>() {}
        is_send::<Segmenter>();
    }

    #[test]
    #[should_panic(expected = "bytes for a")]
    fn a_short_buffer_is_refused() {
        let mut segmenter = Segmenter::new().expect("model");
        segmenter.segment(&[0; 100], 256, 144, 256 * RGBA);
    }

    #[test]
    #[should_panic(expected = "shorter than a row")]
    fn a_short_stride_is_refused() {
        let mut segmenter = Segmenter::new().expect("model");
        segmenter.segment(&[0; 256 * 144 * RGBA], 256, 144, 256);
    }

    #[test]
    fn the_shrink_taps_cover_each_footprint() {
        // same size: each pixel itself
        assert_eq!(Taps::new(7, 256, 256, 1).offsets[..1], [7]);
        // 2:1: both source pixels
        let taps = Taps::new(3, 256, 512, 1);
        assert_eq!(taps.offsets[..taps.count], [6, 7]);
        // 5:1: four of the five, inside the footprint
        let taps = Taps::new(10, 256, 1280, 4);
        assert_eq!(taps.count, MAX_TAPS);
        assert!(taps.offsets[..taps.count].iter().all(|&o| (50 * 4..55 * 4).contains(&o)), "{taps:?}");
        // enlarging: the nearest pixel, never past the edge
        assert_eq!(Taps::new(255, 256, 100, 1).offsets[..1], [99]);
    }
}
