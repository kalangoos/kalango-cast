//! A stretch of a recording read back, as fast as it decodes: its pictures, each scaled (and, for another shape, cropped or
//! with bars) to the size asked, and its sounds. For cutting clips out of a finished recording; nothing is played.
//!
//! The file is opened once and read by its descriptor, like a scene's media file ([`crate::media`]), and only media in it
//! is followed.

use std::os::fd::AsRawFd;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Mutex;
use std::time::{Duration, Instant};

use gstreamer as gst;
use gstreamer::prelude::*;
use gstreamer_app as gst_app;

use crate::audio::{CHANNELS, RATE};
use crate::media;
use crate::CaptureError;

/// How a picture of another shape goes into the one asked.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Fit {
    /// Its middle fills it; what does not fit is left out.
    Crop,
    /// All of it, with black bars.
    Bars,
}

/// Why reading stopped.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Stopped {
    /// It was asked to.
    Cancelled,
    Failed(String),
}

impl From<CaptureError> for Stopped {
    fn from(e: CaptureError) -> Self {
        Stopped::Failed(e.0)
    }
}

/// How long the file may go without giving anything before it is given up.
const STUCK: Duration = Duration::from_secs(30);

fn err(e: impl std::fmt::Display) -> CaptureError {
    CaptureError(cast_core::trf("The recording could not be read: {why}", &[("why", e.to_string())]))
}

fn element(name: &str) -> Result<gst::Element, CaptureError> {
    gst::ElementFactory::make(name).build().map_err(err)
}

/// A pipeline that reads a file, stopped when dropped.
struct Reading {
    pipeline: gst::Pipeline,
    /// What could not be made of what the file holds, if something could not.
    wrong: Wrong,
    _file: std::fs::File,
}

impl Drop for Reading {
    fn drop(&mut self) {
        let _ = self.pipeline.set_state(gst::State::Null);
    }
}

type Wrong = std::sync::Arc<Mutex<Option<String>>>;

/// Opens `path`, with what its decoder finds handed to `found` (a pad of it and whether it is a picture's).
fn open(
    path: &Path,
    found: impl Fn(&gst::Pipeline, &gst::Pad, bool) -> Result<(), CaptureError> + Send + Sync + 'static,
) -> Result<Reading, CaptureError> {
    gst::init().map_err(err)?;
    let file = media::open(path)?;
    let pipeline = gst::Pipeline::new();
    let location = format!("/proc/self/fd/{}", file.as_raw_fd());
    let src = gst::ElementFactory::make("filesrc").property("location", location).build().map_err(err)?;
    let decode = element("decodebin")?;
    pipeline.add_many([&src, &decode]).map_err(err)?;
    src.link(&decode).map_err(err)?;
    decode.connect("autoplug-continue", false, |v| {
        let kind = v.get(2).and_then(|c| c.get::<gst::Caps>().ok()).and_then(|c| c.structure(0).map(|s| s.name().to_string()));
        Some(kind.is_some_and(|k| media::is_media(&k)).to_value())
    });
    let weak = pipeline.downgrade();
    let wrong = Wrong::default();
    let w2 = wrong.clone();
    decode.connect_pad_added(move |_, pad| {
        let Some(pipeline) = weak.upgrade() else { return };
        let caps = pad.current_caps().unwrap_or_else(|| pad.query_caps(None));
        let made = match caps.structure(0).map(|s| s.name().as_str()) {
            Some("video/x-raw") => found(&pipeline, pad, true),
            Some("audio/x-raw") => found(&pipeline, pad, false),
            _ => Ok(()),
        };
        if let Err(e) = made {
            lock(&w2).get_or_insert(e.0);
        }
    });
    Ok(Reading { pipeline, wrong, _file: file })
}

