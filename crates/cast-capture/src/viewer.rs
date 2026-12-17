//! A recording watched by a person (the "After recording" page): played, paused and sought, its pictures made as large
//! as a window needs and no larger, its sounds (a recording has one track for each) heard together on the default
//! output.
//!
//! All of GStreamer is on a thread of its own: its start (which may have to look at every plugin again: seconds), the
//! file's opening, its decoders, a seek. Who watches asks and is told ([`Ask`], [`Said`]) and never waits; a file closed
//! is let go at once, whatever that thread is in the middle of.
//!
//! As in [`crate::media`], only what is in the file is read: a playlist is not a media file.

use std::os::fd::AsRawFd;
use std::path::Path;
use std::sync::mpsc::{channel, Receiver, RecvTimeoutError, Sender};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use gstreamer as gst;
use gstreamer::prelude::*;
use gstreamer_app as gst_app;

use crate::media::{branch, element, is_media, open};
use crate::CaptureError;

/// The largest picture handed out (a 4K recording is decoded whole and shown in a part of a window).
const MAX_SIZE: (i32, i32) = (1280, 720);

/// How often the moment being watched is told while it plays.
const TELL_EVERY: Duration = Duration::from_millis(100);

/// What is asked of a file being watched.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Ask {
    Play,
    Pause,
    /// To this moment (asked many times while one is under way, only the last is gone to).
    Seek(Duration),
    Sound {
        muted: bool,
        volume: f64,
    },
}

/// What is told of it.
#[derive(Clone, Debug, PartialEq)]
pub enum Said {
    /// Its first picture (or sound) is there: what it has, and how long it is.
    Ready { audio: bool, video: bool, duration: Duration },
    /// A picture waits ([`Viewer::picture`]).
    Picture,
    /// The moment it is at.
    At(Duration),
    /// The seek is done.
    Sought,
    /// It played to its end.
    Ended,
    /// It cannot be watched (any more), and why.
    Failed(String),
}

/// A picture: BGRX rows with no gap between them. The bytes are the decoder's own (never copied).
pub struct Picture {
    pub width: u32,
    pub height: u32,
    data: gst::MappedBuffer<gst::buffer::Readable>,
}

impl AsRef<[u8]> for Picture {
    fn as_ref(&self) -> &[u8] {
        self.data.as_slice()
    }
}

/// What the viewer's thread waits for.
enum Event {
    Ask(Ask),
    /// The pipeline is where it was asked to be (its first picture, a seek).
    There,
    End,
    Error(String),
    Close,
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|p| p.into_inner())
}

type Slot = Arc<Mutex<Option<Picture>>>;
type Teller = Arc<dyn Fn(Said) + Send + Sync>;

/// A file being watched; let go when dropped.
pub struct Viewer {
    events: Sender<Event>,
    picture: Slot,
}

impl Viewer {
    /// Opens `path`, paused at its start. `said` is called on other threads: it must not wait.
    pub fn open(path: &Path, said: impl Fn(Said) + Send + Sync + 'static) -> Viewer {
        let (events, rx) = channel();
        let picture = Slot::default();
        let (path, tx, slot, said): (_, _, _, Teller) = (path.to_path_buf(), events.clone(), picture.clone(), Arc::new(said));
        let teller = said.clone();
        let spawned = std::thread::Builder::new().name("cast-viewer".into()).spawn(move || {
            if let Err(why) = watch(&path, &tx, &rx, slot, &teller) {
                teller(Said::Failed(why));
            }
        });
        if let Err(e) = spawned {
            said(Said::Failed(e.to_string()));
        }
        Viewer { events, picture }
    }

    pub fn ask(&self, ask: Ask) {
        let _ = self.events.send(Event::Ask(ask));
    }

    /// The newest picture, when it was not taken yet.
    pub fn picture(&self) -> Option<Picture> {
        lock(&self.picture).take()
    }
}

impl Drop for Viewer {
    fn drop(&mut self) {
        let _ = self.events.send(Event::Close);
    }
}

/// The thread: from the file's opening to its end (a [`Viewer`] dropped, or a failure).
fn watch(path: &Path, tx: &Sender<Event>, rx: &Receiver<Event>, slot: Slot, said: &Teller) -> Result<(), String> {
    let text = |e: CaptureError| e.0;
    let file = open(path).map_err(text)?;
    gst::init().map_err(|e| e.to_string())?;
    // (the file was closed while GStreamer started: nothing of it is opened)
    let mut asked = Vec::new();
    while let Ok(e) = rx.try_recv() {
        match e {
            Event::Close => return Ok(()),
            e => asked.push(e),
        }
    }
    let (pipeline, has) = pipeline(file.as_raw_fd(), tx, slot, said).map_err(text)?;
    let run = run(&pipeline, &has, tx, rx, asked, said);
    let _ = pipeline.set_state(gst::State::Null);
    // (read by its descriptor until here)
    drop(file);
    run
}

