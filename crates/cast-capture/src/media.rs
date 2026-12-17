//! A video or sound file as a source of a scene: GStreamer decodes it (its `decodebin` picks the decoder this machine
//! has) and scales its pictures, already in the decoder's pipeline, to the size the layer shows them at (never the
//! file's 4K for a corner of the canvas). Each picture goes to the scene when it is due; each piece of sound goes, with
//! the moment it is due, to whoever takes that file's sound in this process (a recording, on a track of its own:
//! [`take_sound`]), and to nobody else: it is never played, and no other program can hear it or stand in for it. At the
//! end the file starts again when it loops, else it is over and shows nothing.
//!
//! Only what is in the file is read: a playlist (HLS, DASH…) is not a media file, and what it names is never fetched.
//!
//! The pictures are written into buffers handed back by whoever takes them ([`MediaFrames`]): none is allocated per
//! picture once the first two exist.

use std::fs::File;
use std::os::fd::AsRawFd;
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::thread::JoinHandle;
use std::time::Duration;

use gstreamer as gst;
use gstreamer::prelude::*;
use gstreamer_app as gst_app;

use crate::audio::{CHANNELS, RATE};
use crate::CaptureError;

/// The largest side a media picture is decoded to (a layer bigger than the canvas does not need more).
pub const MAX_SIDE: u32 = 3840;

/// The shortest a file that loops takes to start again.
const SHORTEST_LOOP: Duration = Duration::from_millis(100);

/// The pictures of a playing file, for the scene: the newest one not taken yet, and the buffers given back to be
/// written again.
#[derive(Default)]
pub struct MediaFrames {
    newest: Option<(u32, u32, Vec<u8>)>,
    spare: Vec<Vec<u8>>,
    /// Pictures shown so far (for the tests and the status).
    pub shown: u64,
    /// Times the file started again (it loops).
    pub loops: u64,
    /// Why it stopped, when it did (a file that cannot be read, a decoder missing).
    pub failed: Option<String>,
    /// It played to its end (it does not loop), or it failed: nothing of it shows any more.
    pub over: bool,
    /// The file has pictures / sound (known once it started).
    pub video: bool,
    pub audio: bool,
}

impl MediaFrames {
    /// The newest picture (width, height, RGBA), taken: give its buffer back with [`MediaFrames::give_back`].
    pub fn take(&mut self) -> Option<(u32, u32, Vec<u8>)> {
        self.newest.take()
    }

    /// A buffer taken with [`MediaFrames::take`], to be written again.
    pub fn give_back(&mut self, buf: Vec<u8>) {
        if self.spare.len() < 2 {
            self.spare.push(buf);
        }
    }

    fn put(&mut self, width: u32, height: u32, data: &[u8]) {
        // the picture not taken yet is replaced (it was never shown: the scene is slower than the file), its buffer reused
        let mut buf = match self.newest.take() {
            Some((_, _, b)) => b,
            None => self.spare.pop().unwrap_or_default(),
        };
        buf.clear();
        buf.extend_from_slice(data);
        self.newest = Some((width, height, buf));
        self.shown += 1;
    }
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|p| p.into_inner())
}

/// A piece of a file's sound: interleaved stereo samples at 48 kHz, the first due at `first_ns` (monotonic).
pub struct Piece {
    pub pcm: Vec<f32>,
    pub first_ns: i64,
}

/// Where a taker's pieces go (called on the player's thread).
type Taker = Box<dyn Fn(Piece) + Send>;

/// Who takes the sound of the files this process plays: (the file, the taker's number, where its pieces go).
static TAKERS: Mutex<Vec<(PathBuf, u64, Taker)>> = Mutex::new(Vec::new());

/// Takes the sound of media file `path`, whenever this process plays it, until dropped.
pub struct Taking(u64);