/// Puts `els` in the pipeline, linked one to the next and running with it, after `pad`.
fn attach(pipeline: &gst::Pipeline, pad: &gst::Pad, els: &[&gst::Element]) -> Result<(), CaptureError> {
    pipeline.add_many(els).map_err(err)?;
    gst::Element::link_many(els).map_err(err)?;
    for e in els {
        e.sync_state_with_parent().map_err(err)?;
    }
    let sink = els[0].static_pad("sink").ok_or_else(|| err("pad"))?;
    pad.link(&sink).map(|_| ()).map_err(err)
}

/// What is left out at each side (left and right, top and bottom; even) of a `whole` picture for its middle to have the
/// shape of `size`.
fn margins(whole: (u32, u32), size: (u32, u32)) -> (u32, u32) {
    let (w, h) = (u64::from(whole.0), u64::from(whole.1));
    let (sw, sh) = (u64::from(size.0.max(1)), u64::from(size.1.max(1)));
    let half = |total: u64, kept: u64| ((total.saturating_sub(kept) / 2) & !1) as u32;
    if w * sh > h * sw {
        (half(w, h * sw / sh), 0)
    } else {
        (0, half(h, w * sh / sw))
    }
}

/// Where a point of a `whole` picture lands in the `size` one it is read as with `fit` ([`read_pictures`]): x and y are
/// `(x * k.0 + k.2, y * k.1 + k.3)` for the `k` given.
pub fn placed(whole: (u32, u32), size: (u32, u32), fit: Fit) -> (f64, f64, f64, f64) {
    let (w, h) = (f64::from(whole.0.max(1)), f64::from(whole.1.max(1)));
    let (sw, sh) = (f64::from(size.0), f64::from(size.1));
    match fit {
        Fit::Crop => {
            let (left, top) = margins(whole, size);
            let (kx, ky) = (sw / (w - 2.0 * f64::from(left)).max(1.0), sh / (h - 2.0 * f64::from(top)).max(1.0));
            (kx, ky, -f64::from(left) * kx, -f64::from(top) * ky)
        }
        Fit::Bars => {
            // (scaled whole, its proportions kept, and centred: the bars share what is left)
            let k = (sw / w).min(sh / h);
            let (nw, nh) = ((w * k).round(), (h * k).round());
            (nw / w, nh / h, ((sw - nw) / 2.0).floor(), ((sh - nh) / 2.0).floor())
        }
    }
}

/// What is not read of the file: decoded, and let go.
fn nowhere(pipeline: &gst::Pipeline, pad: &gst::Pad) -> Result<(), CaptureError> {
    let sink = gst::ElementFactory::make("fakesink").property("sync", false).property("async", false).build().map_err(err)?;
    attach(pipeline, pad, &[&sink])
}

impl Reading {
    /// What went wrong, if something did.
    fn failed(&self) -> Option<String> {
        if let Some(e) = lock(&self.wrong).take() {
            return Some(e);
        }
        let msg = self.pipeline.bus()?.pop_filtered(&[gst::MessageType::Error])?;
        match msg.view() {
            gst::MessageView::Error(e) => Some(e.error().to_string()),
            _ => None,
        }
    }

    /// Ready, then moved to the stretch from `from` to `to` (the exact moment, not the keyframe before it), then running.
    fn go(&self, from: Duration, to: Duration, cancel: &AtomicBool) -> Result<(), Stopped> {
        let why = |e: String| Stopped::Failed(err(self.failed().unwrap_or(e)).0);
        self.pipeline.set_state(gst::State::Paused).map_err(|e| why(e.to_string()))?;
        let end = Instant::now() + STUCK;
        while self.pipeline.state(gst::ClockTime::from_mseconds(100)).0.map_err(|e| why(e.to_string()))? == gst::StateChangeSuccess::Async {
            if cancel.load(Ordering::Acquire) {
                return Err(Stopped::Cancelled);
            }
            if Instant::now() >= end {
                return Err(why(cast_core::tr("it showed nothing in time").into()));
            }
        }
        let at = |d: Duration| gst::ClockTime::from_nseconds(d.as_nanos() as u64);
        self.pipeline
            .seek(1.0, gst::SeekFlags::FLUSH | gst::SeekFlags::ACCURATE, gst::SeekType::Set, at(from), gst::SeekType::Set, at(to))
            .map_err(|e| why(e.to_string()))?;
        self.pipeline.set_state(gst::State::Playing).map(|_| ()).map_err(|e| why(e.to_string()))
    }
}

