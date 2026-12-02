//! The background blur's person masks. A source that a layer on the air blurs gets a worker thread of its own that
//! runs the person segmentation (`cast-segment`, on the CPU) off the compositor's thread: its capture thread shrinks
//! a frame on the GPU and reads it back without waiting, only while the worker wants one (from shortly before its
//! next turn: the newest frame wins, nothing queues), and the worker paces itself (at most [`MAX_RATE`] masks a
//! second, less when several sources are blurred). Each mask is smoothed over time (a moving average, so the edge does not flicker) and kept for the
//! compositor, which uploads it as a small texture only when it changed. Until the first mask, the whole layer is
//! blurred (nothing of the background shows sharp while the model loads).
//!
//! The worker allocates nothing of its own per mask (its buffers are made once); the segmentation's network does
//! (`tract` makes its intermediate tensors on each run: docs/MODELO-SEGMENTACAO.md).

use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use cast_core::tr;

/// The frame the segmentation reads: the model's own size (it then uses it as it is), RGBA.
pub const SAMPLE_W: u32 = 256;
pub const SAMPLE_H: u32 = 144;
const SAMPLE_BYTES: usize = SAMPLE_W as usize * SAMPLE_H as usize * 4;
const MASK_LEN: usize = SAMPLE_W as usize * SAMPLE_H as usize;

/// The most masks a second for one source.
pub const MAX_RATE: f64 = 30.0;
/// The fewest masks a second a source is held to when many are blurred.
pub const MIN_RATE: f64 = 15.0;
/// Masks a second for all the blurred sources together, between those two per source (two sources: 30 each; eight:
/// 15 each).
const RATE_BUDGET: f64 = 60.0;
/// How fast the smoothed mask follows a new one: its time constant (a mask 60 ms later counts for 1 − e^-1 ≈ 63 %).
const SMOOTHING_S: f64 = 0.06;
/// The worker wants frames from this long before its turn (a little over a frame of a 30 frames a second source), so
/// one is ready when its turn comes; a frame read back before that is stale and dropped.
const LEAD: Duration = Duration::from_millis(40);

/// The pace of each of `n` blurred sources, masks a second.
pub fn rate(n: usize) -> f64 {
    (RATE_BUDGET / n.max(1) as f64).clamp(MIN_RATE, MAX_RATE)
}