/// The sound of media file `path` this process plays, now or later, goes to `to` (on the player's thread) until the
/// [`Taking`] is dropped.
pub fn take_sound(path: &Path, to: impl Fn(Piece) + Send + 'static) -> Taking {
    static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let n = NEXT.fetch_add(1, Ordering::Relaxed);
    lock(&TAKERS).push((path.to_path_buf(), n, Box::new(to)));
    Taking(n)
}

impl Drop for Taking {
    fn drop(&mut self) {
        lock(&TAKERS).retain(|(_, n, _)| *n != self.0);
    }
}

/// Hands a piece of `path`'s sound, `pcm` due at `first_ns`, to whoever takes it (nobody: nothing is copied).
fn hand_out(path: &Path, pcm: &[u8], first_ns: i64) {
    for (_, _, to) in lock(&TAKERS).iter().filter(|(p, _, _)| p == path) {
        let pcm = pcm.chunks_exact(4).map(|b| f32::from_le_bytes([b[0], b[1], b[2], b[3]])).collect();
        to(Piece { pcm, first_ns });
    }
}

/// A file playing: stopped when dropped.
pub struct MediaPlayer {
    pipeline: gst::Pipeline,
    /// The file, open for as long as anything plays it (the pipeline reads it by its descriptor).
    opened: Arc<File>,
    stop: Arc<AtomicBool>,
    bus: Option<JoinHandle<()>>,
    pub frames: Arc<Mutex<MediaFrames>>,
}

fn err(e: impl std::fmt::Display) -> CaptureError {
    CaptureError(cast_core::trf("The media file could not be played: {why}", &[("why", e.to_string())]))
}

/// Whether `path` may be played now ([`open`]).
pub fn check(path: &Path) -> Result<(), CaptureError> {
    open(path).map(|_| ())
}

/// Opens `path` to be played: a plain file (never a device or a pipe, whose opening could wait) that can be read.
pub(crate) fn open(path: &Path) -> Result<File, CaptureError> {
    let f = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NONBLOCK | libc::O_CLOEXEC)
        .open(path)
        .map_err(|e| err(cast_core::text::humane(&e.to_string())))?;
    match f.metadata() {
        Ok(m) if m.is_file() => Ok(f),
        _ => Err(err(cast_core::tr("it is not a file"))),
    }
}

/// The size a picture of `want` (the layer's place) is decoded to: the same, kept even, at most [`MAX_SIDE`] a side.
pub fn decode_size(want: (u32, u32)) -> (u32, u32) {
    let (w, h) = (want.0.max(2), want.1.max(2));
    let k = (f64::from(MAX_SIDE) / f64::from(w.max(h))).min(1.0);
    let even = |v: f64| ((v.round() as u32) & !1).max(2);
    (even(f64::from(w) * k), even(f64::from(h) * k))
}

/// Whether the decoder may go on into something of this type: pictures, sound and the files that hold them. Anything
/// else is left alone, a playlist most of all (what it names would be fetched, from the network too).
pub(crate) fn is_media(kind: &str) -> bool {
    let playlist = ["mpegurl", "x-scpls", "x-ms-asx"].iter().any(|p| kind.contains(p));
    // (image/jpeg and image/png: films whose every picture is one, as many cameras write)
    const ALSO: [&str; 5] = ["application/ogg", "application/x-id3", "application/x-apetag", "image/jpeg", "image/png"];
    !playlist && (kind.starts_with("video/") || kind.starts_with("audio/") || ALSO.contains(&kind))
}