/// The moment of a sample in its stretch (its stream time, less `from`), ns.
fn moment(sample: &gst::Sample, from: Duration) -> Option<u64> {
    let t = sample.segment()?.downcast_ref::<gst::ClockTime>()?.to_stream_time(sample.buffer()?.pts()?)?;
    Some(t.nseconds().saturating_sub(from.as_nanos() as u64))
}

fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// Reads the pictures of `path` from `from` to `to`, each as `size` BGRx pixels with its moment in the stretch (ns), in
/// order; `on` may stop it with an error. How many there were.
pub fn read_pictures(
    path: &Path,
    (from, to): (Duration, Duration),
    size: (u32, u32),
    fit: Fit,
    cancel: &AtomicBool,
    mut on: impl FnMut(u64, &mut [u8]) -> Result<(), String>,
) -> Result<u64, Stopped> {
    let (w, h) = size;
    gst::init().map_err(err)?;
    let caps = gst::Caps::builder("video/x-raw")
        .field("format", "BGRx")
        .field("width", w as i32)
        .field("height", h as i32)
        .field("pixel-aspect-ratio", gst::Fraction::new(1, 1))
        .build();
    // a few pictures wait here: the decoder goes on while one is encoded, and never far ahead
    let sink = gst_app::AppSink::builder().caps(&caps).sync(false).max_buffers(4).drop(false).build();
    let reading = {
        let (sink, taken) = (sink.clone(), AtomicBool::new(false));
        open(path, move |pipeline, pad, video| {
            // (the first picture: a file of ours has one; the sounds go nowhere)
            if !video || taken.swap(true, Ordering::AcqRel) {
                return nowhere(pipeline, pad);
            }
            let queue = element("queue")?;
            let scale = element("videoscale")?;
            scale.set_property("add-borders", fit == Fit::Bars);
            let convert = element("videoconvert")?;
            for e in [&scale, &convert] {
                if e.has_property("n-threads", None) {
                    e.set_property("n-threads", 4u32);
                }
            }
            let out: &gst::Element = sink.upcast_ref();
            match fit {
                Fit::Crop => {
                    let caps = pad.current_caps().unwrap_or_else(|| pad.query_caps(None));
                    let side = |k: &str| caps.structure(0).and_then(|s| s.get::<i32>(k).ok()).filter(|v| *v > 0).ok_or_else(|| err("size"));
                    let (left, top) = margins((side("width")? as u32, side("height")? as u32), size);
                    let crop = element("videocrop")?;
                    for (k, v) in [("left", left), ("right", left), ("top", top), ("bottom", top)] {
                        crop.set_property(k, v as i32);
                    }
                    attach(pipeline, pad, &[&queue, &crop, &scale, &convert, out])
                }
                Fit::Bars => attach(pipeline, pad, &[&queue, &scale, &convert, out]),
            }
        })?
    };
    reading.go(from, to, cancel)?;
    let bytes = w as usize * h as usize * 4;
    let (mut count, mut picture, mut last) = (0u64, vec![0u8; bytes], Instant::now());
    loop {
        if cancel.load(Ordering::Acquire) {
            return Err(Stopped::Cancelled);
        }
        if let Some(e) = reading.failed() {
            return Err(Stopped::Failed(err(e).0));
        }
        let Some(sample) = sink.try_pull_sample(gst::ClockTime::from_mseconds(100)) else {
            if sink.is_eos() {
                return Ok(count);
            }
            if last.elapsed() > STUCK {
                return Err(Stopped::Failed(err(cast_core::tr("it showed nothing in time")).0));
            }
            continue;
        };
        last = Instant::now();
        let Some(at) = moment(&sample, from) else { continue };
        let map = sample.buffer().and_then(|b| b.map_readable().ok()).ok_or_else(|| Stopped::Failed(err("buffer").0))?;
        // (BGRx rows are whole: 4 bytes a pixel leave no gap between them)
        let Some(px) = map.get(..bytes) else { return Err(Stopped::Failed(err("buffer").0)) };
        picture.copy_from_slice(px);
        on(at, &mut picture).map_err(Stopped::Failed)?;
        count += 1;
    }
}