/// How much of a new mask goes into the smoothed one, `dt_s` after the one before (the first one is taken whole).
pub fn smoothing(dt_s: Option<f64>) -> f32 {
    match dt_s {
        Some(dt) if dt > 0.0 => (1.0 - (-dt / SMOOTHING_S).exp()) as f32,
        Some(_) => 0.0,
        None => 1.0,
    }
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

/// What the capture hands the worker: the newest shrunk frame (and when it came), while the worker has not taken it.
struct Input {
    pixels: Vec<u8>,
    fresh: bool,
    at: Instant,
    stop: bool,
}

/// The newest smoothed mask ([`SAMPLE_W`] × [`SAMPLE_H`], 0 background … 255 person) and a count that changes with it.
pub struct Mask {
    pub pixels: Vec<u8>,
    /// Unique to this mask among all the workers' (0: none yet; the pixels are all background).
    pub generation: u64,
}

/// Every mask of every worker gets a generation of its own, so a compositor never takes a new worker's mask for the
/// one it uploaded from an old worker.
static GENERATIONS: AtomicU64 = AtomicU64::new(1);

/// One source's segmentation, shared by its capture thread (frames in), its worker and the compositor (mask out).
pub struct Segmentation {
    input: Mutex<Input>,
    wake: Condvar,
    /// The worker waits for a frame now (the capture shrinks and reads one back only then).
    wanted: AtomicBool,
    mask: Mutex<Mask>,
    /// Masks made, the time all of them took (µs), and the latest one's (µs).
    made: AtomicU64,
    total_us: AtomicU64,
    last_us: AtomicU64,
    /// Masks made since the worker was last taken up again (its rate is counted over that stretch only: a pause while
    /// its source was off the air is no slower pace), and when the first and the latest of them were made (µs after
    /// `started`).
    rate_made: AtomicU64,
    first_at_us: AtomicU64,
    latest_at_us: AtomicU64,
    started: Instant,
    /// Its capture feeds it now: then it counts in `running`, the workers that share the pace.
    fed: AtomicBool,
    running: Arc<AtomicUsize>,
}

impl Segmentation {
    fn new(running: Arc<AtomicUsize>) -> Segmentation {
        Segmentation {
            input: Mutex::new(Input { pixels: vec![0; SAMPLE_BYTES], fresh: false, at: Instant::now(), stop: false }),
            wake: Condvar::new(),
            wanted: AtomicBool::new(false),
            mask: Mutex::new(Mask { pixels: vec![0; MASK_LEN], generation: 0 }),
            made: AtomicU64::new(0),
            total_us: AtomicU64::new(0),
            last_us: AtomicU64::new(0),
            rate_made: AtomicU64::new(0),
            first_at_us: AtomicU64::new(0),
            latest_at_us: AtomicU64::new(0),
            started: Instant::now(),
            fed: AtomicBool::new(false),
            running,
        }
    }

    /// Its capture feeds it (again): it counts in the pace, and its rate is counted afresh from now. Once however often
    /// it is said.
    pub fn feed_on(&self) {
        if self.fed.compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire).is_ok() {
            self.running.fetch_add(1, Ordering::AcqRel);
            self.rate_made.store(0, Ordering::Relaxed);
        }
    }

    /// Nothing feeds it any more (its source is off the air, or it stops): out of the pace's count at once (any thread
    /// may say it: the compositor does when a transition takes its scene off the air). Once however often it is said.
    pub fn feed_off(&self) {
        if self.fed.compare_exchange(true, false, Ordering::AcqRel, Ordering::Acquire).is_ok() {
            self.running.fetch_sub(1, Ordering::AcqRel);
        }
    }

    /// Whether its capture feeds it now.
    pub fn is_fed(&self) -> bool {
        self.fed.load(Ordering::Acquire)
    }

    /// Whether the worker waits for a frame now.
    pub fn wants_frame(&self) -> bool {
        self.wanted.load(Ordering::Acquire)
    }

    /// Hands the worker a frame: `fill` writes it ([`SAMPLE_W`] × [`SAMPLE_H`] RGBA, rows top to bottom) and says
    /// whether it did (a read back not done yet writes nothing). It takes the place of one the worker did not take yet.
    pub fn offer(&self, fill: impl FnOnce(&mut [u8]) -> bool) {
        let mut i = lock(&self.input);
        if i.stop || !fill(&mut i.pixels) {
            return;
        }
        i.fresh = true;
        i.at = Instant::now();
        drop(i);
        self.wake.notify_all();
    }

    /// The newest mask (held while it is read: the worker waits to write the next one).
    pub fn mask(&self) -> MutexGuard<'_, Mask> {
        lock(&self.mask)
    }

    /// Masks made so far, the mean time of one (ms) and the latest's (ms), and masks a second from the first to the
    /// latest since the worker was last taken up again.
    pub fn stats(&self) -> SegmentationStats {
        let made = self.made.load(Ordering::Relaxed);
        let span_us = self.latest_at_us.load(Ordering::Relaxed).saturating_sub(self.first_at_us.load(Ordering::Relaxed));
        let rate_made = self.rate_made.load(Ordering::Relaxed);
        SegmentationStats {
            masks: made,
            mask_ms: self.total_us.load(Ordering::Relaxed) as f64 / made.max(1) as f64 / 1e3,
            last_mask_ms: self.last_us.load(Ordering::Relaxed) as f64 / 1e3,
            masks_per_s: if span_us > 0 && rate_made > 1 { (rate_made - 1) as f64 / (span_us as f64 / 1e6) } else { 0.0 },
        }
    }

    fn stop(&self) {
        lock(&self.input).stop = true;
        self.wake.notify_all();
    }
}

/// How one source's segmentation goes.
#[derive(Clone, Copy, Debug, Default, PartialEq, serde::Serialize)]
pub struct SegmentationStats {
    pub masks: u64,
    pub mask_ms: f64,
    pub last_mask_ms: f64,
    pub masks_per_s: f64,
}

/// A source's segmentation worker: its thread runs until [`Worker::stop`] (or the worker is dropped). While its source
/// is off the air it is paused: fed nothing, it waits idle (its model stays loaded) and is out of the pace's count.
pub struct Worker {
    pub seg: Arc<Segmentation>,
    thread: Option<JoinHandle<()>>,
}