impl MediaPlayer {
    /// Plays `path` (from its start again at its end when `looped`): its pictures at `size` into [`MediaPlayer::frames`],
    /// its sound to whoever takes it ([`take_sound`]). `on_error` is told, once, if it stops on an error.
    pub fn start(path: &Path, looped: bool, size: (u32, u32), on_error: impl FnOnce(&str) + Send + 'static) -> Result<MediaPlayer, CaptureError> {
        // opened once: every time round plays this very file, whatever is at its path by then
        let opened = Arc::new(open(path)?);
        gst::init().map_err(err)?;
        let (w, h) = decode_size(size);
        let frames: Arc<Mutex<MediaFrames>> = Arc::default();
        let pipeline = gst::Pipeline::new();
        let location = format!("/proc/self/fd/{}", opened.as_raw_fd());
        let src = gst::ElementFactory::make("filesrc").property("location", location).build().map_err(err)?;
        let decode = gst::ElementFactory::make("decodebin").build().map_err(err)?;
        pipeline.add_many([&src, &decode]).map_err(err)?;
        src.link(&decode).map_err(err)?;
        // (time is the computer's monotonic clock, which the recording keeps too)
        pipeline.use_clock(Some(&gst::SystemClock::obtain()));
        decode.connect("autoplug-continue", false, |v| {
            let kind = v.get(2).and_then(|c| c.get::<gst::Caps>().ok()).and_then(|c| c.structure(0).map(|s| s.name().to_string()));
            Some(kind.is_some_and(|k| is_media(&k)).to_value())
        });
        let weak = pipeline.downgrade();
        let (f2, file) = (frames.clone(), path.to_path_buf());
        // the pictures' and the sound's branches, each made once (a file that starts again has new pads, linked to them)
        let branches: Mutex<[Option<gst::Element>; 2]> = Mutex::default();
        decode.connect_pad_added(move |_, pad| {
            let Some(pipeline) = weak.upgrade() else { return };
            let caps = pad.current_caps().unwrap_or_else(|| pad.query_caps(None));
            let video = match caps.structure(0).map(|s| s.name().as_str()) {
                Some("video/x-raw") => true,
                Some("audio/x-raw") => false,
                _ => return,
            };
            let mut branches = lock(&branches);
            let slot = &mut branches[usize::from(video)];
            let made = match slot.take() {
                Some(first) => Ok(first),
                None if video => video_branch(&pipeline, w, h, f2.clone()),
                None => audio_branch(&pipeline, &file),
            };
            let linked = made.and_then(|first| {
                let sink = first.static_pad("sink").ok_or_else(|| err("pad"))?;
                *slot = Some(first);
                // (the first of each kind: a file with two languages plays its first)
                if sink.is_linked() {
                    return Ok(());
                }
                pad.link(&sink).map(|_| ()).map_err(err)
            });
            let mut f = lock(&f2);
            match linked {
                Ok(()) if video => f.video = true,
                Ok(()) => f.audio = true,
                Err(e) => f.failed = Some(e.0),
            }
        });
        let stop = Arc::new(AtomicBool::new(false));
        let bus = pipeline.bus().ok_or_else(|| err("bus"))?;
        let mut player = MediaPlayer { pipeline, opened: opened.clone(), stop: stop.clone(), bus: None, frames: frames.clone() };
        let pipeline = &player.pipeline;
        play(pipeline, &bus, &stop).map_err(err)?;
        let thread = {
            let (stop, frames, weak) = (stop.clone(), frames.clone(), pipeline.downgrade());
            let watch = move || {
                // (kept open while this may start it again: its number is never another file's)
                let _opened = opened;
                let kinds = [gst::MessageType::Eos, gst::MessageType::Error];
                let mut began = std::time::Instant::now();
                while !stop.load(Ordering::Acquire) {
                    let Some(msg) = bus.timed_pop_filtered(gst::ClockTime::from_mseconds(100), &kinds) else { continue };
                    let Some(pipeline) = weak.upgrade() else { return };
                    let why = match msg.view() {
                        // from the start again, with its decoders new: one carried over a seek keeps the end's sound (an
                        // Opus file's start came twice as loud)
                        gst::MessageView::Eos(_) if looped => {
                            // (one that ends as soon as it starts, a still picture say, never spins)
                            std::thread::sleep(SHORTEST_LOOP.saturating_sub(began.elapsed()));
                            began = std::time::Instant::now();
                            match pipeline.set_state(gst::State::Ready).map_err(|e| e.to_string()).and_then(|_| play(&pipeline, &bus, &stop)) {
                                Ok(()) => {
                                    lock(&frames).loops += 1;
                                    continue;
                                }
                                Err(e) => Some(e),
                            }
                        }
                        gst::MessageView::Eos(_) => None,
                        gst::MessageView::Error(e) => Some(e.error().to_string()),
                        _ => continue,
                    };
                    {
                        let mut f = lock(&frames);
                        f.over = true;
                        f.failed = why.clone();
                    }
                    if let Some(why) = why {
                        on_error(&err(why).0);
                    }
                    return;
                }
            };
            std::thread::Builder::new().name("cast-media".into()).spawn(watch).map_err(err)?
        };
        player.bus = Some(thread);
        Ok(player)
    }