/// A sound track's sink, and its stream's id.
type SoundSink = (gst_app::AppSink, Option<String>);

/// Reads the sound of `path` from `from` to `to`: 48 kHz stereo, interleaved, as long as the stretch (silence where there
/// is none); empty when the file has no sound. Never louder than full. With `track` (a track's id: a recording's mix,
/// which has every sound in it), that track alone; without, or when no stream is that track, every sound track mixed.
pub fn read_sound(path: &Path, (from, to): (Duration, Duration), track: Option<u32>, cancel: &AtomicBool) -> Result<Vec<f32>, Stopped> {
    gst::init().map_err(err)?;
    let caps = gst::Caps::builder("audio/x-raw")
        .field("format", "F32LE")
        .field("layout", "interleaved")
        .field("rate", RATE as i32)
        .field("channels", CHANNELS as i32)
        .build();
    // each sound track's sink, and its stream's id (the demuxer's, ending in its track's: "…/002", "…/002:<uid>")
    let sinks: std::sync::Arc<Mutex<Vec<SoundSink>>> = Default::default();
    let reading = {
        let sinks = sinks.clone();
        open(path, move |pipeline, pad, video| {
            if video {
                return nowhere(pipeline, pad);
            }
            let sink = gst_app::AppSink::builder().caps(&caps).sync(false).build();
            attach(pipeline, pad, &[&element("queue")?, &element("audioconvert")?, &element("audioresample")?, sink.upcast_ref()])?;
            lock(&sinks).push((sink, pad.stream_id().map(|s| s.to_string())));
            Ok(())
        })?
    };
    reading.go(from, to, cancel)?;
    let sinks: Vec<SoundSink> = lock(&sinks).clone();
    if sinks.is_empty() {
        return Ok(Vec::new());
    }
    // what is summed: the track asked for, when a stream is it; every one otherwise (the others are read all the same,
    // so that nothing waits on them)
    let track_of = |id: &str| id.rsplit('/').next().and_then(|t| t.split(':').next()).and_then(|n| n.parse::<u32>().ok());
    let is = |id: &Option<String>| track.is_some() && id.as_deref().and_then(track_of) == track;
    let any = sinks.iter().any(|(_, id)| is(id));
    let sinks: Vec<(gst_app::AppSink, bool)> = sinks.into_iter().map(|(s, id)| (s, !any || is(&id))).collect();
    let frames = (to.saturating_sub(from).as_secs_f64() * f64::from(RATE)).round() as usize;
    let mut out = vec![0f32; frames * CHANNELS];
    let mut last = Instant::now();
    let mut open: Vec<&(gst_app::AppSink, bool)> = sinks.iter().collect();
    while !open.is_empty() {
        if cancel.load(Ordering::Acquire) {
            return Err(Stopped::Cancelled);
        }
        if let Some(e) = reading.failed() {
            return Err(Stopped::Failed(err(e).0));
        }
        open.retain(|(sink, summed)| match sink.try_pull_sample(gst::ClockTime::from_mseconds(20)) {
            Some(_) if !summed => {
                last = Instant::now();
                true
            }
            Some(sample) => {
                last = Instant::now();
                let at = moment(&sample, from).map(|ns| (ns as f64 * f64::from(RATE) / 1e9).round() as usize * CHANNELS);
                if let (Some(at), Some(map)) = (at, sample.buffer().and_then(|b| b.map_readable().ok())) {
                    for (k, s) in map.chunks_exact(4).enumerate() {
                        if let Some(o) = out.get_mut(at + k) {
                            *o += f32::from_le_bytes([s[0], s[1], s[2], s[3]]);
                        }
                    }
                }
                true
            }
            None => !sink.is_eos(),
        });
        if last.elapsed() > STUCK {
            return Err(Stopped::Failed(err(cast_core::tr("it showed nothing in time")).0));
        }
    }
    let peak = out.iter().fold(0f32, |m, s| m.max(s.abs()));
    if peak > 1.0 {
        out.iter_mut().for_each(|s| *s /= peak);
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A file with gst-launch: 6 s of a bright 16:9 picture and a 440 Hz tone. None where this machine cannot make it.
    fn made(name: &str) -> Option<std::path::PathBuf> {
        let d = cast_core::testing::path(&format!("cast-clip-{name}"));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        let p = d.join("a.mkv");
        let what = format!(
            "videotestsrc num-buffers=180 pattern=smpte ! video/x-raw,width=640,height=360,framerate=30/1 ! jpegenc ! queue ! m. \
             audiotestsrc num-buffers=300 samplesperbuffer=960 freq=440 volume=0.5 ! audio/x-raw,rate=48000,channels=2 ! opusenc ! queue ! m. \
             matroskamux name=m ! filesink location={}",
            p.display()
        );
        let ok = std::process::Command::new("timeout")
            .args(["20", "gst-launch-1.0", "-q"])
            .args(what.split_whitespace())
            .stderr(std::process::Stdio::null())
            .status()
            .is_ok_and(|s| s.success());
        if !ok {
            eprintln!("skipped: this machine cannot make the test's file");
        }
        ok.then_some(p)
    }

    const S: fn(f64) -> Duration = Duration::from_secs_f64;

    #[test]
    fn the_middle_is_what_is_kept() {
        assert_eq!(margins((1920, 1080), (1080, 1920)), (656, 0), "608 wide is left");
        assert_eq!(margins((1080, 1920), (1080, 1920)), (0, 0));
        assert_eq!(margins((1080, 2400), (1080, 1920)), (0, 240));
        assert_eq!(margins((1080, 1080), (1080, 1920)), (236, 0));
        assert_eq!(margins((2, 2), (1080, 1920)), (0, 0));
    }

    #[test]
    fn a_stretch_is_read_at_its_own_moments_in_the_shape_asked() {
        let Some(p) = made("pictures") else { return };
        for fit in [Fit::Crop, Fit::Bars] {
            let (mut times, mut top) = (Vec::new(), 0u8);
            let n = read_pictures(&p, (S(2.0), S(4.0)), (90, 160), fit, &AtomicBool::new(false), |at, px| {
                assert_eq!(px.len(), 90 * 160 * 4);
                times.push(at);
                // (its first 50 rows: above a 90 × 50 picture between bars)
                top = top.max(px[..90 * 50 * 4].chunks(4).flat_map(|p| &p[..3]).copied().max().unwrap());
                Ok(())
            })
            .unwrap();
            assert!((58..=61).contains(&n), "2 s at 30: {n} ({fit:?})");
            assert!(times[0] < 34_000_000 && times.windows(2).all(|w| w[0] < w[1]), "{times:?}");
            assert!(*times.last().unwrap() < 2_000_000_000, "{times:?}");
            assert_eq!(top > 100, fit == Fit::Crop, "filled, or black above ({fit:?}): {top}");
        }
        // stopped by whoever takes them, and by the person
        let r = read_pictures(&p, (S(0.0), S(4.0)), (90, 160), Fit::Crop, &AtomicBool::new(false), |_, _| Err("full".into()));
        assert_eq!(r, Err(Stopped::Failed("full".into())));
        let r = read_pictures(&p, (S(0.0), S(4.0)), (90, 160), Fit::Crop, &AtomicBool::new(true), |_, _| Ok(()));
        assert_eq!(r, Err(Stopped::Cancelled));
        assert!(matches!(
            read_pictures(Path::new("/nowhere.mp4"), (S(0.0), S(1.0)), (90, 160), Fit::Crop, &AtomicBool::new(false), |_, _| Ok(())),
            Err(Stopped::Failed(_))
        ));
    }

    #[test]
    fn the_sound_of_a_stretch_is_as_long_as_it() {
        let Some(p) = made("sound") else { return };
        let s = read_sound(&p, (S(1.0), S(3.5)), None, &AtomicBool::new(false)).unwrap();
        assert_eq!(s.len(), 2 * 120_000);
        let loud = |from: usize| (s[from..from + 9600].iter().map(|x| x * x).sum::<f32>() / 9600.0).sqrt();
        for k in [0, 100_000, 220_000] {
            assert!(loud(k) > 0.2, "a tone all along ({k}): {}", loud(k));
        }
        // past its end: silence
        let s = read_sound(&p, (S(5.0), S(8.0)), None, &AtomicBool::new(false)).unwrap();
        assert_eq!(s.len(), 2 * 144_000);
        assert!(s[2 * 96_000..].iter().all(|x| *x == 0.0));
    }

    /// A file of two sound tracks (440 Hz and 880 Hz): one asked for is read alone; none asked for, or one that is not
    /// there, both mixed.
    #[test]
    fn one_sound_track_is_read_alone() {
        let d = cast_core::testing::path("cast-clip-tracks");
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        let p = d.join("a.mkv");
        let tone = |f: u32| {
            format!(
                "audiotestsrc num-buffers=150 samplesperbuffer=960 freq={f} volume=0.4 ! audio/x-raw,rate=48000,channels=2 ! opusenc ! queue ! m."
            )
        };
        let what = format!("{} {} matroskamux name=m ! filesink location={}", tone(440), tone(880), p.display());
        let made = std::process::Command::new("timeout").args(["20", "gst-launch-1.0", "-q"]).args(what.split_whitespace()).status();
        if !made.is_ok_and(|s| s.success()) {
            eprintln!("skipped: this machine cannot make the test's file");
            return;
        }
        // the zero crossings and the loudness (RMS) of a second of the middle, left channel
        let heard = |track: Option<u32>| {
            let s = read_sound(&p, (S(0.5), S(2.5)), track, &AtomicBool::new(false)).unwrap();
            let left: Vec<f32> = s.iter().step_by(2).skip(24_000).take(48_000).copied().collect();
            let crossings = left.windows(2).filter(|w| (w[0] < 0.0) != (w[1] < 0.0)).count() as i64;
            (crossings, (left.iter().map(|x| x * x).sum::<f32>() / left.len() as f32).sqrt())
        };
        // (which tone is track 1 is the muxer's choice); a tone of 0.4 alone: 0.28 RMS; both: 0.4
        let (first, second) = (heard(Some(1)), heard(Some(2)));
        let (low, high) = (first.0.min(second.0), first.0.max(second.0));
        assert!((low - 880).abs() < 20 && (high - 1760).abs() < 20, "each tone alone: {first:?}, {second:?}");
        assert!([first.1, second.1].iter().all(|r| (r - 0.283).abs() < 0.03), "alone: {first:?}, {second:?}");
        let (both, unknown) = (heard(None), heard(Some(9)));
        assert!((both.1 - 0.4).abs() < 0.04 && (unknown.1 - both.1).abs() < 1e-6, "both: {both:?}, {unknown:?}");
    }
}