impl Worker {
    /// Starts a worker, fed from now; `running` counts the workers that share the pace ([`rate`]): the ones fed now.
    pub fn start(running: Arc<AtomicUsize>) -> Result<Worker, String> {
        let seg = Arc::new(Segmentation::new(running));
        let s = seg.clone();
        let thread = std::thread::Builder::new().name("cast-segment".into()).spawn(move || run(&s)).map_err(|e| e.to_string())?;
        seg.feed_on();
        Ok(Worker { seg, thread: Some(thread) })
    }

    /// Its source is off the air (nothing feeds it any more): out of the pace's count until [`Worker::resume`].
    pub fn pause(&mut self) {
        self.seg.feed_off();
    }

    /// Its source is on the air again: counted in the pace, its rate counted afresh from now.
    pub fn resume(&mut self) {
        self.seg.feed_on();
    }

    /// Tells the worker to stop (it ends after the mask it is making; [`Worker::join`] waits for it): out of the pace's
    /// count at once.
    pub fn stop(&mut self) {
        self.seg.stop();
        self.seg.feed_off();
    }

    /// Whether its thread is over (dropping it then waits for nothing).
    pub fn is_finished(&self) -> bool {
        self.thread.as_ref().is_none_or(|t| t.is_finished())
    }

    /// Stops the worker and waits for its thread.
    pub fn join(mut self) {
        self.finish();
    }