    /// Waits up to `within` for the file to have started (its first picture; or its sound, when it is all it has), or why
    /// it could not.
    pub fn started(&self, within: Duration) -> Result<(), CaptureError> {
        let end = std::time::Instant::now() + within;
        loop {
            {
                let f = lock(&self.frames);
                if let Some(why) = &f.failed {
                    return Err(err(why));
                }
                // (the sound alone: the whole file is known once the pipeline plays)
                if f.shown > 0 || (f.audio && !f.video && self.pipeline.current_state() == gst::State::Playing) {
                    return Ok(());
                }
            }
            if std::time::Instant::now() >= end {
                return Err(err(cast_core::tr("it showed nothing in time")));
            }
            std::thread::sleep(Duration::from_millis(10));
        }
    }
}

/// How long stopping one waits for its threads (they end by themselves after it).
const END_WITHIN: Duration = Duration::from_secs(2);

/// How long a file has to be ready to play (its decoders found, its first picture and sound decoded).
const READY_WITHIN: Duration = Duration::from_secs(10);

/// Plays the pipeline from where it is: first ready (paused, the first picture and sound decoded), only then on the
/// clock. Sent straight to play, a sink that came late started before it was told when the file began, and the first
/// second of the sound went out at once, at the wrong moment.
fn play(pipeline: &gst::Pipeline, bus: &gst::Bus, stop: &AtomicBool) -> Result<(), String> {
    // (what the file's decoder says went wrong, rather than that a state was not reached)
    let why = |e: gst::StateChangeError| match bus.timed_pop_filtered(gst::ClockTime::ZERO, &[gst::MessageType::Error]).as_ref().map(|m| m.view()) {
        Some(gst::MessageView::Error(said)) => said.error().to_string(),
        _ => e.to_string(),
    };
    pipeline.set_state(gst::State::Paused).map_err(why)?;
    let end = std::time::Instant::now() + READY_WITHIN;
    while pipeline.state(gst::ClockTime::from_mseconds(100)).0.map_err(why)? == gst::StateChangeSuccess::Async {
        if stop.load(Ordering::Acquire) {
            return Ok(());
        }
        if std::time::Instant::now() >= end {
            return Err(cast_core::tr("it showed nothing in time").into());
        }
    }
    pipeline.set_state(gst::State::Playing).map(|_| ()).map_err(why)
}

/// Puts `els` in the pipeline, linked one to the next and running with it: the first one.
pub(crate) fn branch(pipeline: &gst::Pipeline, els: &[&gst::Element]) -> Result<gst::Element, CaptureError> {
    pipeline.add_many(els).map_err(err)?;
    gst::Element::link_many(els).map_err(err)?;
    for e in els {
        e.sync_state_with_parent().map_err(err)?;
    }
    Ok(els[0].clone())
}

pub(crate) fn element(name: &str) -> Result<gst::Element, CaptureError> {
    gst::ElementFactory::make(name).build().map_err(err)
}