/// What the file was found to have: (sound, pictures).
type Has = Arc<Mutex<(bool, bool)>>;

fn pipeline(fd: i32, tx: &Sender<Event>, slot: Slot, said: &Teller) -> Result<(gst::Pipeline, Has), CaptureError> {
    let err = |e: &dyn std::fmt::Display| CaptureError(e.to_string());
    let pipeline = gst::Pipeline::new();
    let src = element("filesrc")?;
    src.set_property("location", format!("/proc/self/fd/{fd}"));
    let decode = element("decodebin")?;
    pipeline.add_many([&src, &decode]).map_err(|e| err(&e))?;
    src.link(&decode).map_err(|e| err(&e))?;
    decode.connect("autoplug-continue", false, |v| {
        let kind = v.get(2).and_then(|c| c.get::<gst::Caps>().ok()).and_then(|c| c.structure(0).map(|s| s.name().to_string()));
        Some(kind.is_some_and(|k| is_media(&k)).to_value())
    });
    let has = Has::default();
    {
        let (weak, has, tx, said) = (pipeline.downgrade(), has.clone(), tx.clone(), said.clone());
        // every sound goes into one mix, made with the first
        let mixer: Mutex<Option<gst::Element>> = Mutex::default();
        decode.connect_pad_added(move |_, pad| {
            let Some(pipeline) = weak.upgrade() else { return };
            let caps = pad.current_caps().unwrap_or_else(|| pad.query_caps(None));
            let linked = match caps.structure(0).map(|s| s.name().as_str()) {
                Some("video/x-raw") => {
                    // (the first: a file of two pictures shows one)
                    if std::mem::replace(&mut lock(&has).1, true) {
                        return;
                    }
                    pictures(&pipeline, slot.clone(), said.clone())
                }
                Some("audio/x-raw") => {
                    lock(&has).0 = true;
                    sound(&pipeline, &mut lock(&mixer))
                }
                _ => return,
            }
            .and_then(|first| {
                let sink = first.static_pad("sink").ok_or_else(|| CaptureError("pad".into()))?;
                pad.link(&sink).map(|_| ()).map_err(|e| CaptureError(e.to_string()))
            });
            if let Err(e) = linked {
                let _ = tx.send(Event::Error(e.0));
            }
        });
    }
    let bus = pipeline.bus().ok_or_else(|| CaptureError("bus".into()))?;
    let tx = Mutex::new(tx.clone());
    bus.set_sync_handler(move |_, msg| {
        let event = match msg.view() {
            gst::MessageView::Eos(_) => Some(Event::End),
            gst::MessageView::AsyncDone(_) => Some(Event::There),
            gst::MessageView::Error(e) => Some(Event::Error(e.error().to_string())),
            _ => None,
        };
        if let Some(e) = event {
            let _ = lock(&tx).send(e);
        }
        gst::BusSyncReply::Drop
    });
    Ok((pipeline, has))
}

/// The pictures' branch: each, when it is due, converted and made no larger than [`MAX_SIZE`] (its shape kept).
fn pictures(pipeline: &gst::Pipeline, slot: Slot, said: Teller) -> Result<gst::Element, CaptureError> {
    let caps = gst::Caps::builder("video/x-raw")
        .field("format", "BGRx")
        .field("width", gst::IntRange::new(2, MAX_SIZE.0))
        .field("height", gst::IntRange::new(2, MAX_SIZE.1))
        .field("pixel-aspect-ratio", gst::Fraction::new(1, 1))
        .build();
    let sink = gst_app::AppSink::builder().caps(&caps).sync(true).max_buffers(1).drop(true).build();
    let take = move |sample: gst::Sample| {
        let size = sample.caps().and_then(|c| c.structure(0)).and_then(|s| Some((s.get::<i32>("width").ok()?, s.get::<i32>("height").ok()?)));
        let (Some((w, h)), Some(buf)) = (size, sample.buffer_owned()) else { return Err(gst::FlowError::Error) };
        let data = buf.into_mapped_buffer_readable().map_err(|_| gst::FlowError::Error)?;
        if w > 0 && h > 0 && data.len() >= w as usize * h as usize * 4 {
            // one not taken yet is replaced (it was told already)
            let old = lock(&slot).replace(Picture { width: w as u32, height: h as u32, data });
            if old.is_none() {
                said(Said::Picture);
            }
        }
        Ok(gst::FlowSuccess::Ok)
    };
    let preroll = take.clone();
    sink.set_callbacks(
        gst_app::AppSinkCallbacks::builder()
            .new_preroll(move |s| preroll(s.pull_preroll().map_err(|_| gst::FlowError::Eos)?))
            .new_sample(move |s| take(s.pull_sample().map_err(|_| gst::FlowError::Eos)?))
            .build(),
    );
    // both at once where GStreamer has it (from 1.22); else made small first (there is less to convert)
    match element("videoconvertscale") {
        Ok(both) => {
            both.set_property("n-threads", 4u32);
            branch(pipeline, &[&element("queue")?, &both, sink.upcast_ref()])
        }
        Err(_) => branch(pipeline, &[&element("queue")?, &element("videoscale")?, &element("videoconvert")?, sink.upcast_ref()]),
    }
}