    fn finish(&mut self) {
        self.stop();
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

impl Drop for Worker {
    fn drop(&mut self) {
        self.finish();
    }
}

/// Waits on `seg`'s input until `until` (or until it stops).
fn sleep_until<'a>(seg: &'a Segmentation, mut i: MutexGuard<'a, Input>, until: Instant) -> MutexGuard<'a, Input> {
    while !i.stop {
        let now = Instant::now();
        if now >= until {
            break;
        }
        i = seg.wake.wait_timeout(i, until - now).unwrap_or_else(|e| e.into_inner()).0;
    }
    i
}

/// The worker's loop: wait for its turn, take the newest frame, segment it, smooth the mask in, publish it.
fn run(seg: &Segmentation) {
    let mut segmenter = match cast_segment::Segmenter::new() {
        Ok(s) => s,
        Err(e) => {
            // the layer stays blurred whole: nothing of the background shows because the person cannot be found
            eprintln!("{}: {e}", tr("The background blur cannot find the person"));
            return;
        }
    };
    if segmenter.mask_size() != (SAMPLE_W, SAMPLE_H) {
        eprintln!("{}: {:?}", tr("The background blur cannot find the person"), segmenter.mask_size());
        return;
    }
    let mut frame = vec![0u8; SAMPLE_BYTES];
    let mut smooth = vec![0f32; MASK_LEN];
    // when the segmentation of the last frame began
    let mut last: Option<Instant> = None;
    loop {
        {
            let mut i = lock(&seg.input);
            // the pace: a turn one interval after the last one began; frames are wanted from shortly before it
            let turn = last.map(|t| t + Duration::from_secs_f64(1.0 / rate(seg.running.load(Ordering::Acquire))));
            if let Some(turn) = turn {
                i = sleep_until(seg, i, turn.checked_sub(LEAD).unwrap_or(turn));
            }
            seg.wanted.store(true, Ordering::Release);
            if let Some(turn) = turn {
                i = sleep_until(seg, i, turn);
            }
            // the newest frame, unless it is stale (read back long before the turn): then the next one
            while !(i.fresh && i.at.elapsed() <= LEAD) && !i.stop {
                i = seg.wake.wait(i).unwrap_or_else(|e| e.into_inner());
            }
            seg.wanted.store(false, Ordering::Release);
            if i.stop {
                return;
            }
            std::mem::swap(&mut i.pixels, &mut frame);
            i.fresh = false;
        }
        let began = Instant::now();
        let mask = segmenter.segment(&frame, SAMPLE_W, SAMPLE_H, SAMPLE_W as usize * 4);
        let k = smoothing(last.map(|t| began.duration_since(t).as_secs_f64()));
        for (s, &m) in smooth.iter_mut().zip(mask) {
            *s += k * (f32::from(m) - *s);
        }
        {
            let mut out = lock(&seg.mask);
            for (o, s) in out.pixels.iter_mut().zip(&smooth) {
                *o = (*s + 0.5) as u8;
            }
            out.generation = GENERATIONS.fetch_add(1, Ordering::Relaxed);
        }
        let us = began.elapsed().as_micros() as u64;
        let at = seg.started.elapsed().as_micros() as u64;
        seg.made.fetch_add(1, Ordering::Relaxed);
        if seg.rate_made.fetch_add(1, Ordering::Relaxed) == 0 {
            seg.first_at_us.store(at, Ordering::Relaxed);
        }
        seg.latest_at_us.store(at, Ordering::Relaxed);
        seg.total_us.fetch_add(us, Ordering::Relaxed);
        seg.last_us.store(us, Ordering::Relaxed);
        last = Some(began);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_pace_shares_a_budget_between_sources() {
        assert_eq!(rate(0), MAX_RATE);
        assert_eq!(rate(1), MAX_RATE);
        assert_eq!(rate(2), 30.0);
        assert_eq!(rate(3), 20.0);
        assert_eq!(rate(8), MIN_RATE, "never below 15 a second");
    }

    #[test]
    fn a_mask_is_smoothed_by_how_long_after_the_last_it_came() {
        assert_eq!(smoothing(None), 1.0, "the first is taken whole");
        let at30 = smoothing(Some(1.0 / 30.0));
        let at15 = smoothing(Some(1.0 / 15.0));
        assert!((0.35..0.5).contains(&at30) && at15 > at30 && at15 < 1.0, "{at30} {at15}");
        assert!(smoothing(Some(5.0)) > 0.999, "long after: the new one almost whole");
        assert_eq!(smoothing(Some(0.0)), 0.0);
    }

    /// The worker, the real model, a frame handed over as the capture does: a mask comes out (a uniform frame has no
    /// person: all of it background), the worker asks for frames at its pace, and it stops when told.
    #[test]
    fn a_worker_makes_masks_from_the_frames_it_is_handed() {
        let running = Arc::new(AtomicUsize::new(0));
        let w = Worker::start(running.clone()).unwrap();
        assert_eq!(running.load(Ordering::Acquire), 1);
        let t = Instant::now();
        let mut handed = 0;
        while w.seg.stats().masks < 3 {
            assert!(t.elapsed() < Duration::from_secs(30), "no mask came");
            if w.seg.wants_frame() {
                w.seg.offer(|px| {
                    px.fill(128);
                    true
                });
                handed += 1;
            }
            std::thread::sleep(Duration::from_millis(2));
        }
        let m = w.seg.mask();
        assert!(m.generation > 0);
        assert!(m.pixels.iter().all(|&p| p < 64), "a grey frame has no person");
        drop(m);
        let st = w.seg.stats();
        assert!(handed >= 3 && st.mask_ms > 0.0 && st.mask_ms < 200.0, "{st:?}");
        // a frame offered that is not ready yet changes nothing
        w.seg.offer(|_| false);
        w.join();
        assert_eq!(running.load(Ordering::Acquire), 0);
    }

    /// The pace is shared by the workers fed now only: a paused one (its source off the air) or one told to stop is
    /// out of the count at once, not when its thread is joined (the critic saw 25 → 19 → 15 masks a second after
    /// round trips: stopped workers still counted); one taken up again counts again, and its rate starts afresh.
    #[test]
    fn the_pace_counts_only_the_workers_fed_now() {
        let running = Arc::new(AtomicUsize::new(0));
        let n = || running.load(Ordering::Acquire);
        let mut a = Worker::start(running.clone()).unwrap();
        let mut b = Worker::start(running.clone()).unwrap();
        assert_eq!(n(), 2);
        a.pause();
        a.pause();
        assert_eq!(n(), 1, "paused once, counted out once");
        a.resume();
        a.resume();
        assert_eq!(n(), 2);
        b.stop();
        assert_eq!(n(), 1, "told to stop: out of the count before it is joined");
        let t = Instant::now();
        while !b.is_finished() {
            assert!(t.elapsed() < Duration::from_secs(30), "the worker did not end");
            std::thread::sleep(Duration::from_millis(5));
        }
        b.join();
        assert_eq!(n(), 1);
        drop(a);
        assert_eq!(n(), 0, "dropped: stopped and counted out");
    }
}