/// The pictures' branch: converted to RGBA and scaled to `w` × `h` in GStreamer's threads, each handed to `frames` when
/// it is due (the sink keeps the file's pace, and drops a picture nobody took in time).
fn video_branch(pipeline: &gst::Pipeline, w: u32, h: u32, frames: Arc<Mutex<MediaFrames>>) -> Result<gst::Element, CaptureError> {
    let caps = gst::Caps::builder("video/x-raw").field("format", "RGBA").field("width", w as i32).field("height", h as i32).build();
    let sink = gst_app::AppSink::builder().caps(&caps).sync(true).max_buffers(1).drop(true).build();
    let bytes = w as usize * h as usize * 4;
    sink.set_callbacks(
        gst_app::AppSinkCallbacks::builder()
            .new_sample(move |s| {
                let sample = s.pull_sample().map_err(|_| gst::FlowError::Eos)?;
                let map = sample.buffer().ok_or(gst::FlowError::Error)?.map_readable().map_err(|_| gst::FlowError::Error)?;
                // (RGBA rows are whole: 4 bytes a pixel leave no gap between them)
                if let Some(data) = map.get(..bytes) {
                    lock(&frames).put(w, h, data);
                }
                Ok(gst::FlowSuccess::Ok)
            })
            .build(),
    );
    branch(pipeline, &[&element("queue")?, &element("videoconvert")?, &element("videoscale")?, sink.upcast_ref()])
}

/// The sound's branch: 48 kHz stereo float, each piece handed out when it is due, with the very moment its first sample
/// is (on the pipeline's clock, whatever the moment this thread runs).
fn audio_branch(pipeline: &gst::Pipeline, file: &Path) -> Result<gst::Element, CaptureError> {
    let caps = gst::Caps::builder("audio/x-raw")
        .field("format", "F32LE")
        .field("layout", "interleaved")
        .field("rate", RATE as i32)
        .field("channels", CHANNELS as i32)
        .build();
    let sink = gst_app::AppSink::builder().caps(&caps).sync(true).build();
    let file = file.to_path_buf();
    sink.set_callbacks(
        gst_app::AppSinkCallbacks::builder()
            .new_sample(move |s| {
                let sample = s.pull_sample().map_err(|_| gst::FlowError::Eos)?;
                let buf = sample.buffer().ok_or(gst::FlowError::Error)?;
                let due = sample
                    .segment()
                    .and_then(|seg| seg.downcast_ref::<gst::ClockTime>())
                    .and_then(|seg| seg.to_running_time(buf.pts()))
                    .zip(s.base_time())
                    .map(|(running, base)| (running + base).nseconds());
                let map = buf.map_readable().map_err(|_| gst::FlowError::Error)?;
                if let Some(due) = due {
                    hand_out(&file, &map, due.min(i64::MAX as u64) as i64);
                }
                Ok(gst::FlowSuccess::Ok)
            })
            .build(),
    );
    branch(pipeline, &[&element("queue")?, &element("audioconvert")?, &element("audioresample")?, sink.upcast_ref()])
}