/// A sound's branch, into the mix (`mixer`, made with the first sound) the default output plays.
fn sound(pipeline: &gst::Pipeline, mixer: &mut Option<gst::Element>) -> Result<gst::Element, CaptureError> {
    let mix = match mixer {
        Some(m) => m.clone(),
        None => {
            let m = element("audiomixer")?;
            let volume = gst::ElementFactory::make("volume").name("volume").build().map_err(|e| CaptureError(e.to_string()))?;
            branch(pipeline, &[&m, &element("audioconvert")?, &volume, &element("autoaudiosink")?])?;
            mixer.insert(m).clone()
        }
    };
    let last = element("audioresample")?;
    let first = branch(pipeline, &[&element("queue")?, &element("audioconvert")?, &last])?;
    last.link(&mix).map_err(|e| CaptureError(e.to_string()))?;
    Ok(first)
}

fn run(pipeline: &gst::Pipeline, has: &Has, tx: &Sender<Event>, rx: &Receiver<Event>, asked: Vec<Event>, said: &Teller) -> Result<(), String> {
    // what was asked before the pipeline existed comes first
    for e in asked {
        let _ = tx.send(e);
    }
    let fail = |e: &dyn std::fmt::Display| e.to_string();
    // (a failure is in the events too, and there the file's decoder says why)
    let _ = pipeline.set_state(gst::State::Paused);
    let (mut ready, mut playing) = (false, false);
    // a seek under way (so "there" is its end), and the one to do next
    let (mut seeking, mut next): (bool, Option<Duration>) = (false, None);
    loop {
        let event = if playing {
            match rx.recv_timeout(TELL_EVERY) {
                Err(RecvTimeoutError::Timeout) => None,
                Ok(e) => Some(e),
                Err(RecvTimeoutError::Disconnected) => return Ok(()),
            }
        } else {
            match rx.recv() {
                Ok(e) => Some(e),
                Err(_) => return Ok(()),
            }
        };
        match event {
            Some(Event::Close) => return Ok(()),
            Some(Event::Error(why)) => return Err(why),
            Some(Event::There) => {
                if !ready {
                    ready = true;
                    let (audio, video) = *lock(has);
                    if !audio && !video {
                        return Err(cast_core::tr("it has no picture or sound").into());
                    }
                    let length = pipeline.query_duration::<gst::ClockTime>().unwrap_or_default();
                    said(Said::Ready { audio, video, duration: length.into() });
                    if playing {
                        pipeline.set_state(gst::State::Playing).map_err(|e| fail(&e))?;
                    }
                } else if std::mem::take(&mut seeking) && next.is_none() {
                    said(Said::Sought);
                }
            }
            Some(Event::End) if !seeking && next.is_none() => {
                playing = false;
                let _ = pipeline.set_state(gst::State::Paused);
                said(Said::Ended);
            }
            Some(Event::End) => {}
            Some(Event::Ask(Ask::Play)) => {
                playing = true;
                if ready {
                    pipeline.set_state(gst::State::Playing).map_err(|e| fail(&e))?;
                }
            }
            Some(Event::Ask(Ask::Pause)) => {
                playing = false;
                if ready {
                    pipeline.set_state(gst::State::Paused).map_err(|e| fail(&e))?;
                }
            }
            Some(Event::Ask(Ask::Seek(to))) => next = Some(to),
            Some(Event::Ask(Ask::Sound { muted, volume })) => {
                if let Some(v) = pipeline.by_name("volume") {
                    v.set_property("mute", muted);
                    v.set_property("volume", volume.clamp(0.0, 1.0));
                }
            }
            None => {
                if let (false, Some(at)) = (seeking, pipeline.query_position::<gst::ClockTime>()) {
                    said(Said::At(at.into()));
                }
            }
        }
        if ready && !seeking {
            if let Some(to) = next.take() {
                let at = gst::ClockTime::from_nseconds(u64::try_from(to.as_nanos()).unwrap_or(u64::MAX - 1));
                match pipeline.seek_simple(gst::SeekFlags::FLUSH | gst::SeekFlags::ACCURATE, at) {
                    Ok(()) => seeking = true,
                    // (a file that cannot be sought goes on where it is)
                    Err(_) => said(Said::Sought),
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Instant;

    /// Waits (at most 20 s) for what `want` takes from what is said.
    fn until<T>(rx: &Receiver<Said>, mut want: impl FnMut(&Said) -> Option<T>) -> T {
        let end = Instant::now() + Duration::from_secs(20);
        loop {
            let s = rx.recv_timeout(end.saturating_duration_since(Instant::now())).expect("said in time");
            if let Some(t) = want(&s) {
                return t;
            }
            assert!(!matches!(s, Said::Failed(_)), "{s:?}");
        }
    }

    /// Two sounds and pictures larger than a window shows them: opened and paused at its first picture (made smaller, its
    /// shape kept), sought, played to its end; and all of it asked of another thread (opening returns at once).
    #[test]
    fn a_recording_is_watched() {
        let dir = cast_core::testing::path("cast-viewer");
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("clip.mkv");
        let tone = "audiotestsrc num-buffers=100 samplesperbuffer=960 volume=0 ! audio/x-raw,format=S16LE,rate=48000,channels=2 ! queue ! m.";
        let what = format!(
            "matroskamux name=m videotestsrc num-buffers=20 ! video/x-raw,width=1920,height=1080,framerate=10/1 ! jpegenc ! queue ! m. {tone} {tone} m."
        );
        let made = std::process::Command::new("timeout")
            .args(["20", "gst-launch-1.0", "-q"])
            .args(what.split_whitespace())
            .args(["!", "filesink"])
            .arg(format!("location={}", file.display()))
            .stderr(std::process::Stdio::null())
            .status()
            .is_ok_and(|s| s.success());
        if !made {
            eprintln!("GStreamer cannot make a clip here: skipped");
            return;
        }
        // (no sound of a test goes to a real output)
        std::env::set_var("GST_PLUGIN_FEATURE_RANK", "pulsesink:NONE,alsasink:NONE,pipewiresink:NONE,jackaudiosink:NONE,oss4sink:NONE,osssink:NONE");
        let (tx, rx) = channel();
        let tx = Mutex::new(tx);
        let t0 = Instant::now();
        let v = Viewer::open(&file, move |s| {
            let _ = lock(&tx).send(s);
        });
        assert!(t0.elapsed() < Duration::from_millis(500), "opening waited: {:?}", t0.elapsed());
        let duration = until(&rx, |s| match s {
            Said::Ready { audio: true, video: true, duration } => Some(*duration),
            _ => None,
        });
        assert!((1.9..2.2).contains(&duration.as_secs_f64()), "{duration:?}");
        let p = v.picture().expect("its first picture");
        assert_eq!((p.width, p.height, p.as_ref().len()), (1280, 720, 1280 * 720 * 4), "made smaller, its shape kept");
        // three seeks at once: the last one counts
        for t in [100, 300, 1200] {
            v.ask(Ask::Seek(Duration::from_millis(t)));
        }
        until(&rx, |s| (*s == Said::Sought).then_some(()));
        v.ask(Ask::Play);
        let at = until(&rx, |s| if let Said::At(t) = s { Some(*t) } else { None });
        assert!(at >= Duration::from_millis(1100), "played from {at:?}");
        until(&rx, |s| (*s == Said::Ended).then_some(()));
        // from the start again
        v.ask(Ask::Seek(Duration::ZERO));
        v.ask(Ask::Play);
        until(&rx, |s| (*s == Said::Sought).then_some(()));
        let at = until(&rx, |s| if let Said::At(t) = s { Some(*t) } else { None });
        assert!(at < Duration::from_millis(1500), "{at:?}");
        drop(v);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn what_is_not_a_recording_says_why() {
        let dir = cast_core::testing::path("cast-viewer-not");
        std::fs::create_dir_all(&dir).unwrap();
        let playlist = dir.join("a.mp4");
        std::fs::write(&playlist, "#EXTM3U\n#EXT-X-TARGETDURATION:10\n#EXTINF:10,\nhttp://127.0.0.1:9/a.ts\n").unwrap();
        for file in [playlist, dir.join("none.mp4"), dir.clone()] {
            let (tx, rx) = channel();
            let tx = Mutex::new(tx);
            let _v = Viewer::open(&file, move |s| {
                let _ = lock(&tx).send(s);
            });
            let said = rx.recv_timeout(Duration::from_secs(20)).expect("said");
            assert!(matches!(said, Said::Failed(_)), "{file:?}: {said:?}");
        }
        let _ = std::fs::remove_dir_all(&dir);
    }
}