impl Drop for MediaPlayer {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        let (pipeline, opened, watch) = (self.pipeline.clone(), self.opened.clone(), self.bus.take());
        let own = watch.as_ref().is_some_and(|t| t.thread().id() == std::thread::current().id());
        let (tx, ended) = std::sync::mpsc::channel::<()>();
        // its thread first (it never starts the file again once this stops it), then the pipeline, then the file
        let end = move || {
            if let Some(t) = watch {
                let _ = t.join();
            }
            let _ = pipeline.set_state(gst::State::Null);
            drop((opened, tx));
        };
        // either may be waiting (for a slow disk, for a lock the caller holds): waited for a moment, never for good, and
        // not at all from its own thread
        match std::thread::Builder::new().name("cast-media-end".into()).spawn(end) {
            Ok(_) if own => {}
            Ok(_) => {
                let _ = ended.recv_timeout(END_WITHIN);
            }
            Err(_) => {
                let _ = self.pipeline.set_state(gst::State::Null);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Instant;

    /// Where a test's media files are made (cargo's target folder, never the person's home).
    fn scratch(name: &str) -> PathBuf {
        let d = cast_core::testing::path(&format!("cast-media-{name}"));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    /// Makes a file with gst-launch (`what`: the pipeline up to the file); false where this machine cannot.
    fn made(file: &Path, what: &str) -> bool {
        let ok = std::process::Command::new("timeout")
            .args(["20", "gst-launch-1.0", "-q"])
            .args(what.split_whitespace())
            .args(["!", "filesink"])
            .arg(format!("location={}", file.display()))
            .stderr(std::process::Stdio::null())
            .status()
            .is_ok_and(|s| s.success());
        if !ok {
            eprintln!("GStreamer cannot make {} here: skipped", file.display());
        }
        ok
    }

    /// Two seconds of pictures (160 × 90, 10 a second) and of a 660 Hz tone, half the full scale.
    const CLIP: &str = "matroskamux name=m videotestsrc num-buffers=20 ! video/x-raw,width=160,height=90,framerate=10/1 ! jpegenc ! queue ! m. \
        audiotestsrc num-buffers=100 samplesperbuffer=960 freq=660 volume=0.5 ! audio/x-raw,format=S16LE,rate=48000,channels=2 ! queue ! m. m.";

    #[test]
    fn a_picture_is_decoded_at_the_layers_size_at_most_4k() {
        assert_eq!(decode_size((640, 360)), (640, 360));
        assert_eq!(decode_size((641, 361)), (640, 360), "even");
        assert_eq!(decode_size((7680, 4320)), (3840, 2160));
        assert_eq!(decode_size((0, 0)), (2, 2));
    }

    /// The buffers are reused: a picture not taken is replaced in its own buffer, a taken one comes back, and after the
    /// first two nothing more is allocated.
    #[test]
    fn the_pictures_reuse_their_buffers() {
        let mut f = MediaFrames::default();
        f.put(2, 1, &[1; 8]);
        f.put(2, 1, &[2; 8]);
        let (w, h, a) = f.take().unwrap();
        assert_eq!((w, h, a.as_slice()), (2, 1, &[2u8; 8][..]), "the newest");
        assert!(f.take().is_none());
        let pa = a.as_ptr();
        f.give_back(a);
        f.put(2, 1, &[3; 8]);
        let (_, _, b) = f.take().unwrap();
        assert_eq!(b.as_ptr(), pa, "the same buffer, written again");
        assert_eq!(f.shown, 3);
    }

    /// Only what is in the file is read: a playlist is not a media file (what it names would be fetched).
    #[test]
    fn a_playlist_is_not_media() {
        for ok in ["image/jpeg", "video/quicktime", "video/x-matroska", "audio/mpeg", "audio/x-wav", "application/ogg", "video/x-h264", "audio/x-raw"]
        {
            assert!(is_media(ok), "{ok}");
        }
        for no in [
            "application/x-hls",
            "application/dash+xml",
            "application/vnd.ms-sstr+xml",
            "text/uri-list",
            "audio/x-mpegurl",
            "image/svg+xml",
            "text/html",
            "",
        ] {
            assert!(!is_media(no), "{no}");
        }
    }

    /// A real playlist that names an address of this machine: refused, and nobody ever connects to the address.
    #[test]
    fn a_playlist_fetches_nothing() {
        let dir = scratch("playlist");
        let server = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        server.set_nonblocking(true).unwrap();
        let at = server.local_addr().unwrap();
        for (name, text) in [
            ("a.m3u8", format!("#EXTM3U\n#EXT-X-VERSION:3\n#EXT-X-TARGETDURATION:10\n#EXTINF:10,\nhttp://{at}/a.ts\n#EXT-X-ENDLIST\n")),
            ("b.mp4", format!("#EXTM3U\n#EXT-X-STREAM-INF:BANDWIDTH=1000\nhttp://{at}/b.m3u8\n")),
            ("c.mkv", format!("http://{at}/c.mkv\n")),
        ] {
            let file = dir.join(name);
            std::fs::write(&file, text).unwrap();
            let r = MediaPlayer::start(&file, true, (64, 36), |_| {}).and_then(|p| p.started(Duration::from_secs(3)));
            assert!(r.is_err(), "{name} was played");
        }
        assert!(server.accept().is_err(), "an address in a playlist was fetched");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Only a plain file is opened: never a pipe (opening one waits for its other end) nor a device.
    #[test]
    fn only_a_plain_file_is_opened() {
        let dir = scratch("plain");
        let pipe = dir.join("pipe.mkv");
        assert!(std::process::Command::new("mkfifo").arg(&pipe).status().unwrap().success());
        let t = Instant::now();
        for bad in [pipe.as_path(), Path::new("/dev/zero"), dir.as_path(), Path::new("/no/such/file.mp4")] {
            assert!(check(bad).is_err(), "{}", bad.display());
        }
        assert!(t.elapsed() < Duration::from_secs(2), "it never waits: {:?}", t.elapsed());
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The file opened is the one that plays, every time round: with a pipe put at its path meanwhile (opening it would
    /// wait for ever), it goes on.
    #[test]
    fn a_file_replaced_while_it_loops_is_never_opened_again() {
        let dir = scratch("replaced");
        let file = dir.join("a.mkv");
        if made(&file, CLIP) {
            let p = MediaPlayer::start(&file, true, (64, 36), |why| panic!("{why}")).unwrap();
            std::fs::remove_file(&file).unwrap();
            assert!(std::process::Command::new("mkfifo").arg(&file).status().unwrap().success());
            let end = Instant::now() + Duration::from_secs(20);
            // (pictures of the third time round: `at` is how many there were at its start)
            let mut at = None;
            loop {
                let (loops, shown, failed) = {
                    let f = lock(&p.frames);
                    (f.loops, f.shown, f.failed.clone())
                };
                assert!(Instant::now() < end && failed.is_none(), "{loops} loops, {failed:?}");
                if loops >= 2 && shown > *at.get_or_insert(shown) {
                    break;
                }
                std::thread::sleep(Duration::from_millis(50));
            }
            let t = Instant::now();
            drop(p);
            assert!(t.elapsed() < END_WITHIN, "stopped at once: {:?}", t.elapsed());
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Stopping one never waits for good, not even for a thread of its own that waits for what the caller holds.
    #[test]
    fn stopping_a_file_never_waits_for_good() {
        let dir = scratch("stop");
        let file = dir.join("a.mkv");
        if made(&file, CLIP) {
            let p = MediaPlayer::start(&file, true, (64, 36), |_| {}).unwrap();
            p.started(Duration::from_secs(10)).unwrap();
            let frames = p.frames.clone();
            let held = lock(&frames);
            std::thread::sleep(Duration::from_millis(500));
            let t = Instant::now();
            drop(p);
            assert!(t.elapsed() < END_WITHIN + Duration::from_secs(3), "{:?}", t.elapsed());
            drop(held);
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A piece of sound: when it is due, how many samples, its peak, how long after its moment it came.
    type Heard = (i64, usize, f32, i64);

    /// A file with pictures and sound, looping: the pictures come at the layer's size as they are due, again from the
    /// start at its end; the sound comes whole (no gap but at a loop), each piece when it is due and at the very moment
    /// the last one ends, as loud as it is in the file and never louder (a decoder carried over the loop made an Opus
    /// file's start twice as loud); let go, it goes to nobody.
    #[test]
    fn a_file_plays_its_pictures_and_its_sound_and_loops() {
        let dir = scratch("loop");
        for (which, clip) in [("pcm", CLIP.to_string()), ("opus", CLIP.replace("channels=2 !", "channels=2 ! audioconvert ! opusenc !"))] {
            let file = dir.join(format!("{which}.mkv"));
            if !made(&file, &clip) {
                continue;
            }
            let heard: Arc<Mutex<Vec<Heard>>> = Arc::default();
            let h2 = heard.clone();
            let taking = take_sound(&file, move |p| {
                let peak = p.pcm.iter().fold(0f32, |m, v| m.max(v.abs()));
                lock(&h2).push((p.first_ns, p.pcm.len() / CHANNELS, peak, cast_core::clock::monotonic_ns() as i64 - p.first_ns));
            });
            let p = MediaPlayer::start(&file, true, (64, 36), |why| panic!("{why}")).unwrap();
            p.started(Duration::from_secs(10)).unwrap();
            let t = Instant::now();
            let mut seen = 0;
            while t.elapsed() < Duration::from_millis(4500) {
                // (taken, then the lock let go: giving it back locks again)
                let taken = lock(&p.frames).take();
                if let Some((w, h, buf)) = taken {
                    assert_eq!((w, h, buf.len()), (64, 36, 64 * 36 * 4));
                    seen += 1;
                    lock(&p.frames).give_back(buf);
                }
                std::thread::sleep(Duration::from_millis(20));
            }
            let state = |f: &MediaFrames| (f.loops, f.video && f.audio);
            let (loops, both) = state(&lock(&p.frames));
            assert!(both && loops >= 1, "{which}: {loops} loops");
            // 10 pictures a second for 4.5 s: as they are due, not all at once
            assert!((20..=60).contains(&seen), "{which}: {seen} pictures in 4.5 s");
            let pieces = std::mem::take(&mut *lock(&heard));
            let samples: usize = pieces.iter().map(|p| p.1).sum();
            assert!(samples > 3 * RATE as usize && samples < 6 * RATE as usize, "{which}: {samples} samples in about 4.5 s");
            let late: Vec<i64> = pieces.iter().map(|p| p.3 / 1_000_000).collect();
            assert!(late.iter().all(|ms| (-100..2000).contains(ms)), "{which}: each when it is due (ms after it): {late:?}");
            let peaks: Vec<f32> = pieces.iter().map(|p| p.2).collect();
            assert!(peaks.iter().filter(|p| (0.45..0.55).contains(*p)).count() > peaks.len() / 2, "{which}: as loud as in the file: {peaks:?}");
            assert!(peaks.iter().all(|p| *p < 0.6), "{which}: never louder: {peaks:?}");
            let after = |w: &[Heard]| w[1].0 - w[0].0 - w[0].1 as i64 * 1_000_000_000 / i64::from(RATE);
            let gaps = pieces.windows(2).filter(|w| after(w).abs() > 10_000_000).count();
            assert!(gaps as u64 <= loops + 1, "{which}: {gaps} gaps in the sound, {loops} loops");
            drop(taking);
            lock(&heard).clear();
            std::thread::sleep(Duration::from_millis(300));
            assert!(lock(&heard).is_empty(), "let go: it goes to nobody");
            drop(p);
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Played once, it is over at its end (a file of sound alone, too); one that is no film says why and never hangs.
    #[test]
    fn a_file_ends_and_a_bad_one_says_why() {
        let dir = scratch("ends");
        let junk = dir.join("ruido.mp4");
        std::fs::write(&junk, (0..50_000u32).flat_map(|n| n.wrapping_mul(2_654_435_761).to_le_bytes()).collect::<Vec<u8>>()).unwrap();
        let t = Instant::now();
        assert!(MediaPlayer::start(&junk, true, (64, 36), |_| {}).and_then(|p| p.started(Duration::from_secs(3))).is_err());
        assert!(t.elapsed() < READY_WITHIN + Duration::from_secs(5));
        let sound = dir.join("so-som.wav");
        if made(&sound, "audiotestsrc num-buffers=20 samplesperbuffer=960 ! audio/x-raw,rate=48000,channels=1 ! wavenc") {
            let p = MediaPlayer::start(&sound, false, (64, 36), |why| panic!("{why}")).unwrap();
            p.started(Duration::from_secs(5)).unwrap();
            let end = Instant::now() + Duration::from_secs(5);
            while !lock(&p.frames).over {
                assert!(Instant::now() < end, "it never ended");
                std::thread::sleep(Duration::from_millis(20));
            }
            assert!(lock(&p.frames).failed.is_none());
        }
        let _ = std::fs::remove_dir_all(&dir);
    }
}
