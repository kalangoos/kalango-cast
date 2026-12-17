//! One recording: screencast → encoder → MP4, with the sound, on one clock.

use std::collections::VecDeque;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver, Sender, SyncSender};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;

use cast_capture::{AudioCapture, AudioSink, AudioTarget, ScreenCast, StreamFormat, VideoCapture, VideoSink};
use cast_core::clock::Spoken;

use crate::stats::lock;
use cast_core::{
    fourcc, monotonic_ns, tr, trf, AudioTimeline, EncoderKind, Format, MediaClock, Pauses, Placement, Rect, Source, TextureFrame, VideoCodec,
    VideoFrame,
};
use cast_encode::opus::{OpusEncoder, FRAME_SAMPLES};
use cast_encode::{EncodedFrame, EncoderInfo, GlContext, Settings, VideoEncoder};
use cast_mux::{avc, AudioTrack, Summary, VideoTrack, Writer};
use serde::{Deserialize, Serialize};

use crate::stats::{self, Counters, MicSignal, Nvml, OutputCounters, OutputStatus, Status};

/// Called (from the writer thread) the moment a recording fails for good, with why.
pub type FailNotify = Arc<dyn Fn(String) + Send + Sync>;

/// Why a start failed: the request or the output file (the person's side: validation, path, permission), or the
/// environment (the encoder, the compositor, the start timeout), which a retry of the same request may get past.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StartError {
    pub message: String,
    /// Failed after the output file was opened, for reasons outside the request.
    pub environment: bool,
}

impl StartError {
    pub fn request(message: impl Into<String>) -> Self {
        StartError { message: message.into(), environment: false }
    }

    pub fn environment(message: impl Into<String>) -> Self {
        StartError { message: message.into(), environment: true }
    }
}

/// A sound to record: the default device, a named one, or none.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(untagged)]
pub enum AudioChoice {
    #[default]
    Default,
    Named(String),
    #[serde(skip)]
    Off,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct RecordOptions {
    pub source: Source,
    pub path: PathBuf,
    #[serde(default)]
    pub encoder: Option<EncoderKind>,
    #[serde(default = "default_codec")]
    pub codec: VideoCodec,
    #[serde(default = "default_fps")]
    pub fps: u32,
    #[serde(default)]
    pub bitrate_kbps: u32,
    #[serde(default)]
    pub desktop_audio: Option<AudioChoice>,
    #[serde(default)]
    pub mic: Option<AudioChoice>,
    /// The programs whose sound is recorded each on a track of its own (what each plays, every stream of it), at most
    /// [`MAX_APP_SOUNDS`].
    #[serde(default)]
    pub app_audio: Vec<cast_capture::AppSound>,
    /// The compositor's session bus (None: this process's session bus).
    #[serde(default)]
    pub dbus_address: Option<String>,
    #[serde(default = "default_cursor")]
    pub cursor: bool,
    /// Replace an existing recording of ours at `path` (never any other file; see `cast_mux::open_output`).
    #[serde(default)]
    pub overwrite: bool,
    /// Seconds kept in memory for saving a clip (`record.replay`); 0: no replay buffer.
    #[serde(default)]
    pub replay_s: u32,
    /// Each sound also in a file of its own next to the recording (`<name> · ISO <sound>.mp4`).
    #[serde(default)]
    pub iso_audio: bool,
    /// Where the live picture goes (the daemon's region for the person's app); never from a request.
    #[serde(skip)]
    pub preview: Option<Arc<cast_core::preview::Shared>>,
    /// Several sources at once, composed on the GPU (`source` alone when none).
    #[serde(default)]
    pub scene: Option<crate::scene::Scene>,
    /// The scenes this recording may switch to (`scene.switch`): their sources are approved with it.
    #[serde(default)]
    pub collection: Vec<crate::scene::Scene>,
    /// The windows as approved: (id, app). A window is captured only while it is still that app's.
    #[serde(skip)]
    pub approved_windows: Vec<(u64, String)>,
    /// The cameras as approved: (node name, serial). A camera is captured only as that very node.
    #[serde(skip)]
    pub approved_cameras: Vec<(String, u64)>,
    /// The person named the window in this very process (`kalango-cast record --window`): with no approved app, the
    /// window is held to the app that has it when its capture starts. Never from a request: the service always holds
    /// a window to the app the person approved ([`RecordOptions::approved_windows`]), and a window with neither is
    /// refused.
    #[serde(skip)]
    pub window_named_here: bool,
    /// Who is told at once that a scene's source was lost (the recording goes on); never from a request.
    #[serde(skip)]
    pub on_lost: Option<crate::scene::LostNotify>,
    /// The formats recorded at once, the scene's own (16:9) first: 9:16 and 1:1 each go to a file of its own next to
    /// the recording ([`RecordOptions::format_paths`]), drawn from the same captures (a scene recording only).
    #[serde(default)]
    pub formats: Vec<Format>,
    /// The named sink's and source's `object.serial`, which the service resolves before it asks and again before it
    /// starts (never from a request): the capture takes that very device, and never falls back to the default one.
    #[serde(skip)]
    pub desktop_serial: Option<String>,
    #[serde(skip)]
    pub mic_serial: Option<String>,
    /// The computer's sound named is a virtual device (a mix, a loopback): it may carry a microphone (said to the person).
    #[serde(skip)]
    pub desktop_virtual: bool,
    /// What is muted (`audio.mute`), shared with the service: a recording still starting is muted from its first sample.
    #[serde(skip)]
    pub mutes: MuteSwitch,
}

/// What a recording has muted (`audio.mute`): the computer's sound and the microphone, read by the sound thread (an atomic
/// each) and set by the service, also while the recording is still starting. The microphone's is what closes the gate on
/// what is said ([`crate::speech`]), which reads it here: the sound and the captions are never muted apart.
#[derive(Clone, Default)]
pub struct MuteSwitch(Arc<Mutes>);

/// Nothing of it: a request is told from another by how it prints ([`RecordOptions`]), and what is muted captures less,
/// never more: the same request to the person, muted or not.
impl std::fmt::Debug for MuteSwitch {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("MuteSwitch")
    }
}

#[derive(Default)]
struct Mutes {
    desktop: AtomicBool,
    mic: AtomicBool,
    /// Since when the microphone is muted (CLOCK_MONOTONIC ns; 0: it is not), and when its last mute ended (0: never).
    mic_since: AtomicU64,
    mic_back: AtomicU64,
    /// What a mute of the microphone does besides ([`MuteSwitch::on_mic_muted`]); held while one is set (one at a time).
    hush: Mutex<Option<Box<dyn Fn() + Send>>>,
}

impl MuteSwitch {
    /// Mutes (`true`) or unmutes each sound (`None`: as it is): what is muted now (the computer's sound, the microphone).
    pub fn set(&self, desktop: Option<bool>, mic: Option<bool>) -> (bool, bool) {
        if let Some(on) = desktop {
            self.0.desktop.store(on, Ordering::Release);
        }
        if let Some(on) = mic {
            self.set_mic(on, monotonic_ns);
        }
        self.now()
    }

    /// Mutes or unmutes the microphone, the time from `now`. The gate closes before the first silent sample and opens after
    /// the last one; muted, what was said goes off the air before this returns.
    pub(crate) fn set_mic(&self, on: bool, now: impl Fn() -> u64) {
        let hush = lock(&self.0.hush);
        if on == self.is_muted(false) {
            return;
        }
        if on {
            self.0.mic_since.store(now().max(1), Ordering::Release);
            self.0.mic.store(true, Ordering::Release);
            if let Some(f) = hush.as_ref() {
                f();
            }
        } else {
            self.0.mic.store(false, Ordering::Release);
            // (since when first: whoever sees it not muted any more sees since when)
            self.0.mic_back.store(now().max(1), Ordering::Release);
            self.0.mic_since.store(0, Ordering::Release);
        }
    }

    /// `f` runs at each mute of the microphone, before it is answered (the recording's: what was said goes off the air),
    /// and now if it is muted already.
    pub(crate) fn on_mic_muted(&self, f: impl Fn() + Send + 'static) {
        let mut hush = lock(&self.0.hush);
        if self.is_muted(false) {
            f();
        }
        *hush = Some(Box::new(f));
    }

    /// What is muted now: (the computer's sound, the microphone).
    pub fn now(&self) -> (bool, bool) {
        (self.is_muted(true), self.is_muted(false))
    }

    fn is_muted(&self, desktop: bool) -> bool {
        let flag = if desktop { &self.0.desktop } else { &self.0.mic };
        flag.load(Ordering::Acquire)
    }

    /// Since when the microphone is muted (CLOCK_MONOTONIC ns; None: it is not).
    pub fn mic_muted_since(&self) -> Option<u64> {
        Some(self.0.mic_since.load(Ordering::Acquire)).filter(|t| *t > 0)
    }

    /// When the microphone's last mute ended (CLOCK_MONOTONIC ns; 0: never muted).
    pub fn mic_back(&self) -> u64 {
        self.0.mic_back.load(Ordering::Acquire)
    }
}

/// What a recording with these sound `targets` captures: (the computer's sound, the microphone); nothing when its sound
/// did not start.
fn captures_of(targets: &[(AudioTarget, String)], started: bool) -> (bool, bool) {
    let desktop = targets.iter().any(|(t, _)| matches!(t, AudioTarget::Desktop { .. }));
    let mic = targets.iter().any(|(t, _)| matches!(t, AudioTarget::Mic { .. }));
    (started && desktop, started && mic)
}

/// Whether a sound is muted with the computer's (`audio.mute`, the panic key): all but the microphone's, so a program's and
/// a media file's too.
fn is_computer_sound(target: &AudioTarget) -> bool {
    !matches!(target, AudioTarget::Mic { .. })
}

/// At most this many programs' sounds in a recording (each a track of its own).
pub const MAX_APP_SOUNDS: usize = 4;

/// The longest replay buffer, seconds.
pub const MAX_REPLAY_S: u32 = 600;

/// Never more than this many sources of a scene are recorded each in a file of its own (video ISO): each is one more
/// encoder of the recording's size on the GPU, on the compositor's thread (see [`max_video_iso`]).
pub const MAX_VIDEO_ISO: usize = 3;

/// The most sources a scene recording at `fps` frames a second on a `canvas`, with `extra` other formats (9:16, 1:1),
/// records each alone (video ISO) without losing frames of the recording. Measured on an RTX 3090 (NVENC, 1080p60 media
/// sources, 2026-12-10): the encoders run on the compositor's thread, 3 to 4 ms each a frame at 1080p, and a media file
/// alone is decoded at the canvas's size. At 60 fps four 1080p encodes a frame kept up (the recording, its 9:16 file and
/// two sources alone: no frame lost); five did not (two alone with 9:16 and 1:1: 5 % lost), nor three sources alone
/// (4 to 8 % lost); at 30 fps three alone kept up. So: what four 1080p60 encodes a second come to, at most two alone
/// above 30 fps and [`MAX_VIDEO_ISO`] at 30 or less.
pub fn max_video_iso(fps: u32, canvas: (u32, u32), extra: usize) -> usize {
    const BUDGET: u64 = 4 * 1920 * 1080 * 60;
    let per = u64::from(canvas.0.max(1)) * u64::from(canvas.1.max(1)) * u64::from(fps.max(1));
    let encodes = usize::try_from(BUDGET / per).unwrap_or(usize::MAX);
    encodes.saturating_sub(1 + extra).min(if fps <= 30 { MAX_VIDEO_ISO } else { 2 })
}

fn default_codec() -> VideoCodec {
    VideoCodec::H264
}

fn default_fps() -> u32 {
    60
}

fn default_cursor() -> bool {
    true
}

pub const MIN_FPS: u32 = 1;
pub const MAX_FPS: u32 = 240;
pub const MAX_BITRATE_KBPS: u32 = 500_000;

impl RecordOptions {
    pub fn new(source: Source, path: PathBuf) -> Self {
        RecordOptions {
            source,
            path,
            encoder: None,
            codec: VideoCodec::H264,
            fps: 60,
            bitrate_kbps: 0,
            desktop_audio: Some(AudioChoice::Default),
            mic: Some(AudioChoice::Default),
            app_audio: Vec::new(),
            dbus_address: None,
            cursor: true,
            overwrite: false,
            replay_s: 0,
            iso_audio: false,
            preview: None,
            scene: None,
            collection: Vec::new(),
            approved_windows: Vec::new(),
            approved_cameras: Vec::new(),
            window_named_here: false,
            on_lost: None,
            formats: vec![Format::Landscape],
            desktop_serial: None,
            mic_serial: None,
            desktop_virtual: false,
            mutes: MuteSwitch::default(),
        }
    }

    /// The formats recorded besides the main one, in [`Format::ALL`]'s order.
    pub fn extra_formats(&self) -> Vec<Format> {
        Format::ALL.into_iter().filter(|f| *f != Format::Landscape && self.formats.contains(f)).collect()
    }

    /// Every format recorded, as a set (the main one always in it).
    pub fn format_set(&self) -> cast_core::FormatSet {
        self.formats.iter().fold(Format::Landscape.bit(), |s, f| s | f.bit())
    }

    /// The file of each format recorded besides the main one, next to the recording (`<name> · 9x16.mp4`, as the
    /// recording's other files are named: `<name> · ISO microfone.mp4`, `<name> · replay …`).
    pub fn format_paths(&self) -> Vec<(Format, PathBuf)> {
        let stem = self.path.file_stem().map(|s| s.to_string_lossy().to_string()).unwrap_or_default();
        self.extra_formats().into_iter().map(|f| (f, self.path.with_file_name(format!("{stem} · {}.mp4", f.file_tag())))).collect()
    }

    /// The files of the ISO sound tracks, one per sound of `names` (empty without `iso_audio`).
    pub fn iso_paths(&self, names: &[String]) -> Vec<PathBuf> {
        if !self.iso_audio {
            return Vec::new();
        }
        let stem = self.path.file_stem().map(|s| s.to_string_lossy().to_string()).unwrap_or_default();
        names.iter().map(|n| self.path.with_file_name(format!("{stem} · ISO {}.mp4", n.to_lowercase()))).collect()
    }

    /// The sources a scene recording with ISO on (`iso_audio`) also records each alone in a file of its own, next to the
    /// recording (`<name> · ISO tela DP-1.mp4`): every screen, area, window, camera and media file its scenes show, each
    /// once (a picture is no video source), with its name, drawn as its layers let it show ([`IsoSource::of`]). None
    /// without ISO or a scene (one source recorded alone is the recording itself). And why one is not (a source no one
    /// cut of could hide what each of its layers hides), or none is (more than [`max_video_iso`]; the sound's ISO files
    /// are still written).
    ///
    /// [`IsoSource::of`]: crate::scene::IsoSource::of
    pub fn video_isos(&self) -> (Vec<(crate::scene::IsoSource, String, PathBuf)>, Option<String>) {
        let Some(scene) = self.scene.as_ref().filter(|_| self.iso_audio) else { return (Vec::new(), None) };
        let layers: Vec<&crate::scene::Layer> = std::iter::once(scene).chain(self.collection.iter()).flat_map(|s| s.layers.iter()).collect();
        let mut sources: Vec<&Source> = Vec::new();
        for l in &layers {
            if !matches!(l.source, Source::Image { .. }) && !sources.contains(&&l.source) {
                sources.push(&l.source);
            }
        }
        let formats: Vec<Format> = std::iter::once(Format::Landscape).chain(self.extra_formats()).collect();
        let stem = self.path.file_stem().map(|s| s.to_string_lossy().to_string()).unwrap_or_default();
        let mut cameras = 0;
        let mut names: Vec<String> = Vec::new();
        let mut out = Vec::with_capacity(sources.len());
        let mut refused: Vec<String> = Vec::new();
        for source in sources {
            let name = match source {
                Source::Monitor { connector } => trf("screen {name}", &[("name", connector.clone())]),
                Source::Area { connector, width, height, .. } => {
                    trf("area {w}×{h} of {name}", &[("w", width.to_string()), ("h", height.to_string()), ("name", connector.clone())])
                }
                Source::Window { id } => match self.approved_windows.iter().find(|(w, _)| w == id) {
                    Some((_, app)) => trf("window {name}", &[("name", app.clone())]),
                    None => trf("window {name}", &[("name", id.to_string())]),
                },
                Source::Camera { .. } => {
                    cameras += 1;
                    trf("camera {n}", &[("n", cameras.to_string())])
                }
                Source::Media { path, .. } => {
                    trf("media {name}", &[("name", path.file_stem().map(|s| s.to_string_lossy().to_string()).unwrap_or_default())])
                }
                Source::Image { .. } => continue,
            };
            // (a name a file can have, and each once: two files of one name in two folders are "mídia aula" and "mídia aula 2")
            let name: String = name.chars().map(|c| if c == '/' || c.is_control() { '_' } else { c }).collect();
            let mut unique = name.clone();
            let mut n = 1;
            while names.contains(&unique) {
                n += 1;
                unique = format!("{name} {n}");
            }
            names.push(unique.clone());
            let of: Vec<&crate::scene::Layer> = layers.iter().copied().filter(|l| &l.source == source).collect();
            match crate::scene::IsoSource::of(source, &of, &formats, (scene.width, scene.height)) {
                Ok(iso) => {
                    let path = self.path.with_file_name(format!("{stem} · ISO {unique}.mp4"));
                    out.push((iso, unique, path));
                }
                Err(why) => refused.push(trf("{source} is not recorded alone: {why}", &[("source", unique), ("why", tr(why).into())])),
            }
        }
        let max = max_video_iso(self.fps, (scene.width, scene.height), self.extra_formats().len());
        if out.len() > max {
            let why = if max == 0 {
                tr("At this size, rate and formats the GPU's encoder has no room for a source alone without losing frames of the recording: none is recorded in a file of its own (the sound's ISO files are)").to_string()
            } else {
                trf(
                    "The scenes have {n} video sources: at this size, rate and formats at most {max} are recorded each in a file of its own without losing frames of the recording, so none is (the sound's ISO files are)",
                    &[("n", out.len().to_string()), ("max", max.to_string())],
                )
            };
            return (Vec::new(), Some(why));
        }
        (out, (!refused.is_empty()).then(|| refused.join("; ")))
    }

    /// Brings numbers into the range the encoders and the muxer take, whoever filled them (the RPC and the command
    /// line share these limits).
    pub fn normalize(&mut self) {
        self.fps = self.fps.clamp(MIN_FPS, MAX_FPS);
        self.bitrate_kbps = self.bitrate_kbps.min(MAX_BITRATE_KBPS);
        self.replay_s = self.replay_s.min(MAX_REPLAY_S);
    }

    /// The media files the scenes it may show play (each once, however its path is spelled: no "/./", no "//"): their
    /// sound is recorded with it.
    pub fn media_files(&self) -> Vec<PathBuf> {
        let mut files: Vec<PathBuf> = Vec::new();
        for l in self.scene.iter().chain(self.collection.iter()).flat_map(|s| s.layers.iter()) {
            if let Source::Media { path, .. } = &l.source {
                let path: PathBuf = path.components().collect();
                if !files.contains(&path) {
                    files.push(path);
                }
            }
        }
        files
    }

    /// The sounds captured, each with its track's name (translated: the ISO files are named after it).
    fn audio_targets(&self) -> Vec<(AudioTarget, String)> {
        let mut t = Vec::new();
        // a named device by its serial when the service resolved it (that very node), else by its name; either way that
        // device only (the capture never falls back to the default one)
        let named = |c: &AudioChoice, serial: &Option<String>| match c {
            AudioChoice::Named(n) => Some(serial.clone().unwrap_or_else(|| n.clone())),
            _ => None,
        };
        if let Some(c) = self.desktop_audio.as_ref().filter(|c| **c != AudioChoice::Off) {
            t.push((AudioTarget::Desktop { sink: named(c, &self.desktop_serial) }, tr("Desktop").to_string()));
        }
        if let Some(c) = self.mic.as_ref().filter(|c| **c != AudioChoice::Off) {
            t.push((AudioTarget::Mic { source: named(c, &self.mic_serial) }, tr("Microphone").to_string()));
        }
        // each media file of the scenes: its sound on a track named after it (silent when it has none)
        for path in self.media_files() {
            let stem = path.file_stem().map_or_else(|| path.to_string_lossy(), |n| n.to_string_lossy());
            let name: String = stem.chars().map(|c| if c.is_control() { '_' } else { c }).take(40).collect();
            t.push((AudioTarget::Media { path: path.to_string_lossy().into_owned() }, trf("Sound of {app}", &[("app", name)])));
        }
        // each program's sound: a track named after it (its ISO file too: no folder sign in it)
        for app in self.app_audio.iter().take(MAX_APP_SOUNDS) {
            let label: String = app.label().chars().map(|c| if c == '/' || c.is_control() { '_' } else { c }).take(40).collect();
            t.push((AudioTarget::App { app: app.clone() }, trf("Sound of {app}", &[("app", label)])));
        }
        t
    }
}

/// The recording's markers, and whether its file is at its name yet. A replacement is not until its first fragment is on
/// disk: until then the markers stay in memory, so the old recording's chapters are never overwritten by a new one that
/// may still fail; when it takes the old one's place, its markers (or none: the old file's go) are written for it.
/// They are written by a thread of their own: a disk that does not finish anything holds a mark's answer a while at
/// most (round 34: a sync held the daemon's lock, and every call with it). Each change makes a new generation of the
/// list; the writer, woken, always writes the list as it is NOW (never a copy handed to it: round 36, two marks at once
/// could hand their copies in the wrong order, and the older one, written last, lost the newer marker), and says the
/// generation it wrote. A mark waits for its generation (or a newer one); the end has the newest written and waits for
/// it.
pub(crate) struct MarkerBook {
    /// The markers, whether the file is at its name, and the list's generation.
    state: Arc<Mutex<Book>>,
    path: PathBuf,
    /// The recording file's inode (the markers carry it; None: unknown, markers cannot be saved).
    ino: Option<u64>,
    /// The writer's wake-up (started at the first write).
    writer: Mutex<Option<Sender<()>>>,
    /// The last generation written and how it went.
    written: Arc<Written>,
    /// The captions burned into the pictures, noted next to the recording with the same name and file.
    burned: Arc<crate::burned::BurnLog>,
    /// Test seam: while set, the writer does not write (a disk that does not finish anything).
    #[cfg(test)]
    stuck: Arc<AtomicBool>,
}

/// The markers as they are: the list, whether the recording is at its name, and the list's generation (one more at
/// each change).
#[derive(Default)]
struct Book {
    list: Vec<cast_core::markers::Marker>,
    placed: bool,
    generation: u64,
}

/// The last generation of the markers written and how it went; signalled at each.
type Written = (Mutex<(u64, Result<(), String>)>, std::sync::Condvar);

/// How long the end waits for the captions burned into the pictures to be noted on disk, at most (a stuck disk does not
/// hold the end of the recording).
const BURNED_FLUSH: std::time::Duration = std::time::Duration::from_secs(2);

/// How long a mark waits for its markers to be written before it answers (kept in memory meanwhile, written when the
/// disk finishes, and with the file at its end).
const MARK_WAIT: std::time::Duration = std::time::Duration::from_secs(1);

impl MarkerBook {
    fn new(path: PathBuf, ino: Option<u64>, placed: bool) -> MarkerBook {
        MarkerBook {
            state: Arc::new(Mutex::new(Book { placed, ..Book::default() })),
            burned: Arc::new(crate::burned::BurnLog::new(path.clone(), ino, placed)),
            path,
            ino,
            writer: Mutex::new(None),
            written: Arc::new((Mutex::new((0, Ok(()))), std::sync::Condvar::new())),
            #[cfg(test)]
            stuck: Arc::new(AtomicBool::new(false)),
        }
    }

    fn list(&self) -> Vec<cast_core::markers::Marker> {
        lock(&self.state).list.clone()
    }

    /// Wakes the writer (started the first time): it writes the list as it is then.
    fn wake(&self) -> Result<(), String> {
        let mut w = lock(&self.writer);
        if w.is_none() {
            let (tx, rx) = mpsc::channel::<()>();
            let (path, ino, state, written) = (self.path.clone(), self.ino, self.state.clone(), self.written.clone());
            #[cfg(test)]
            let stuck = self.stuck.clone();
            std::thread::Builder::new()
                .name("cast-markers".into())
                .spawn(move || {
                    while rx.recv().is_ok() {
                        #[cfg(test)]
                        while stuck.load(Ordering::SeqCst) {
                            std::thread::sleep(std::time::Duration::from_millis(2));
                        }
                        // the wake-ups meanwhile are this one: the list as it is now holds all they were for
                        while rx.try_recv().is_ok() {}
                        // the list and its generation in one take: a mark between two takes would be confirmed (its
                        // generation said written) without being in the list written
                        let (generation, list) = {
                            let b = lock(&state);
                            (b.generation, b.list.clone())
                        };
                        let r = match (list.is_empty(), ino) {
                            // none (the recording took an old one's place with none): the old file's go
                            (true, _) => {
                                cast_core::markers::forget(&path);
                                Ok(())
                            }
                            (false, Some(ino)) => cast_core::markers::write(&path, ino, &list),
                            (false, None) => Err(std::io::Error::other(tr("the recording's file is not known"))),
                        }
                        .map_err(|e| format!("{}: {e}", tr("The markers could not be saved")));
                        *lock(&written.0) = (generation, r);
                        written.1.notify_all();
                    }
                })
                .map_err(|e| format!("{}: {e}", tr("The markers could not be saved")))?;
            *w = Some(tx);
        }
        w.as_ref().map(|tx| tx.send(())).transpose().map_err(|_| tr("The markers could not be saved").to_string())?;
        Ok(())
    }

    /// Adds `m` in memory: the list's generation to save (None: not to be saved yet, the recording not at its name).
    fn push(&self, m: cast_core::markers::Marker) -> Result<Option<u64>, String> {
        use cast_core::markers::MAX_MARKERS;
        let mut b = lock(&self.state);
        if b.list.len() >= MAX_MARKERS {
            return Err(trf("A recording keeps at most {n} markers", &[("n", MAX_MARKERS.to_string())]));
        }
        b.list.push(m);
        b.generation += 1;
        Ok(b.placed.then_some(b.generation))
    }

    /// [`MarkerBook::push`], then [`MarkerBook::save`].
    #[cfg(test)]
    fn add(&self, m: cast_core::markers::Marker) -> Result<(), String> {
        self.push(m)?.map_or(Ok(()), |g| self.save(g))
    }

    /// Has the list written (generation `generation`, or a newer one) and waits a while for it: what writing it said,
    /// if it is done by then.
    fn save(&self, generation: u64) -> Result<(), String> {
        if self.ino.is_none() {
            return Err(tr("The markers could not be saved").to_string());
        }
        self.wake()?;
        // what writing it said, if it is done in a moment; otherwise it is kept and written when the disk finishes
        let g = lock(&self.written.0);
        let (g, _) = self.written.1.wait_timeout_while(g, MARK_WAIT, |w| w.0 < generation).unwrap_or_else(|e| e.into_inner());
        if g.0 >= generation {
            return g.1.clone();
        }
        Ok(())
    }

    /// Has the list as it is now written, and waits for it (the end of the recording, on the thread that finishes its
    /// file: the markers are on disk when it is). By construction: the newest generation itself, never a number kept
    /// beside it (round 36: the end waited for what was handed over, which could be an older list). Nothing to write
    /// while the recording is not at its name (its markers stay in memory for [`MarkerBook::write_for`]).
    fn flush(&self) {
        self.burned.flush(BURNED_FLUSH);
        let (placed, generation) = {
            let b = lock(&self.state);
            (b.placed, b.generation)
        };
        if !placed || lock(&self.written.0).0 >= generation || self.wake().is_err() {
            return;
        }
        let g = lock(&self.written.0);
        drop(self.written.1.wait_while(g, |w| w.0 < generation));
    }

    /// The markers written for a recording kept under another name (a replacement that did not take the old one's place).
    fn write_for(&self, kept: &std::path::Path) {
        use std::os::unix::fs::MetadataExt;
        self.burned.write_for(kept);
        let list = self.list();
        if let (false, Ok(meta)) = (list.is_empty(), std::fs::metadata(kept)) {
            let _ = cast_core::markers::write(kept, meta.ino(), &list);
        }
    }

    /// Takes back the marker at `at_s` with `label` in memory (the Director's undo): None when there is none; else the
    /// list's generation to save (None: not to be saved yet, the recording not at its name).
    fn take_back(&self, at_s: f64, label: &str) -> Option<Option<u64>> {
        let mut b = lock(&self.state);
        let i = b.list.iter().position(|m| (m.at_s - at_s).abs() < 0.001 && m.label == label)?;
        b.list.remove(i);
        b.generation += 1;
        Some(b.placed.then_some(b.generation))
    }

    /// [`MarkerBook::take_back`], then [`MarkerBook::save`]: false when there was none.
    #[cfg(test)]
    fn remove(&self, at_s: f64, label: &str) -> Result<bool, String> {
        match self.take_back(at_s, label) {
            None => Ok(false),
            Some(generation) => generation.map_or(Ok(()), |g| self.save(g)).map(|()| true),
        }
    }

    /// The recording is now at its name: its markers are written for it, or the old file's go (by the writer, in
    /// order with the marks after it).
    fn placed(&self) {
        {
            let mut b = lock(&self.state);
            b.placed = true;
            b.generation += 1;
        }
        let _ = self.wake();
        self.burned.placed();
    }
}

/// Buffers cycle between the encode/audio threads and the mux thread instead of being allocated per packet.
struct Pool<T = u8> {
    take: Receiver<Vec<T>>,
    capacity: usize,
}

/// The buffers a pool keeps for use again (more coming back at once are freed). A bounded channel: giving one back
/// never allocates (an unbounded one allocates a block of slots every 31 messages).
const POOL_KEEP: usize = 64;

impl<T> Pool<T> {
    /// A pool and the sender that gives buffers back to it (`try_send`: a full pool frees the buffer).
    fn new(capacity: usize) -> (Pool<T>, SyncSender<Vec<T>>) {
        let (tx, rx) = mpsc::sync_channel(POOL_KEEP);
        (Pool { take: rx, capacity }, tx)
    }

    fn get(&self) -> Vec<T> {
        self.take.try_recv().unwrap_or_else(|_| Vec::with_capacity(self.capacity))
    }
}

enum MuxMsg {
    /// The other video files' tracks (other formats, sources alone), in the order of their files (None: its encoder
    /// could not open, its file goes); comes just before `Start`.
    Formats(Vec<Option<VideoTrack>>),
    /// A frame of another video file (`k`: its place among them).
    FormatVideo {
        k: usize,
        data: Vec<u8>,
        pts_ns: u64,
        key: bool,
    },
    /// The video track is known (the encoder opened): create the file.
    Start(VideoTrack),
    Video {
        data: Vec<u8>,
        pts_ns: u64,
        key: bool,
        arrived_ns: u64,
    },
    Audio {
        track: usize,
        data: Vec<u8>,
        pts_ns: u64,
    },
    /// The live starts (its tap and a pool for the FLV bodies) or ends (None).
    Live(Option<LiveTap>),
    /// The media time the recording was stopped at (the last picture lasts until it).
    EndAt(u64),
    Finish,
    /// A start that was cancelled: nothing it recorded is kept or put in place (the old recording stays as it was).
    Discard,
}

/// The gate of a replacement: closed until the start is published.
fn closed_gate() -> Arc<AtomicBool> {
    Arc::new(AtomicBool::new(false))
}

/// How often [`watch_running`] looks.
const RUN_TICK: std::time::Duration = std::time::Duration::from_millis(200);

/// Watches that the recording's process runs ([`Pauses::running_at`] each [`RUN_TICK`]): time it did not run (SIGSTOP,
/// a freeze, the machine asleep) is taken off the recording's media time, so its duration says what was recorded (a
/// service frozen 40 s and then stopped was a file claiming 70 s with 38 s of pictures). Ends with the recording.
fn watch_running(pauses: std::sync::Weak<Pauses>) {
    if let Some(p) = pauses.upgrade() {
        p.running_at(monotonic_ns(), RUN_TICK.as_nanos() as u64);
    }
    let _ = std::thread::Builder::new().name("cast-running".into()).spawn(move || loop {
        std::thread::sleep(RUN_TICK);
        let Some(p) = pauses.upgrade() else { return };
        p.running_at(monotonic_ns(), RUN_TICK.as_nanos() as u64);
    });
}

/// A recording's pauses, with the watch that takes off the time its process does not run ([`watch_running`]).
fn watched_pauses() -> Arc<Pauses> {
    let pauses = Arc::new(Pauses::default());
    watch_running(Arc::downgrade(&pauses));
    pauses
}

/// The media time a recording stopped at: now, or the start of the pause it is in (the last picture lasts until then).
fn stop_time(pauses: &Pauses, clock: &MediaClock) -> u64 {
    // a freeze just before the stop (SIGSTOP, then SIGTERM) is seen now, before the end is set
    pauses.running_at(monotonic_ns(), RUN_TICK.as_nanos() as u64);
    pauses.media_now(clock).max(0) as u64
}

/// The writer's end: the media time it was stopped at (the last picture lasts until it), then the file is finished.
/// First of all, `released`: nobody records into its files any more, so that held in a sync by their disk from now on
/// they count in its limit ([`MuxExtras::released`]).
fn finish_at(
    mux_tx: &SyncSender<MuxMsg>,
    end_ns: u64,
    mux: Option<JoinHandle<Result<Summary, String>>>,
    released: &AtomicBool,
) -> Result<Summary, String> {
    released.store(true, Ordering::SeqCst);
    let _ = mux_tx.send(MuxMsg::EndAt(end_ns));
    let _ = mux_tx.send(MuxMsg::Finish);
    mux.map(|m| m.join().unwrap_or_else(|_| Err("mux thread panicked".into()))).unwrap_or(Err(String::new()))
}

/// What a cancelled start created goes: the new file it opened at its name, or the hidden replacement (the old
/// recording at that name is never touched). Only while it is still the file opened (`f`).
fn undo_files(f: &std::fs::File, path: &std::path::Path, replacement: Option<&std::path::Path>) {
    match replacement {
        Some(tmp) => {
            cast_mux::remove_if_ours(f, tmp);
        }
        None => {
            cast_mux::remove_if_ours(f, path);
        }
    }
}

/// When the file at `path` is still the one written (`f`) after the writer failed, what was recorded is there but
/// unfinished: said so, with what finishes it.
fn unfinished_at_its_name(why: &str, f: &std::fs::File, path: &std::path::Path) -> Option<String> {
    use std::os::unix::fs::MetadataExt;
    let (m, there) = (f.metadata().ok()?, std::fs::symlink_metadata(path).ok()?);
    (there.is_file() && there.ino() == m.ino() && there.dev() == m.dev()).then(|| {
        trf(
            "{why}: what was recorded is in {path}, unfinished; finish it with: kalango-cast recover -- {quoted} (the app also does, when the file is in its recordings folder)",
            // the name as shown, escaped; and as one inert shell word in the command the person may paste (a name with
            // $(…), quotes, `;` or a newline never runs anything nor breaks the command onto a second line)
            &[
                ("why", why.to_string()),
                ("path", cast_core::text::escape_unsafe(&path.display().to_string())),
                ("quoted", cast_core::text::shell_quote(&path.to_string_lossy())),
            ],
        )
    })
}
/// What a recording whose writer gave up (`why`) says when its file (`f`: the recorder's own hold on it, the recording
/// lock with it) is still at its name `path`: finished in place ([`finished_in_place`]) when it can be, else how to
/// finish it ([`unfinished_at_its_name`]); None when what is at the name is another file. The hold goes first: finishing
/// takes the lock (held, it waited 2 s and left the file unfinished, F7 in the lab).
fn finish_after_failure(why: &str, f: std::fs::File, path: &std::path::Path) -> Option<String> {
    let said = unfinished_at_its_name(why, &f, path)?;
    drop(f);
    Some(finished_in_place(why, path).unwrap_or(said))
}

/// The recording at `path`, which its writer gave up on (`why`), finished in place as `kalango-cast recover` does (its
/// torn end kept in `.recuperação` beside it): what is said then. None when it cannot be (no room even for that, or its
/// writer's last write still holds it): then [`unfinished_at_its_name`] says how to finish it. F7: a file size limit
/// (`ulimit -f`) killed the service without a word; told now, the file stops where the limit is and opens.
fn finished_in_place(why: &str, path: &std::path::Path) -> Option<String> {
    let keep = path.parent()?.join(".recuperação");
    // (the writer's last write, given up, may hold the file a moment longer)
    for _ in 0..20 {
        match cast_mux::recover::finish_interrupted(path, &keep) {
            Ok(r) => {
                return Some(trf(
                    "{why}: the recording stopped there; what was recorded ({seconds} s) is finished and opens: {path}",
                    &[
                        ("why", why.to_string()),
                        ("seconds", format!("{:.1}", r.duration_s)),
                        ("path", cast_core::text::escape_unsafe(&path.display().to_string())),
                    ],
                ));
            }
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => std::thread::sleep(std::time::Duration::from_millis(100)),
            Err(e) => {
                eprintln!("{}: {}", tr("The recording could not be finished in place"), cast_core::text::humane(&e.to_string()));
                return None;
            }
        }
    }
    None
}

/// Where the mux thread hands the live its frames.
struct LiveTap {
    tx: SyncSender<crate::live::LiveIn>,
    pool: Pool<u8>,
    /// Gives a body the live had no room for back to the pool (never a new allocation per frame).
    recycle: SyncSender<Vec<u8>>,
    fps: u32,
    kbps: u32,
    /// The media time the live began: a frame from before it (still being encoded then, the captions on it) is not its.
    from_ns: u64,
}

impl LiveTap {
    fn header(&self, video: &VideoTrack) {
        let h = crate::live::LiveIn::Header { avcc: video.config.clone(), width: video.width, height: video.height, fps: self.fps, kbps: self.kbps };
        let _ = self.tx.try_send(h);
    }
}

/// The live's sound tap (shared with the sound thread): where 20 ms frames go and the pool they come from.
type LiveSound = Arc<Mutex<Option<LiveSoundTap>>>;

/// The live's sound tap: where the 20 ms go, the pool they come from, and the way back to it when the live had no room.
struct LiveSoundTap {
    tx: SyncSender<crate::live::LiveIn>,
    pool: Pool<f32>,
    recycle: SyncSender<Vec<f32>>,
}

/// Hands `msg` to the live without waiting; a buffer it had no room for goes back to its pool.
fn offer_live(
    tx: &SyncSender<crate::live::LiveIn>,
    msg: crate::live::LiveIn,
    video: Option<&SyncSender<Vec<u8>>>,
    sound: Option<&SyncSender<Vec<f32>>>,
) {
    use crate::live::LiveIn;
    if let Err(mpsc::TrySendError::Full(m) | mpsc::TrySendError::Disconnected(m)) = tx.try_send(msg) {
        match m {
            LiveIn::Video { body, .. } => {
                if let Some(v) = video {
                    let _ = v.try_send(body);
                }
            }
            LiveIn::Pcm { pcm, .. } => {
                if let Some(s) = sound {
                    let _ = s.try_send(pcm);
                }
            }
            LiveIn::Header { .. } | LiveIn::Caption { .. } | LiveIn::OwnHeader { .. } | LiveIn::OwnVideo { .. } | LiveIn::OwnFailed { .. } => {}
        }
    }
}

/// Where a marker goes: now, or an earlier moment already recorded (never a negative, future or broken one).
fn mark_moment(now: f64, at_s: Option<f64>) -> Result<f64, String> {
    match at_s {
        None => Ok(now),
        Some(t) if t.is_finite() && (0.0..=now).contains(&t) => Ok(t),
        Some(_) => Err(tr("A marker can only be at a moment already recorded").into()),
    }
}

/// Hands `msg` to the writer without ever waiting (the caller holds the daemon's lock): a writer that is behind says try
/// again.
fn hand_to_writer(mux_tx: &SyncSender<MuxMsg>, msg: MuxMsg) -> Result<(), String> {
    mux_tx.try_send(msg).map_err(|e| match e {
        std::sync::mpsc::TrySendError::Full(_) => tr("The recording is behind on the disk: try again in a moment").into(),
        std::sync::mpsc::TrySendError::Disconnected(_) => tr("The recording is ending").into(),
    })
}

/// Undoes a cancelled start's writer: its live ends, and nothing it recorded is kept.
fn undo_writer(
    live: &Mutex<Option<crate::live::Live>>,
    sound: &LiveSound,
    mux_tx: &SyncSender<MuxMsg>,
    mux: Option<JoinHandle<Result<Summary, String>>>,
) {
    let _ = end_live(live, sound, mux_tx);
    let _ = mux_tx.send(MuxMsg::Discard);
    let _ = mux.map(|m| m.join());
}

/// Ends the live: no more sound or frames go to it, then its connections are shut (bounded: see `Live::stop`).
fn end_live(live: &Mutex<Option<crate::live::Live>>, sound: &LiveSound, mux: &SyncSender<MuxMsg>) -> Option<Vec<crate::live::DestStatus>> {
    *lock(sound) = None;
    let l = lock(live).take()?;
    let _ = mux.try_send(MuxMsg::Live(None));
    Some(l.stop())
}

/// The end of a recording once its capture halted: the live ends with it (bounded: it never holds the file's end), then
/// the writer finishes the file at the time it stopped (now, or the start of its pause). That time is taken first:
/// ending the live may take a moment, and the last picture never lasts through it.
fn finish_recording(
    live: &Mutex<Option<crate::live::Live>>,
    sound: &LiveSound,
    pauses: &Pauses,
    clock: &MediaClock,
    mux_tx: &SyncSender<MuxMsg>,
    mux: Option<JoinHandle<Result<Summary, String>>>,
    released: &AtomicBool,
) -> Result<Summary, String> {
    let end_ns = stop_time(pauses, clock);
    let _ = end_live(live, sound, mux_tx);
    finish_at(mux_tx, end_ns, mux, released)
}

/// A keyframe every 2 s of media time, which is also the MP4 fragment length.
const KEYFRAME_NS: u64 = 2_000_000_000;

/// Is a keyframe due for a frame at `pts_ns`, the last one having been at `last_key_pts_ns`?
fn keyframe_due(last_key_pts_ns: Option<u64>, pts_ns: u64) -> bool {
    last_key_pts_ns.is_none_or(|k| pts_ns >= k + KEYFRAME_NS)
}

/// Hands a message to the writer thread without ever blocking (the capture callbacks must not wait on the disk):
/// false when the queue is full or the writer is gone, and the caller counts a drop.
fn offer(tx: &SyncSender<MuxMsg>, msg: MuxMsg) -> bool {
    tx.try_send(msg).is_ok()
}

/// What the video thread tells the recorder once the encoder is up (or failed).
type Opened = Result<(EncoderInfo, u32, u32), String>;

/// The capture side (video, sound, the compositor's session), shareable so a failed recording's capture can be stopped
/// from another thread without holding anything of the daemon.
/// What gives the video its frames: one source's capture, or a scene's compositor over several.
pub enum VideoInput {
    Single(VideoCapture),
    /// (Boxed: it is much larger than a single capture.)
    Scene(Box<crate::scene::SceneCapture>),
}

impl VideoInput {
    fn stop(self) {
        match self {
            VideoInput::Single(v) => {
                let _ = v.stop();
            }
            VideoInput::Scene(mut s) => s.stop(),
        }
    }

    fn dmabuf(&self) -> bool {
        match self {
            VideoInput::Single(v) => v.counters.dmabuf.load(Ordering::Relaxed),
            VideoInput::Scene(s) => s.dmabuf(),
        }
    }
}

pub struct Capture {
    video: Mutex<Option<VideoInput>>,
    audio: Mutex<Option<AudioCapture>>,
    /// The compositor's stream of a single source (a scene's layers have theirs).
    stream: Mutex<Option<cast_capture::Stream>>,
    halted: std::sync::atomic::AtomicBool,
}

impl Capture {
    /// Stops everything that captures. Safe to repeat and from any thread.
    pub fn halt(&self) {
        if let Some(v) = lock(&self.video).take() {
            v.stop();
        }
        if let Some(a) = lock(&self.audio).take() {
            a.stop();
        }
        if let Some(s) = lock(&self.stream).as_ref() {
            s.stop();
        }
        self.halted.store(true, Ordering::Release);
    }
}

pub struct Recorder {
    /// What is asked of it while it runs (shared: the daemon asks it with no lock held).
    view: Arc<View>,
    /// A handle on the output file we opened (to remove it, by identity, when nothing was recorded).
    output: Option<std::fs::File>,
    mux_tx: SyncSender<MuxMsg>,
    mux: Option<JoinHandle<Result<Summary, String>>>,
    /// Where the file was opened when it replaces an old recording (until its first frame).
    replacement: Option<PathBuf>,
    /// Set when it stops ([`MuxExtras::released`]).
    released: Arc<AtomicBool>,
}

/// A running recording as it is asked about while it runs: its status, a marker, a pause, a copy of its replay
/// buffer. All of it from memory (never the disk nor a driver: docs/GRAVADOR-TEMPO.md item 6), and shared out of the
/// recorder, so the daemon calls it with no lock of its own held (round 36).
pub struct View {
    /// Set once the start is published: only then may a replacement take the old recording's place.
    placeable: Arc<AtomicBool>,
    options: RecordOptions,
    counters: Arc<Counters>,
    capture: Arc<Capture>,
    info: EncoderInfo,
    size: (u32, u32),
    audio_tracks: u32,
    /// How many sound tracks the live has: the mix alone, or none.
    live_tracks: usize,
    /// What it captures: (the computer's sound, the microphone).
    captures: (bool, bool),
    cpu_start: u64,
    /// What a status says that is not in memory (the process's CPU time and memory, the GPU): read by a thread of its
    /// own each second, so a status never touches the filesystem or a driver (it answers at once, whatever the disk
    /// or the driver do: round 36).
    sampled: Arc<Mutex<Sampled>>,
    error: Arc<Mutex<Option<String>>>,
    audio_error: Option<String>,
    markers: Arc<MarkerBook>,
    clock: MediaClock,
    pauses: Arc<Pauses>,
    /// The names of the sound tracks (for the ISO files' paths).
    iso_names: Vec<String>,
    /// The replay buffer (with `replay_s`).
    replay: Option<SharedReplay>,
    /// The live, when on, and its sound tap (shared with the sound thread).
    live: Mutex<Option<crate::live::Live>>,
    live_sound: LiveSound,
    /// Where the live asks the capture's thread for its own encoder's frames (the quality governor).
    live_feed: Arc<crate::live_encoder::FeedSlot>,
    /// A scene recording's sources lost on the way (none for one source: its loss ends the recording).
    lost: crate::scene::LostSources,
    /// The other video files (other formats, sources alone): (what it shows, name, where it is written, a handle on
    /// it), and their counters.
    format_files: Vec<(Shows, PathBuf, PathBuf, Option<std::fs::File>)>,
    format_counters: Vec<Arc<OutputCounters>>,
    /// Why the sources are not recorded each alone with ISO on (too many).
    iso_video_error: Option<String>,
    /// The writer's queue, to hand it the live's tap (never waited on: [`hand_to_writer`]).
    live_mux: SyncSender<MuxMsg>,
    /// What may go out of what is said (the captions on the picture and on the live).
    speech: Arc<crate::speech::SpeechGate>,
}

/// Says how long a step of a recording's start took (to the daemon's log), when `KALANGO_CASTD_TIMING` is set: the start
/// path is measured, not guessed (the consent, the captures opening, the encoder, the first frame).
pub fn timing(what: &str, since: std::time::Instant) {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    if *ON.get_or_init(|| std::env::var_os("KALANGO_CASTD_TIMING").is_some()) {
        eprintln!("kalango-castd: timing {what}: {} ms", since.elapsed().as_millis());
    }
}

/// How often a scene recording tries to capture again a source it lost (while one is lost).
pub const RELINK_EVERY: std::time::Duration = std::time::Duration::from_secs(2);

/// While the recording runs (its capture neither halted nor gone), every [`RELINK_EVERY`] that a source is lost, the
/// sources that are back are captured again, each in its place ([`crate::scene::SceneCapture::relink`]): a monitor
/// plugged again, a window shown again, without the person doing anything. The thread holds the capture only while it
/// tries, and ends by itself with the recording.
fn watch_lost(capture: std::sync::Weak<Capture>, lost: crate::scene::LostSources) {
    let spawned = std::thread::Builder::new().name("cast-relink".into()).spawn(move || {
        let step = std::time::Duration::from_millis(100);
        let mut waited = std::time::Duration::ZERO;
        loop {
            std::thread::sleep(step);
            let Some(c) = capture.upgrade() else { return };
            if c.halted.load(Ordering::Acquire) {
                return;
            }
            waited += step;
            if waited < RELINK_EVERY {
                continue;
            }
            waited = std::time::Duration::ZERO;
            if lost.now().is_empty() {
                continue;
            }
            for r in relink_now(&c, false).unwrap_or_default().into_iter().filter(|r| r.back) {
                eprintln!("{} {:?}", tr("A source the recording had lost is back in it:"), r.source);
            }
        }
    });
    if let Err(e) = spawned {
        eprintln!("{}: {e}", tr("A lost source will come back only when asked"));
    }
}

/// While the recording runs, once a second: a source on the air that stopped sending pictures (or never sent one) is
/// said in the service's log when it starts and when it ends ([`View::stalled`]; the status says it all along, F11: a
/// 30 min recording kept 4 s of picture and the log said nothing). The thread holds the recording only while it looks,
/// and ends with it.
fn watch_stalls(view: Arc<std::sync::OnceLock<std::sync::Weak<View>>>) {
    let spawned = std::thread::Builder::new().name("cast-stalls".into()).spawn(move || {
        let mut said: Vec<Source> = Vec::new();
        let mut mic_said = false;
        loop {
            std::thread::sleep(std::time::Duration::from_secs(1));
            // (not published yet: the start is still under way)
            let Some(weak) = view.get() else { continue };
            let Some(v) = weak.upgrade() else { return };
            if v.capture.halted.load(Ordering::Acquire) {
                return;
            }
            let now = v.stalled();
            // the microphone that gives nothing (unplugged, gone): said when it starts and when it ends (F26: the log
            // said nothing, the rest of the recording silent); muted or paused is the person's doing: nothing is said,
            // neither that it is gone nor that it is back
            let c = &v.counters;
            let taken = v.captures.1 && !v.pauses.is_paused() && !v.options.mutes.now().1;
            let mic_nothing = taken.then(|| {
                MicSignal::at(
                    monotonic_ns(),
                    c.started_ns.load(Ordering::Relaxed),
                    c.mic_any_ns.load(Ordering::Relaxed),
                    c.mic_sound_ns.load(Ordering::Relaxed),
                ) == MicSignal::Nothing
            });
            drop(v);
            if let Some(mic_nothing) = mic_nothing.filter(|n| *n != mic_said) {
                mic_said = mic_nothing;
                eprintln!(
                    "{}",
                    if mic_nothing {
                        tr("The microphone gives nothing (unplugged, or gone): the recording goes on without the voice until it is back")
                    } else {
                        tr("The microphone is back: what it captures comes again")
                    }
                );
            }
            for s in now.iter().filter(|s| !said.contains(&s.source)) {
                eprintln!("{}", cast_core::text::humane(&stalled_line(s)));
            }
            for s in said.iter().filter(|s| !now.iter().any(|n| n.source == **s)) {
                eprintln!("{} {s:?}", tr("A source of the recording sends pictures again:"));
            }
            said = now.into_iter().map(|s| s.source).collect();
        }
    });
    if let Err(e) = spawned {
        eprintln!("{}: {e}", tr("A source that stops sending pictures is said only in the status"));
    }
}

/// The service log's line for a source that sends nothing.
fn stalled_line(s: &stats::StalledSource) -> String {
    let what = format!("{:?}", s.source);
    if s.never {
        trf("A source of the recording has sent no picture since its capture started: {source}", &[("source", what)])
    } else {
        trf(
            "A source of the recording has sent nothing for {seconds} s (the recording keeps its last picture): {source}",
            &[("seconds", s.still_s.to_string()), ("source", what)],
        )
    }
}

/// Captures again the lost sources of a scene recording's capture that are back (`now`: the person asked, whatever
/// the wait after failed tries); the wait for their first picture holds nothing (switches go on meanwhile). None: no
/// scene is captured (any more).
fn relink_now(capture: &Capture, now: bool) -> Option<Vec<crate::scene::Relinked>> {
    let r = match lock(&capture.video).as_mut() {
        Some(VideoInput::Scene(s)) => s.relink_begin(now),
        _ => return None,
    };
    r.wait(crate::scene::RELINK_WAIT);
    match lock(&capture.video).as_mut() {
        Some(VideoInput::Scene(s)) => Some(s.relink_end(r)),
        _ => None,
    }
}

/// The live picture: the frame scaled down (on the GPU when the frame is there, on the CPU otherwise) into the shared
/// region, at most [`PREVIEW_EVERY_NS`] apart and only while the app looks. Its buffers are reused.
struct PreviewTap {
    shared: Arc<cast_core::preview::Shared>,
    /// The scaled texture (and its size) in the GL context of this thread.
    tex: Option<(u32, u32, u32)>,
    out: Vec<u8>,
    /// When the next picture is due.
    next_ns: u64,
    /// The time between two pictures, on average (none when what feeds it already paces them).
    every_ns: u64,
    /// The GPU path failed once: the CPU one from then on (or none for DMA-BUF frames).
    gpu_off: bool,
}

/// At most 20 pictures a second.
const PREVIEW_EVERY_NS: u64 = 50_000_000;
/// How early for its slot a frame may come and still be shown (frames arrive with some jitter).
const PREVIEW_EARLY_NS: u64 = 5_000_000;
/// The pace a scene preview's compositor draws at (the live picture's own).
const PREVIEW_FPS: u32 = 20;

impl PreviewTap {
    fn new(shared: Arc<cast_core::preview::Shared>) -> PreviewTap {
        PreviewTap { shared, tex: None, out: Vec::new(), next_ns: 0, every_ns: PREVIEW_EVERY_NS, gpu_off: false }
    }

    /// For frames that already come at the live picture's pace (a scene preview's compositor draws [`PREVIEW_FPS`]).
    fn paced(shared: Arc<cast_core::preview::Shared>) -> PreviewTap {
        PreviewTap { every_ns: 0, ..PreviewTap::new(shared) }
    }

    /// Whether a frame arriving at `now_ns` is shown (then the next one is due [`PREVIEW_EVERY_NS`] after its slot).
    /// Paced by slots, not by the gap since the last picture: a 30 fps source gives 20 pictures a second (two frames
    /// of three), not 15 (one of two); a frame a little early for its slot still takes it, and a late one never brings
    /// a burst (the next slot is at least half a step away).
    fn due(&mut self, now_ns: u64) -> bool {
        if now_ns + PREVIEW_EARLY_NS < self.next_ns {
            return false;
        }
        self.next_ns = (self.next_ns + self.every_ns).max(now_ns + self.every_ns / 2);
        true
    }

    /// A tick's canvases of a scene's `formats` (in their order), side by side in one frame of the region
    /// ([`cast_core::preview::atlas`]), each scaled into its part on the GPU and read back once: the app cuts them apart.
    fn canvases(&mut self, canvases: &[TextureFrame], formats: cast_core::FormatSet, now_ns: u64, gl: &mut GlContext) {
        if self.gpu_off || !self.shared.wanted(now_ns) || !self.due(now_ns) {
            return;
        }
        let (w, h, parts) = cast_core::preview::atlas(formats);
        let done = (|| -> Result<(), cast_encode::GlError> {
            let tex = match self.tex {
                Some((t, tw, th)) if (tw, th) == (w, h) => t,
                other => {
                    if let Some((t, _, _)) = other {
                        gl.delete_texture(t);
                    }
                    let t = gl.create_texture(w, h);
                    self.tex = Some((t, w, h));
                    t
                }
            };
            gl.clear(tex, w, h, [0.0, 0.0, 0.0, 1.0])?;
            for (f, c) in cast_core::formats::formats_of(formats).zip(canvases) {
                // a format not drawn (its encoder could not open) stays black
                if let (Some(at), true) = (parts[f.index()], c.id != 0) {
                    gl.blit_to(c.id, c.width, c.height, tex, at)?;
                }
            }
            gl.read_bgra(tex, w, h, &mut self.out);
            Ok(())
        })();
        match done {
            Ok(()) => {
                self.shared.write_parts(w, h, w as usize * 4, &self.out, now_ns, formats);
            }
            Err(e) => {
                eprintln!("{}: {e}", tr("live picture"));
                self.gpu_off = true;
            }
        }
    }

    fn frame(&mut self, frame: &VideoFrame, now_ns: u64, crop: Option<Rect>, gl: Option<&mut GlContext>) {
        if !self.shared.wanted(now_ns) || !self.due(now_ns) {
            return;
        }
        let (fw, fh) = frame.size();
        // the area approved, on this frame; nothing of it on the frame shows nothing (never the whole monitor)
        let shown = match crop {
            Some(c) => match c.clipped(fw, fh) {
                Some(c) => c,
                None => return,
            },
            None => Rect { x: 0, y: 0, width: fw, height: fh },
        };
        let (w, h) = cast_core::preview::fit(shown.width, shown.height);
        if w == 0 {
            return;
        }
        match (frame, gl) {
            (_, Some(gl)) if !self.gpu_off => {
                let done = (|| -> Result<(), cast_encode::GlError> {
                    let (src, sw, sh) = gl.frame_texture(frame)?;
                    let tex = match self.tex {
                        Some((t, tw, th)) if (tw, th) == (w, h) => t,
                        other => {
                            if let Some((t, _, _)) = other {
                                gl.delete_texture(t);
                            }
                            let t = gl.create_texture(w, h);
                            self.tex = Some((t, w, h));
                            t
                        }
                    };
                    gl.blit(src, sw, sh, crop, tex, w, h)?;
                    gl.read_bgra(tex, w, h, &mut self.out);
                    Ok(())
                })();
                match done {
                    Ok(()) => {
                        self.shared.write(w, h, w as usize * 4, &self.out, now_ns);
                    }
                    Err(e) => {
                        eprintln!("{}: {e}", tr("live picture"));
                        self.gpu_off = true;
                    }
                }
            }
            (VideoFrame::Shm(f), _) => {
                // only the area's pixels: its first row and column, its size
                let at = shown.y as usize * f.stride as usize + shown.x as usize * 4;
                let Some(pixels) = f.data.get(at..) else { return };
                cast_core::preview::scale_bgra(pixels, shown.width, shown.height, f.stride as usize, w, h, &mut self.out);
                self.shared.write(w, h, w as usize * 4, &self.out, now_ns);
            }
            _ => {}
        }
    }
}

/// What only shows a source, or a scene, in the person's app, before a recording: the same capture (a scene's
/// compositor over its sources' captures), its frames scaled into the live picture's region (on the GPU when it can),
/// and nothing else: no encoder, no file, no sound.
pub struct Preview {
    video: Mutex<Option<VideoInput>>,
    /// The compositor's stream of a single source (a scene's layers have theirs).
    stream: Mutex<Option<cast_capture::Stream>>,
}

/// The compositor's side of a scene [`Preview`]: each canvas scaled into the live picture's region, in the
/// compositor's own GL context; no canvas is drawn while nobody looks.
struct ScenePreview {
    gl: GlContext,
    tap: PreviewTap,
    /// The formats it shows (more than the 16:9 one: side by side in each frame).
    formats: cast_core::FormatSet,
}

impl VideoSink for ScenePreview {
    fn format(&mut self, _f: &StreamFormat) {}

    fn frame(&mut self, frame: &VideoFrame, received_ns: u64) -> Option<u64> {
        self.tap.frame(frame, received_ns, None, Some(&mut self.gl));
        None
    }

    fn failed(&mut self, why: &str) {
        eprintln!("{}: {why}", tr("live picture"));
    }
}

impl crate::scene::SceneSink for ScenePreview {
    fn gl(&mut self) -> Option<&mut GlContext> {
        Some(&mut self.gl)
    }

    fn wanted(&self, now_ns: u64) -> bool {
        self.tap.shared.wanted(now_ns)
    }

    fn canvases(&mut self, canvases: &[TextureFrame], now_ns: u64) {
        match canvases {
            [one] => self.tap.frame(&VideoFrame::Texture(*one), now_ns, None, Some(&mut self.gl)),
            _ => self.tap.canvases(canvases, self.formats, now_ns, &mut self.gl),
        }
    }
}

/// The capture thread's side of a [`Preview`].
struct PreviewOnly {
    tap: PreviewTap,
    gl: Option<GlContext>,
    crop: Option<Rect>,
    /// What it shows, and what is covered of it.
    source: Source,
    covers: crate::privacy::Covers,
}

impl VideoSink for PreviewOnly {
    fn format(&mut self, _f: &StreamFormat) {}

    fn frame(&mut self, frame: &VideoFrame, received_ns: u64) -> Option<u64> {
        self.covers.settle(&self.source);
        if self.covers.covers(&self.source) {
            self.tick(received_ns);
        } else {
            self.tap.frame(frame, received_ns, self.crop, self.gl.as_mut());
        }
        None
    }

    /// Covered with no frame coming (a still screen): the cover shows all the same.
    fn every(&self) -> Option<std::time::Duration> {
        Some(COVER_EVERY)
    }

    fn tick(&mut self, now_ns: u64) {
        if self.covers.covers(&self.source) {
            let black = [0u8; 16 * 9 * 4];
            let frame = VideoFrame::Shm(cast_core::ShmFrame { data: &black, width: 16, height: 9, stride: 64, fourcc: fourcc::XRGB8888 });
            self.tap.frame(&frame, now_ns, None, None);
        }
    }

    fn skipped(&mut self) {}

    fn failed(&mut self, why: &str) {
        eprintln!("{}: {why}", tr("live picture"));
    }
}

impl Preview {
    /// Starts showing `source` (with the cursor or not) in `shared`, through the compositor at `dbus_address` (a camera:
    /// the very node `approved` holds).
    pub fn start(
        source: &Source,
        cursor: bool,
        dbus_address: Option<&str>,
        approved: &crate::scene::Approved,
        shared: Arc<cast_core::preview::Shared>,
    ) -> Result<Preview, String> {
        let crop = source.crop();
        let (shown, covers) = (source.clone(), crate::privacy::Covers::here());
        let make_sink = move || {
            // the GPU context lives on this (the capture) thread; without one, only shared memory frames are shown
            let gl = GlContext::new(None).ok();
            let mut modifiers = gl.as_ref().map(|g| g.dmabuf_modifiers(fourcc::XRGB8888)).unwrap_or_default();
            modifiers.dedup();
            Ok((Box::new(PreviewOnly { tap: PreviewTap::new(shared), gl, crop, source: shown, covers }) as Box<dyn VideoSink>, modifiers))
        };
        let cursor = if cursor { cast_capture::screencast::CURSOR_EMBEDDED } else { 0 };
        let stream = match source {
            Source::Image { .. } | Source::Media { .. } => return Err(tr("A picture is shown only as a layer of a scene").into()),
            // a camera: the very node the person approved (its serial; no compositor in it)
            Source::Camera { node } => {
                let serial = crate::scene::approved_camera(node, &approved.cameras)?;
                let camera = cast_capture::cameras::by_serial(serial, node).map_err(|e| e.0)?;
                let v = VideoCapture::start_camera(&camera, make_sink).map_err(|e| e.0)?;
                return Ok(Preview { video: Mutex::new(Some(VideoInput::Single(v))), stream: Mutex::new(None) });
            }
            Source::Monitor { connector } | Source::Area { connector, .. } => {
                ScreenCast::connect(dbus_address).and_then(|c| c.record_monitor(connector, cursor))
            }
            Source::Window { id } => ScreenCast::connect(dbus_address).and_then(|c| c.record_window(*id, cursor)),
        }
        .map_err(|e| e.0)?;
        match VideoCapture::start(stream.node_id, make_sink) {
            Ok(v) => Ok(Preview { video: Mutex::new(Some(VideoInput::Single(v))), stream: Mutex::new(Some(stream)) }),
            Err(e) => {
                stream.stop();
                Err(e.0)
            }
        }
    }

    /// Starts showing `scene` (with the cursor or not) in `shared`: its sources captured through the compositor at
    /// `dbus_address` (its windows only while they are the approved apps'), composed on the GPU as a recording would.
    /// With more `formats` than the 16:9 one, each is drawn from the same captures and they come side by side in each
    /// frame ([`cast_core::preview::atlas`]).
    pub fn start_scene(
        scene: &crate::scene::Scene,
        formats: cast_core::FormatSet,
        cursor: bool,
        dbus_address: Option<&str>,
        approved: crate::scene::Approved,
        shared: Arc<cast_core::preview::Shared>,
    ) -> Result<Preview, String> {
        let cursor = if cursor { cast_capture::screencast::CURSOR_EMBEDDED } else { 0 };
        let formats = formats | Format::Landscape.bit();
        let mut capture = crate::scene::SceneCapture::start_formats(
            scene.clone(),
            formats,
            dbus_address.map(str::to_string),
            approved,
            cursor,
            PREVIEW_FPS,
            // nobody is told: a preview's lost source is only logged
            crate::scene::LostSources::default(),
            move |gl| Ok(Box::new(ScenePreview { gl, tap: PreviewTap::paced(shared), formats }) as Box<dyn crate::scene::SceneSink>),
        )?;
        // only the person sees a preview: the captions' sample and what they hear, there
        capture.set_speech(crate::scene::Speech::Here);
        Ok(Preview { video: Mutex::new(Some(VideoInput::Scene(Box::new(capture)))), stream: Mutex::new(None) })
    }

    /// Shows `scene` instead of the scene showing, at once, from the captures already running (a source it no longer
    /// shows stops; one it did not show is captured now). Only a scene preview of the same size can.
    pub fn show(&self, scene: &crate::scene::Scene) -> Result<(), String> {
        let mut video = lock(&self.video);
        let Some(VideoInput::Scene(capture)) = video.as_mut() else { return Err(tr("This preview shows no scene").into()) };
        capture.switch(scene, crate::scene::Transition::Cut)?;
        capture.prune();
        Ok(())
    }

    /// The picture at `path` a layer of the scene shown shows changed: shown anew (0: none shows it).
    pub fn refresh_picture(&self, path: &Path) -> Result<usize, String> {
        match lock(&self.video).as_ref() {
            Some(VideoInput::Scene(capture)) => capture.refresh_picture(path),
            _ => Ok(0),
        }
    }

    /// How the background blur of each source a layer of the scene shown blurs goes (empty: none).
    pub fn blur_status(&self) -> Vec<crate::scene::BlurStatus> {
        match lock(&self.video).as_ref() {
            Some(VideoInput::Scene(capture)) => capture.blur_status(),
            _ => Vec::new(),
        }
    }

    /// Stops showing (the capture and the compositor's session). Safe to repeat.
    pub fn stop(&self) {
        if let Some(v) = lock(&self.video).take() {
            v.stop();
        }
        if let Some(s) = lock(&self.stream).as_ref() {
            s.stop();
        }
    }
}

impl Drop for Preview {
    fn drop(&mut self) {
        self.stop();
    }
}

/// Another video file's encoder (another format, a source alone), on the compositor's thread: its canvas comes with
/// the main one's every tick.
struct ExtraOutput {
    shows: Shows,
    width: u32,
    height: u32,
    /// None: it could not open (the format is not recorded; its counters say why).
    encoder: Option<Box<dyn VideoEncoder>>,
    out: EncodedFrame,
    last_key_pts: Option<u64>,
    /// A frame of it was lost: the next one starts with a keyframe (none refers to the lost one).
    broken: bool,
    counters: Arc<OutputCounters>,
}

/// The encoders to try for another format, in order: the main one's kind, then the others this machine has for the
/// codec (OpenH264 when NVENC has no session left), never VA-API (it does not encode yet).
fn extra_kinds(main: EncoderKind, caps: &[cast_encode::Capability], codec: VideoCodec) -> Vec<EncoderKind> {
    let mut kinds = vec![main];
    for c in caps {
        if c.available && c.codecs.contains(&codec) && c.kind != EncoderKind::Vaapi && !kinds.contains(&c.kind) {
            kinds.push(c.kind);
        }
    }
    kinds
}

/// The bitrate of another format's encoder: the main one's asked bitrate scaled to its pixels (0, automatic, stays
/// automatic: each encoder sizes it from its own picture).
fn extra_bitrate(main_kbps: u32, main: (u32, u32), size: (u32, u32)) -> u32 {
    let px = |(w, h): (u32, u32)| u64::from(w) * u64::from(h);
    (u64::from(main_kbps) * px(size) / px(main).max(1)).min(u64::from(MAX_BITRATE_KBPS)) as u32
}

/// Opens an encoder of `settings` with the first of `kinds` that opens (`open` tries one); returns it and what the
/// others said, or everything they said.
fn open_first<E>(kinds: &[EncoderKind], mut open: impl FnMut(EncoderKind) -> Result<E, String>) -> Result<(E, Vec<String>), Vec<String>> {
    let mut why = Vec::new();
    for k in kinds {
        match open(*k) {
            Ok(e) => return Ok((e, why)),
            Err(e) => why.push(format!("{}: {e}", k.name())),
        }
    }
    Err(why)
}

struct VideoState {
    /// The other formats' encoders (first: they work on aliases of the main encoder's GL context, which must outlive
    /// them; see the `Drop` below).
    extras: Vec<ExtraOutput>,
    /// The scene's canvas (the other formats' bitrates are scaled from it), and what this machine encodes with.
    canvas: (u32, u32),
    caps: Vec<cast_encode::Capability>,
    /// The live picture for the person's app, when it has the region.
    preview: Option<PreviewTap>,
    kind: EncoderKind,
    codec: VideoCodec,
    fps: u32,
    bitrate_kbps: u32,
    crop: Option<Rect>,
    gl: Option<GlContext>,
    encoder: Option<Box<dyn VideoEncoder>>,
    clock: MediaClock,
    out: EncodedFrame,
    pool: Pool,
    mux: SyncSender<MuxMsg>,
    counters: Arc<Counters>,
    opened: Option<Sender<Opened>>,
    error: Arc<Mutex<Option<String>>>,
    notify: FailNotify,
    last_key_pts: Option<u64>,
    pauses: Arc<Pauses>,
    /// Frames were left out (a pause): the next one starts with a keyframe.
    after_pause: bool,
    /// The recording's rate: frames above it are left out (round 30), an early one held back to its place, so the last
    /// state of a change goes in (round 31; docs/GRAVADOR-TEMPO.md).
    rate: cast_core::rate::Rate,
    /// The live's own encoder (the quality governor): the request's slot, the change last seen, the running feed, and
    /// feeds whose encoder's thread is ending (their textures go once it ended).
    live_slot: Arc<crate::live_encoder::FeedSlot>,
    live_seen: u64,
    live_feed: Option<crate::live_encoder::Feed>,
    live_retired: Vec<crate::live_encoder::Feed>,
    /// The one source recorded (a scene's compositor covers its layers itself), what is covered of it, and the cover: a
    /// black picture of the recording's size (made the first time), and whether it is what the file shows now.
    source: Option<Source>,
    covers: crate::privacy::Covers,
    cover: Vec<u8>,
    size: (u32, u32),
    covered: bool,
    /// Where the captions burned into the pictures are noted ([`crate::burned`]).
    burned: Option<Arc<crate::burned::BurnLog>>,
}

/// How often a still screen's cover is looked at (it sends no frame, and the file would go on showing its last one).
const COVER_EVERY: std::time::Duration = std::time::Duration::from_millis(50);

/// Media time with no picture at all from the one source recorded after which a black one goes in ([`VideoState::tick`]).
const NO_PICTURE_BLACK_NS: i64 = 1_000_000_000;

impl Drop for VideoState {
    fn drop(&mut self) {
        // the live's own encoder first: its context shares this thread's (the main encoder's), which must outlive it
        let feeds: Vec<_> = self.live_feed.take().into_iter().chain(self.live_retired.drain(..)).collect();
        if !feeds.is_empty() {
            let gl = match self.gl.as_mut() {
                Some(g) => Some(g),
                None => self.encoder.as_mut().and_then(|e| e.gl()),
            };
            match gl {
                Some(gl) => feeds.into_iter().for_each(|f| f.finish(gl)),
                // (no context: nothing of it was made)
                None => drop(feeds),
            }
        }
        // the other formats' encoders next: their GL handles are aliases of the main encoder's context
        self.extras.clear();
    }
}

impl VideoState {
    /// Opens the other formats' encoders once the main one runs, each on an alias of its GL context (the canvases are
    /// textures of that context: nothing is copied), trying the main one's kind first and then the others this machine
    /// has; a format no encoder takes is not recorded, and says why. Their tracks, for the writer.
    /// A source alone is encoded only by NVENC: on the CPU each would be a whole picture more to encode on the
    /// compositor's thread every tick, which the recording's own frames would wait for.
    fn open_extras(&mut self) -> Vec<Option<VideoTrack>> {
        let all = extra_kinds(self.kind, &self.caps, self.codec);
        let gpu: Vec<EncoderKind> = all.iter().copied().filter(|k| *k == EncoderKind::Nvenc).collect();
        let mut tracks = Vec::with_capacity(self.extras.len());
        for i in 0..self.extras.len() {
            let (width, height) = (self.extras[i].width, self.extras[i].height);
            let (format, alone) = (self.extras[i].shows.name(), !self.extras[i].shows.is_format());
            let kinds = if alone { &gpu } else { &all };
            let settings = Settings {
                codec: self.codec,
                width,
                height,
                fps: self.fps,
                bitrate_kbps: extra_bitrate(self.bitrate_kbps, self.canvas, (width, height)),
                keyframe_interval_s: 2,
            };
            let main_gl = &mut self.encoder.as_mut().and_then(|e| e.gl());
            let opened = open_first(kinds, |kind| {
                let gl = match main_gl.as_deref() {
                    Some(g) => Some(g.alias().map_err(|e| e.0)?),
                    None => None,
                };
                let enc = cast_encode::open(kind, &settings, gl).map_err(|e| e.0)?;
                let config =
                    avc::codec_config(self.codec, enc.parameter_sets()).ok_or_else(|| tr("The encoder gave no parameter sets").to_string())?;
                Ok((enc, config))
            });
            let e = &mut self.extras[i];
            match opened {
                Ok(((enc, config), tried)) => {
                    let name = enc.info().kind.name().to_string();
                    if !tried.is_empty() {
                        // encoded by another encoder than the main one's: said (it costs the CPU more)
                        let text = trf(
                            "{format} is encoded by {encoder}: {why}",
                            &[("format", format.clone()), ("encoder", name.clone()), ("why", tried.join("; "))],
                        );
                        eprintln!("{text}");
                        *lock(&e.counters.warning) = Some(text);
                    }
                    *lock(&e.counters.opened) = Some((name, width, height));
                    e.encoder = Some(enc);
                    tracks.push(Some(VideoTrack { codec: self.codec, width, height, config }));
                }
                Err(mut why) => {
                    if why.is_empty() {
                        why.push(tr("a source alone is encoded only by the GPU's encoder (NVENC), which this recording does not use").to_string());
                    }
                    let text = trf("{format} is not recorded: {why}", &[("format", format), ("why", why.join("; "))]);
                    eprintln!("{text}");
                    *lock(&e.counters.error) = Some(text);
                    tracks.push(None);
                }
            }
        }
        tracks
    }

    /// The main frame's media time and whether it was made a keyframe (the other formats' frames of this tick go at the
    /// same time and start a fragment with it); None when it is left out (a pause).
    fn encode_main(&mut self, frame: &VideoFrame, received_ns: u64, preview: bool) -> Option<(u64, bool)> {
        if self.counters.failed.load(Ordering::Acquire) {
            return None;
        }
        // the live picture (also while paused: the person sees the screen they will record), with this thread's GL
        // context: the capture's own, or the encoder's (NVENC took it)
        if let Some(p) = self.preview.as_mut().filter(|_| preview) {
            let gl = match self.gl.as_mut() {
                Some(g) => Some(g),
                None => self.encoder.as_mut().and_then(|e| e.gl()),
            };
            p.frame(frame, received_ns, self.crop, gl);
        }
        let enc = self.encoder.as_mut()?;
        // a paused recording leaves the frame out; the media time after a pause has the paused time taken off
        let Some(pts) = self.pauses.media_ns(&self.clock, received_ns) else {
            self.after_pause = true;
            return None;
        };
        if pts < 0 {
            return None;
        }
        let pts = pts as u64;
        let mut forced = false;
        if std::mem::take(&mut self.after_pause) {
            enc.force_keyframe();
            self.last_key_pts = None;
            forced = true;
        }
        let t0 = monotonic_ns();
        // a keyframe every 2 s of media time (frames come at a variable rate: a still screen sends few, so the
        // encoders' own GOP is off and the keyframes, which start the MP4 fragments, go by time)
        if keyframe_due(self.last_key_pts, pts) {
            enc.force_keyframe();
            forced = true;
        }
        if let Err(e) = enc.encode(frame, self.crop, pts, &mut self.out) {
            self.counters.encode_errors.fetch_add(1, Ordering::Relaxed);
            self.counters.dropped.fetch_add(1, Ordering::Relaxed);
            if self.counters.encode_errors.load(Ordering::Relaxed) == 1 {
                eprintln!("{}: {e}", tr("encode failed"));
            }
            enc.force_keyframe();
            return Some((pts, forced));
        }
        let t1 = monotonic_ns();
        Counters::add_max(&self.counters.encode_ns_sum, &self.counters.encode_ns_max, t1 - t0);
        if self.out.data.is_empty() {
            return Some((pts, forced));
        }
        let mut sample = self.pool.get();
        // (the encoder's parameter sets are the track's description: the main encoder is never reconfigured)
        let key = avc::annexb_to_sample_described(self.codec, &self.out.data, enc.parameter_sets(), &mut sample) || self.out.keyframe;
        if key {
            self.last_key_pts = Some(pts);
        }
        let bytes = sample.len() as u64;
        if offer(&self.mux, MuxMsg::Video { data: sample, pts_ns: pts, key, arrived_ns: received_ns }) {
            self.counters.video_bytes.fetch_add(bytes, Ordering::Relaxed);
            self.counters.last_pts_ns.store(pts, Ordering::Relaxed);
            self.counters.tick_frame(t1);
        } else {
            // the writer cannot keep up: drop the frame and restart from a keyframe, so the next frames never
            // refer to the one that was lost
            self.counters.dropped.fetch_add(1, Ordering::Relaxed);
            self.last_key_pts = None;
        }
        Some((pts, forced || key))
    }

    /// Each other format's canvas of this tick, at the main frame's media time `pts` (a keyframe with the main one's,
    /// so every file's fragments start at the same moments), to its own file.
    fn encode_extras(&mut self, canvases: &[TextureFrame], pts: u64, key: bool) {
        for (k, e) in self.extras.iter_mut().enumerate() {
            let (Some(enc), Some(canvas)) = (e.encoder.as_mut(), canvases.get(k + 1)) else { continue };
            if canvas.id == 0 {
                continue;
            }
            if key || std::mem::take(&mut e.broken) || keyframe_due(e.last_key_pts, pts) {
                enc.force_keyframe();
            }
            let t0 = monotonic_ns();
            if enc.encode(&VideoFrame::Texture(*canvas), None, pts, &mut e.out).is_err() {
                e.counters.dropped.fetch_add(1, Ordering::Relaxed);
                e.broken = true;
                continue;
            }
            e.counters.encode_ns_sum.fetch_add(monotonic_ns() - t0, Ordering::Relaxed);
            if e.out.data.is_empty() {
                continue;
            }
            let mut sample = self.pool.get();
            let k_key = avc::annexb_to_sample_described(self.codec, &e.out.data, enc.parameter_sets(), &mut sample) || e.out.keyframe;
            if k_key {
                e.last_key_pts = Some(pts);
            }
            let bytes = sample.len() as u64;
            if offer(&self.mux, MuxMsg::FormatVideo { k, data: sample, pts_ns: pts, key: k_key }) {
                e.counters.frames.fetch_add(1, Ordering::Relaxed);
                e.counters.video_bytes.fetch_add(bytes, Ordering::Relaxed);
            } else {
                e.counters.dropped.fetch_add(1, Ordering::Relaxed);
                e.broken = true;
                e.last_key_pts = None;
            }
        }
    }

    /// The live's own encoder (the quality governor): starts or stops its feed when the live asks, and hands it this
    /// frame (media time `pts`). Its source is the main encoder's input (already cropped and at the recording's size)
    /// when the encoder has one on the GPU, else the frame itself. Never waits.
    fn feed_live(&mut self, frame: &VideoFrame, pts: u64) {
        let generation = self.live_slot.generation();
        let changed = generation != self.live_seen;
        if !changed && self.live_feed.is_none() && self.live_retired.is_empty() {
            return;
        }
        let input = self.encoder.as_ref().and_then(|e| e.input_texture());
        let gl = match self.gl.as_mut() {
            Some(g) => Some(g),
            None => self.encoder.as_mut().and_then(|e| e.gl()),
        };
        if changed {
            self.live_seen = generation;
            if let Some(mut old) = self.live_feed.take() {
                old.stop();
                self.live_retired.push(old);
            }
            if let Some(req) = self.live_slot.request() {
                match gl.as_deref() {
                    Some(g) => {
                        let kinds = extra_kinds(self.kind, &self.caps, self.codec);
                        self.live_feed = Some(crate::live_encoder::Feed::start(g, req, kinds, self.codec));
                    }
                    None => crate::live_encoder::unavailable(&req, tr("The live's own encoder needs the GPU")),
                }
            }
        }
        let Some(gl) = gl else { return };
        // feeds whose encoder's thread ended: their textures go now
        if self.live_retired.iter().any(|f| f.ended()) {
            let (ended, running): (Vec<_>, Vec<_>) = self.live_retired.drain(..).partition(|f| f.ended());
            self.live_retired = running;
            for f in ended {
                f.finish(gl);
            }
        }
        let Some(feed) = self.live_feed.as_mut() else { return };
        let (src, crop) = match input {
            Some(t) => (t, None),
            None => match gl.frame_texture(frame) {
                Ok(t) => (t, self.crop),
                Err(_) => return,
            },
        };
        feed.offer(gl, src, crop, pts);
    }

    /// Whether what is recorded is covered now (the one source: a scene's compositor covers its own).
    fn is_covered(&self) -> bool {
        self.source.as_ref().is_some_and(|s| self.covers.covers(s))
    }

    /// The cover in the source's place, in the file, the live picture and the live.
    fn encode_cover(&mut self, at_ns: u64) {
        let (w, h) = self.size;
        let mut cover = std::mem::take(&mut self.cover);
        cover.resize(w as usize * h as usize * 4, 0);
        let frame = VideoFrame::Shm(cast_core::ShmFrame { data: &cover, width: w, height: h, stride: w * 4, fourcc: fourcc::XRGB8888 });
        // the cover is the picture as recorded: nothing of it is cropped
        let crop = self.crop.take();
        if let Some((pts, _)) = self.encode_main(&frame, at_ns, true) {
            self.feed_live(&frame, pts);
            self.covered = true;
        }
        self.crop = crop;
        self.cover = cover;
    }

    fn fail(&mut self, e: String) {
        if let Some(tx) = self.opened.take() {
            let _ = tx.send(Err(e.clone()));
        }
        {
            let mut slot = lock(&self.error);
            slot.get_or_insert(e);
        }
    }
}

impl crate::scene::SceneSink for VideoState {
    fn gl(&mut self) -> Option<&mut GlContext> {
        // the context this thread draws in: the one made for it, or the encoder's (NVENC took it)
        match self.gl.as_mut() {
            Some(g) => Some(g),
            None => self.encoder.as_mut().and_then(|e| e.gl()),
        }
    }

    /// The main format always; another only while its encoder runs (one that could not open is not drawn).
    fn draws(&self, f: Format) -> bool {
        f == Format::Landscape || self.extras.iter().any(|e| e.shows == Shows::Format(f) && e.encoder.is_some())
    }

    /// A source alone only while its encoder runs.
    fn draws_iso(&self, k: usize) -> bool {
        self.extras.iter().filter(|e| !e.shows.is_format()).nth(k).is_some_and(|e| e.encoder.is_some())
    }

    /// Canvases the compositor could not draw on time are frames missing from every file: counted as lost (a pause
    /// leaves frames out on purpose: none is counted then).
    fn missed(&mut self, ticks: u64, now_ns: u64) {
        if self.counters.failed.load(Ordering::Acquire) || self.pauses.media_ns(&self.clock, now_ns).is_none() {
            return;
        }
        self.counters.dropped.fetch_add(ticks, Ordering::Relaxed);
        for e in self.extras.iter().filter(|e| e.encoder.is_some()) {
            e.counters.dropped.fetch_add(ticks, Ordering::Relaxed);
        }
    }

    fn canvases(&mut self, canvases: &[TextureFrame], now_ns: u64) {
        let Some(first) = canvases.first() else { return };
        // several formats: the live picture shows them side by side (also while paused); the sources alone are not in it
        let formats = self.extras.iter().fold(Format::Landscape.bit(), |s, e| match e.shows {
            Shows::Format(f) => s | f.bit(),
            Shows::Alone { .. } => s,
        });
        let several = formats != Format::Landscape.bit();
        if several && !self.counters.failed.load(Ordering::Acquire) {
            let shown = cast_core::formats::formats_of(formats).count().min(canvases.len());
            let gl = match self.gl.as_mut() {
                Some(g) => Some(g),
                None => self.encoder.as_mut().and_then(|e| e.gl()),
            };
            if let (Some(p), Some(gl)) = (self.preview.as_mut(), gl) {
                p.canvases(&canvases[..shown], formats, now_ns, gl);
            }
        }
        if let Some((pts, key)) = self.encode_main(&VideoFrame::Texture(*first), now_ns, !several) {
            self.encode_extras(canvases, pts, key);
            self.feed_live(&VideoFrame::Texture(*first), pts);
        }
    }

    /// Noted next to the recording, at the media time of the canvas that shows it first (paused: where the recording
    /// goes on).
    fn burned(&mut self, format: Format, canvas: (u32, u32), boxes: &[cast_core::burned::Boxed], now_ns: u64) {
        let Some(log) = self.burned.as_ref() else { return };
        let media = self.pauses.media_ns(&self.clock, now_ns).unwrap_or_else(|| self.pauses.media_now(&self.clock)).max(0);
        log.push(&cast_core::burned::Shown { t: media as f64 / 1e9, format, canvas, boxes: boxes.to_vec() });
    }
}

impl VideoSink for VideoState {
    fn format(&mut self, f: &StreamFormat) {
        if self.encoder.is_some() {
            // a renegotiation (a window resized): the new buffers are new fds; the encoder keeps its size and
            // the GPU blit scales into it
            return;
        }
        let (mut w, mut h) = (f.width, f.height);
        if let Some(c) = self.crop {
            // the area approved must be on the monitor: never the whole monitor instead
            // wholly on it (a part of it is not what was asked), and big enough
            let Some(c) = c
                .clipped(f.width, f.height)
                .filter(|k| *k == c && c.inside(f.width, f.height) && c.width >= cast_core::MIN_AREA_SIDE && c.height >= cast_core::MIN_AREA_SIDE)
            else {
                return self.fail(trf(
                    "The area {w}×{h} at {x},{y} is not on the monitor ({mw}×{mh}): nothing is recorded",
                    &[
                        ("w", c.width.to_string()),
                        ("h", c.height.to_string()),
                        ("x", c.x.to_string()),
                        ("y", c.y.to_string()),
                        ("mw", f.width.to_string()),
                        ("mh", f.height.to_string()),
                    ],
                ));
            };
            (w, h) = (c.width, c.height);
        }
        let settings =
            Settings { codec: self.codec, width: w & !1, height: h & !1, fps: self.fps, bitrate_kbps: self.bitrate_kbps, keyframe_interval_s: 2 };
        match cast_encode::open(self.kind, &settings, self.gl.take()) {
            Ok(enc) => {
                let Some(config) = avc::codec_config(self.codec, enc.parameter_sets()) else {
                    return self.fail(tr("The encoder gave no parameter sets").into());
                };
                let track = VideoTrack { codec: self.codec, width: settings.width, height: settings.height, config };
                let info = enc.info().clone();
                self.size = (settings.width, settings.height);
                self.encoder = Some(enc);
                // the other formats' encoders, on the main one's context; their tracks reach the writer before the start
                if !self.extras.is_empty() {
                    let tracks = self.open_extras();
                    let _ = self.mux.send(MuxMsg::Formats(tracks));
                }
                let _ = self.mux.send(MuxMsg::Start(track));
                if let Some(tx) = self.opened.take() {
                    let _ = tx.send(Ok((info, settings.width, settings.height)));
                }
            }
            // an area the encoder cannot take (too small for it): said in words, never the driver's raw status
            Err(e) if self.crop.is_some() && (e.0.contains("Dimension") || e.0.contains("NVENCSTATUS 8")) => self.fail(trf(
                "The area {w}×{h} is too small for the encoder {encoder}: choose a larger area",
                &[("w", settings.width.to_string()), ("h", settings.height.to_string()), ("encoder", self.kind.name().to_string())],
            )),
            Err(e) => self.fail(e.0),
        }
    }

    fn frame(&mut self, frame: &VideoFrame, received_ns: u64) -> Option<u64> {
        // the source gives (said while it does not: StalledSource)
        self.counters.source_seen_ns.fetch_max(received_ns, Ordering::Relaxed);
        self.counters.source_pictures.fetch_add(1, Ordering::Relaxed);
        // the recording's rate (one source: a scene's compositor draws at it): a source sending more frames (a 30 fps
        // one for a 10 fps recording) has the extra ones left out by their times, so the file has the rate it says
        // (round 30: 299 frames in 10.5 s at "10 fps"); an early one is held back (its buffer kept) and handed again at
        // its time unless a newer one comes: the last state of a change always goes in (round 31: a keystroke 10 ms
        // after a frame never showed)
        if self.encoder.is_some() && !self.counters.failed.load(Ordering::Acquire) {
            if let Some(pts) = self.pauses.media_ns(&self.clock, received_ns).and_then(|p| u64::try_from(p).ok()) {
                if let cast_core::rate::Offer::Hold { until } = self.rate.offer(pts) {
                    return Some(received_ns.saturating_add(until.saturating_sub(pts)));
                }
            }
        }
        if let Some(s) = &self.source {
            self.covers.settle(s);
        }
        if self.is_covered() {
            self.encode_cover(received_ns);
            return None;
        }
        self.covered = false;
        if let Some((pts, _)) = self.encode_main(frame, received_ns, true) {
            self.feed_live(frame, pts);
        }
        None
    }

    fn every(&self) -> Option<std::time::Duration> {
        self.source.as_ref().map(|_| COVER_EVERY)
    }

    /// Covered with no frame coming: the cover goes in all the same, once. And nothing at all from the source a moment
    /// into the recording: a black picture goes in, once, so the file has a picture that opens (F1: a video track without
    /// any frame made a file no player opens, "0 frames" and "Done"); the source's own first picture follows it.
    fn tick(&mut self, now_ns: u64) {
        if self.encoder.is_none() || self.counters.failed.load(Ordering::Acquire) {
            return;
        }
        let no_picture_yet = || {
            self.counters.frames.load(Ordering::Relaxed) == 0 && self.pauses.media_ns(&self.clock, now_ns).is_some_and(|m| m >= NO_PICTURE_BLACK_NS)
        };
        if !self.covered && (self.is_covered() || no_picture_yet()) {
            self.encode_cover(now_ns);
        }
    }

    fn skipped(&mut self) {
        self.counters.dropped.fetch_add(1, Ordering::Relaxed);
        // an empty buffer (a cursor that moved over a still screen): the source is there
        self.counters.source_seen_ns.fetch_max(monotonic_ns(), Ordering::Relaxed);
    }

    fn failed(&mut self, why: &str) {
        // a start still waiting for the encoder hears it now (a camera gone, no format in common), not after 10 s
        if let Some(tx) = self.opened.take() {
            let _ = tx.send(Err(why.to_string()));
        }
        fail_capture(why, &self.counters, &self.error, &*self.notify);
    }
}

struct AudioTrackState {
    timeline: AudioTimeline,
    /// The sample (of media time, at 48 kHz) of its next one, once it gave its first.
    at: Option<u64>,
    /// It gave something (what it gives before the recording's start is not).
    given: bool,
    /// Muted (`audio.mute`): its samples are made silent before they are encoded and offered to the live.
    mutes: MuteSwitch,
    /// Not the microphone: the computer's sound, a program's or a media file's (muted with the computer's sound).
    desktop: bool,
}

/// The file's sound track of the mix: the first ([`crate::mixdown`]). Each source's is after it, in order.
const MIX_TRACK: usize = crate::mixdown::MIX;

/// The mix's bitrate: what players, sites and the live hear.
const MIX_BITRATE: i32 = 160_000;

/// What lets every sound track out ([`crate::mixdown`]): the mix's encoder and each source's.
struct MixTrack {
    mixdown: crate::mixdown::Mixdown,
    encoder: OpusEncoder,
    sources: Vec<OpusEncoder>,
}

/// Where the 20 ms of each sound track go: its track in the file, and for the mix the live too, which carries it alone.
struct MixOut<'a> {
    encoder: &'a mut OpusEncoder,
    sources: &'a mut [OpusEncoder],
    pool: &'a Pool,
    mux: &'a SyncSender<MuxMsg>,
    counters: &'a Counters,
    live: &'a LiveSound,
    #[cfg(test)]
    heard: Option<&'a mpsc::Sender<(usize, u64, Vec<f32>)>>,
}

impl MixOut<'_> {
    fn send(&mut self, track: usize, pts: u64, pcm: &[f32]) {
        #[cfg(test)]
        if let Some(h) = self.heard {
            let _ = h.send((track, pts, pcm.to_vec()));
        }
        if track != MIX_TRACK {
            if let Some(enc) = self.sources.get_mut(track - MIX_TRACK - 1) {
                send_sound(enc, pcm, track, pts, self.pool, self.mux, self.counters);
            }
            return;
        }
        send_sound(self.encoder, pcm, MIX_TRACK, pts, self.pool, self.mux, self.counters);
        // (a reused buffer; never waits: a busy live loses it)
        if let Some(tap) = lock(self.live).as_ref() {
            let mut v = tap.pool.get();
            v.clear();
            v.extend_from_slice(pcm);
            offer_live(&tap.tx, crate::live::LiveIn::Pcm { track: 0, pts_ns: pts, pcm: v }, None, Some(&tap.recycle));
        }
    }
}

/// Encodes 20 ms for the file's sound track `track` and hands them to the writer, never waiting (a full queue counts a
/// drop). Whether they were encoded.
fn send_sound(enc: &mut OpusEncoder, pcm: &[f32], track: usize, pts_ns: u64, pool: &Pool, mux: &SyncSender<MuxMsg>, counters: &Counters) -> bool {
    let mut data = pool.get();
    if enc.encode_frame(pcm, &mut data).is_err() {
        return false;
    }
    let bytes = data.len() as u64;
    if offer(mux, MuxMsg::Audio { track, data, pts_ns }) {
        counters.audio_packets.fetch_add(1, Ordering::Relaxed);
        counters.audio_bytes.fetch_add(bytes, Ordering::Relaxed);
    } else {
        counters.audio_dropped.fetch_add(1, Ordering::Relaxed);
    }
    true
}

struct AudioState {
    live: LiveSound,
    clock: MediaClock,
    pauses: Arc<Pauses>,
    /// Each source's (its track in the file is the next one: the mix's is the first).
    tracks: Vec<AudioTrackState>,
    /// The mix (none without a source).
    mix: Option<MixTrack>,
    /// The sample of media time the clock was last at ([`AudioSink::tick`]): where every track ends at the least.
    now: u64,
    pool: Pool,
    mux: SyncSender<MuxMsg>,
    counters: Arc<Counters>,
    error: Arc<Mutex<Option<String>>>,
    notify: FailNotify,
    /// Test seam: what each track of the file is given to encode (its index in the file, its media time, its samples).
    #[cfg(test)]
    heard: Option<mpsc::Sender<(usize, u64, Vec<f32>)>>,
}

impl AudioState {
    /// The sound of a recording of `targets` (each a source, allowed by the person), and the file's sound tracks: the
    /// mix first, then each source's (none without a source).
    #[allow(clippy::too_many_arguments)]
    fn new(
        targets: &[(AudioTarget, String)],
        mutes: &MuteSwitch,
        live: LiveSound,
        clock: MediaClock,
        pauses: Arc<Pauses>,
        pool: Pool,
        mux: SyncSender<MuxMsg>,
        counters: Arc<Counters>,
        error: Arc<Mutex<Option<String>>>,
        notify: FailNotify,
    ) -> Result<(AudioState, Vec<AudioTrack>), String> {
        let mut audio_tracks = Vec::new();
        let mut mix = match targets.is_empty() {
            true => None,
            false => {
                let encoder = OpusEncoder::new(2, MIX_BITRATE).map_err(|e| e.0)?;
                audio_tracks.push(AudioTrack { channels: 2, pre_skip: encoder.pre_skip, input_sample_rate: 48_000, name: tr("Mix").to_string() });
                Some(MixTrack { mixdown: crate::mixdown::Mixdown::new(crate::mixdown::summed(targets)), encoder, sources: Vec::new() })
            }
        };
        let mut tracks = Vec::new();
        for (target, name) in targets {
            let enc = OpusEncoder::new(2, 128_000).map_err(|e| e.0)?;
            audio_tracks.push(AudioTrack { channels: 2, pre_skip: enc.pre_skip, input_sample_rate: 48_000, name: name.clone() });
            if let Some(m) = mix.as_mut() {
                m.sources.push(enc);
            }
            tracks.push(AudioTrackState {
                timeline: AudioTimeline::new(48_000, 10_000_000),
                at: None,
                given: false,
                mutes: mutes.clone(),
                desktop: is_computer_sound(target),
            });
        }
        let state = AudioState {
            live,
            clock,
            pauses,
            tracks,
            mix,
            now: 0,
            pool,
            mux,
            counters,
            error,
            notify,
            #[cfg(test)]
            heard: None,
        };
        Ok((state, audio_tracks))
    }

    /// Source `index`'s samples, placed (made silent while it is muted): on the grid of every track, where its own
    /// track and the mix take them, the very same samples ([`crate::mixdown`]).
    fn push(&mut self, index: usize, samples: &[f32]) {
        let AudioState { tracks, mix, live, pool, mux, counters, .. } = self;
        #[cfg(test)]
        let heard = self.heard.as_ref();
        let (Some(t), Some(m)) = (tracks.get_mut(index), mix.as_mut()) else { return };
        let Some(at) = t.at.as_mut() else { return };
        let ch = cast_capture::audio::CHANNELS;
        let MixTrack { mixdown, encoder, sources } = m;
        #[cfg(test)]
        let mut out = MixOut { encoder, sources, pool, mux, counters, live, heard };
        #[cfg(not(test))]
        let mut out = MixOut { encoder, sources, pool, mux, counters, live };
        // muted: silence in the samples' place (the track keeps its time; the file, the mix and the live get the same)
        let muted = t.mutes.is_muted(t.desktop);
        for part in samples.chunks(SILENCE.len()) {
            let pcm = if muted { &SILENCE[..part.len()] } else { part };
            mixdown.add(index, *at, pcm, &mut |k, p, s| out.send(k, p, s));
            *at += (part.len() / ch) as u64;
        }
        t.given |= !samples.is_empty();
    }
}

impl Drop for AudioState {
    /// The end of the sound (the capture stopped, before the writer is told to finish): what the mix still holds goes
    /// out, so it lasts as long as its sources. Not after a failure: the recording is over.
    fn drop(&mut self) {
        if self.counters.failed.load(Ordering::Acquire) {
            return;
        }
        let AudioState { mix, live, pool, mux, counters, now, .. } = self;
        #[cfg(test)]
        let heard = self.heard.as_ref();
        if let Some(MixTrack { mixdown, encoder, sources }) = mix.as_mut() {
            #[cfg(test)]
            let mut out = MixOut { encoder, sources, pool, mux, counters, live, heard };
            #[cfg(not(test))]
            let mut out = MixOut { encoder, sources, pool, mux, counters, live };
            mixdown.finish(*now, &mut |k, p, s| out.send(k, p, s));
        }
    }
}

/// A capture callback or thread panicked: the recording is over (said now, with why), the capture threads see
/// `failed` and stop, and the daemon is not taken down with it.
fn fail_capture(why: &str, counters: &Counters, error: &Mutex<Option<String>>, notify: &dyn Fn(String)) {
    let text = format!("{}: {why}", tr("The capture crashed"));
    counters.failed.store(true, Ordering::Release);
    {
        let mut slot = lock(error);
        slot.get_or_insert_with(|| text.clone());
    }
    notify(text);
}

/// Zeros for inserted silence (one 20 ms stereo frame).
static SILENCE: [f32; FRAME_SAMPLES * 2] = [0.0; FRAME_SAMPLES * 2];

impl AudioSink for AudioState {
    fn failed(&mut self, why: &str) {
        fail_capture(why, &self.counters, &self.error, &*self.notify);
    }

    /// The recording's clock: every track goes on to it (a while behind), silent where no sound came, even with none.
    fn tick(&mut self, now_ns: u64) {
        if self.counters.failed.load(Ordering::Acquire) {
            return;
        }
        // (in a pause the media's time stands still)
        let Some(media) = self.pauses.media_ns(&self.clock, now_ns) else { return };
        self.now = self.now.max(crate::mixdown::sample_at(media.max(0) as u64));
        let AudioState { mix, live, pool, mux, counters, now, .. } = self;
        #[cfg(test)]
        let heard = self.heard.as_ref();
        if let Some(MixTrack { mixdown, encoder, sources }) = mix.as_mut() {
            #[cfg(test)]
            let mut out = MixOut { encoder, sources, pool, mux, counters, live, heard };
            #[cfg(not(test))]
            let mut out = MixOut { encoder, sources, pool, mux, counters, live };
            mixdown.tick(*now, &mut |k, p, s| out.send(k, p, s));
        }
    }

    fn samples(&mut self, index: usize, pcm: &[f32], frames: usize, first_ns: i64) {
        if self.counters.failed.load(Ordering::Acquire) {
            return;
        }
        // what comes from the microphone, before the pause or the mute takes it out
        if self.tracks.get(index).is_some_and(|t| !t.desktop) {
            let now = cast_core::clock::monotonic_ns();
            self.counters.mic_any_ns.store(now, Ordering::Relaxed);
            if pcm.iter().any(|s| *s != 0.0) {
                self.counters.mic_sound_ns.store(now, Ordering::Relaxed);
            }
        }
        let media = if first_ns >= 0 {
            // sound taken during a pause is left out, like the frames
            match self.pauses.media_ns(&self.clock, first_ns as u64) {
                Some(m) => m,
                None => return,
            }
        } else {
            first_ns - self.clock.origin_ns() as i64
        };
        let Some(t) = self.tracks.get_mut(index) else { return };
        let ch = cast_capture::audio::CHANNELS;
        let placed = t.timeline.place(media, frames as u64);
        // its first sample's place: every one after follows on, counted
        if t.at.is_none() {
            t.at = t.timeline.start_ns().map(|s| crate::mixdown::sample_at(s.max(0) as u64));
        }
        match placed {
            Placement::Append => self.push(index, pcm),
            Placement::Silence(n) => {
                self.counters.audio_corrections.fetch_add(1, Ordering::Relaxed);
                // (nothing there: silence on its track, and in the mix)
                if let Some(at) = t.at.as_mut() {
                    *at += n;
                }
                self.push(index, pcm);
            }
            Placement::Skip(n) => {
                let skip = (n as usize * ch).min(pcm.len());
                if t.timeline.start_ns().is_some() && n > 0 && t.given {
                    self.counters.audio_corrections.fetch_add(1, Ordering::Relaxed);
                }
                self.push(index, &pcm[skip..]);
            }
        }
    }
}

/// How many audio packets (20 ms each) wait for the video track before the oldest news is dropped.
const EARLY_AUDIO_MAX: usize = 2000;

/// Opens the writer once the video track is known.
type Opener = Box<dyn FnOnce(&cast_mux::Config) -> std::io::Result<Writer> + Send>;

/// The file cannot be written: remember why (visible in `Status::error`), tell the capture threads to stop, and drop
/// the writer without finishing it (what is on disk stays playable up to its last complete fragment).
fn fail_mux(
    e: String,
    failure: &mut Option<String>,
    error: &Mutex<Option<String>>,
    counters: &Counters,
    writer: &mut Option<Writer>,
    notify: &dyn Fn(String),
) {
    counters.failed.store(true, Ordering::Release);
    {
        let mut slot = lock(error);
        slot.get_or_insert_with(|| e.clone());
    }
    failure.get_or_insert(e.clone());
    // the person is told now, not when they stop (the daemon also stops the capture), before anything of the writer
    // goes: nothing here waits for the disk (round 32: told 4 s late, never with a stuck disk)
    notify(e);
    // given up: what its publisher was given goes on alone, never waited for (`cast_mux::Writer`'s publisher)
    drop(writer.take());
}

/// A start whose file is open ([`Recorder::prepare`]) and whose slow part ([`Starting::start`]) is still to come.
pub struct Starting {
    options: RecordOptions,
    file: std::fs::File,
    /// The hidden replacement's path, when this start replaces a recording.
    tmp: Option<PathBuf>,
    ours: Option<std::fs::File>,
    /// What this start opened: the new file, or the hidden replacement.
    path: PathBuf,
    /// The other formats' files (9:16, 1:1), opened with it.
    formats: Vec<FormatFile>,
}

impl Starting {
    /// The slow part of the start: the encoder, the compositor, the capture. A panic in it (an encoder, a driver) is an
    /// error of the environment, and nothing is left behind.
    pub fn start(self, notify: FailNotify) -> Result<Recorder, StartError> {
        let Starting { options, file, tmp, ours, path, formats } = self;
        let formats_ours: Vec<(Option<std::fs::File>, PathBuf)> = formats.iter().map(|f| (f.file.try_clone().ok(), f.at().to_path_buf())).collect();
        let started =
            std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| Recorder::start_with_file(options, file, formats, notify, ours.as_ref(), tmp)))
                .unwrap_or_else(|p| Err(format!("{}: {}", tr("The start failed unexpectedly"), cast_capture::guard::panic_text(&*p))));
        started.map_err(StartError::environment).inspect_err(|_| {
            // nothing was recorded: do not leave an empty file behind (ours, by identity: never another file of that name)
            if let Some(f) = &ours {
                cast_mux::remove_if_ours_and_unrecorded(f, &path);
            }
            for (f, at) in &formats_ours {
                if let Some(f) = f {
                    cast_mux::remove_if_ours_and_unrecorded(f, at);
                }
            }
        })
    }

    /// Undoes what this start opened (the new file, or the hidden replacement; the old recording is never touched), by
    /// identity: never another file of that name. For a start abandoned while its slow part is still under way.
    pub fn undoer(&self) -> impl FnOnce() + Send + 'static {
        let (ours, path) = (self.ours.as_ref().and_then(|f| f.try_clone().ok()), self.path.clone());
        // the other formats' files too (each by identity)
        let formats: Vec<(Option<std::fs::File>, PathBuf)> = self.formats.iter().map(|f| (f.file.try_clone().ok(), f.at().to_path_buf())).collect();
        move || {
            if let Some(f) = ours {
                cast_mux::remove_if_ours(&f, &path);
            }
            for (f, at) in formats {
                if let Some(f) = f {
                    cast_mux::remove_if_ours(&f, &at);
                }
            }
        }
    }
}

/// What another video file of a recording shows: another format of the scene (9:16, 1:1), with the recording's sound,
/// or one of its sources alone (its ISO file: the picture only, the sound has ISO files of its own).
#[derive(Clone, Debug, PartialEq)]
enum Shows {
    Format(Format),
    Alone { iso: crate::scene::IsoSource, name: String },
}

impl Shows {
    /// Its name in what is said of it ("9:16", "ISO tela DP-1").
    fn name(&self) -> String {
        match self {
            Shows::Format(f) => f.name().to_string(),
            Shows::Alone { name, .. } => format!("ISO {name}"),
        }
    }

    /// Its picture's size in a scene whose canvas is `main` (a source alone: the canvas's).
    fn canvas(&self, main: (u32, u32)) -> (u32, u32) {
        match self {
            Shows::Format(f) => f.canvas(main),
            Shows::Alone { .. } => main,
        }
    }

    fn is_format(&self) -> bool {
        matches!(self, Shows::Format(_))
    }
}

/// Another video file than the main one (another format, a source alone), opened with the main one before anything
/// starts.
struct FormatFile {
    shows: Shows,
    /// Its name.
    path: PathBuf,
    /// Where it was opened when it replaces an old recording's (hidden beside it; put in place with the main one).
    tmp: Option<PathBuf>,
    file: std::fs::File,
}

impl FormatFile {
    /// Where it is being written.
    fn at(&self) -> &std::path::Path {
        self.tmp.as_deref().unwrap_or(&self.path)
    }
}

/// Opens the other formats' files of `options` next to its recording, then the files of its sources alone (video ISO):
/// each a replacement of the old one when the main file replaces its old recording (`replacing`) and there is one, a
/// new file otherwise; a file already there that is not replaced refuses the start, as the main one does (and what was
/// opened for it goes).
fn open_format_files(options: &RecordOptions, replacing: bool) -> Result<Vec<FormatFile>, StartError> {
    let mut out: Vec<FormatFile> = Vec::new();
    let formats = options.format_paths().into_iter().map(|(f, p)| (Shows::Format(f), p));
    // (more sources than are recorded alone: none is, and the status says why)
    let alone = options.video_isos().0.into_iter().map(|(iso, name, p)| (Shows::Alone { iso, name }, p));
    for (shows, path) in formats.chain(alone) {
        let opened = if replacing && std::fs::symlink_metadata(&path).is_ok() {
            cast_mux::open_replacement(&path).map(|(f, tmp)| (f, Some(tmp)))
        } else {
            cast_mux::open_output(&path, false).map(|f| (f, None))
        };
        match opened {
            Ok((file, tmp)) => out.push(FormatFile { shows, path, tmp, file }),
            Err(e) => {
                for f in &out {
                    cast_mux::remove_if_ours_and_unrecorded(&f.file, f.at());
                }
                let name = path.file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_default();
                return Err(StartError::request(if e.kind() == std::io::ErrorKind::AlreadyExists {
                    trf("The file {name} already exists", &[("name", name)])
                } else {
                    format!("{}: {e}", path.display())
                }));
            }
        }
    }
    Ok(out)
}

/// What the writer does besides the recording: the replay buffer, the ISO sound files, the other formats' files, and
/// the old recording the new one replaces once it has frames (temporary path, final path).
#[derive(Default)]
struct MuxExtras {
    replay: Option<SharedReplay>,
    iso_paths: Vec<PathBuf>,
    /// The sound track of the first ISO file (the others follow): 1 in a recording, whose first track is the mix.
    iso_from: usize,
    /// The other formats' files (in the order of their frames' `k`), and their counters.
    formats: Vec<(FormatFile, Arc<OutputCounters>)>,
    swap: Option<(PathBuf, PathBuf)>,
    markers: Option<Arc<MarkerBook>>,
    /// The replacement may take the old recording's place only once this is set: the start was published (a start
    /// still under way can be cancelled, and then the old one stays). None: at once.
    placeable: Option<Arc<AtomicBool>>,
    /// The media time now (None while paused): when nothing comes for a moment the writer is told the time goes on
    /// ([`Writer::tick`]: a still screen without sound still reaches the disk).
    media_now: Option<MediaNow>,
    /// The media time the recording stands at while paused (None while it runs): at each pause the writers close their
    /// fragment, so a crash during a long pause loses nothing of before it ([`Writer::close_fragment`], F21).
    paused_at: Option<MediaNow>,
    /// Set when the recording stops: its writers (the file, the ISO files) are told, so that from then on, held in a
    /// sync by their disk while the file is finished, they count in that disk's limit (`cast_mux::Writer::released_by`).
    released: Option<Arc<AtomicBool>>,
    /// Test seam: called with each ISO writer as it opens.
    #[cfg(test)]
    on_iso: Option<OnWriter>,
    /// Test seam: the writer fails after this many frames (a disk that fills up).
    #[cfg(test)]
    fail_after_frames: Option<u32>,
    /// Test seam: the writer fails after this many sound packets.
    #[cfg(test)]
    fail_after_packets: Option<u32>,
}

/// The writer's side of another video file (another format, a source alone): its open file until its writer takes it
/// at the start, the writer, and whether a frame reached it.
struct FormatOut {
    shows: Shows,
    path: PathBuf,
    at: PathBuf,
    replacing: bool,
    file: Option<std::fs::File>,
    /// A handle on it, to remove it by identity when nothing was recorded in it.
    ours: Option<std::fs::File>,
    track: Option<VideoTrack>,
    writer: Option<Writer>,
    wrote_frame: bool,
    counters: Arc<OutputCounters>,
}

impl FormatOut {
    /// Its file could not be written (or its writer opened): it stops alone, the recording goes on, and it is said.
    fn fail(&mut self, why: String) {
        let text = trf("The {format} file stopped: {why}", &[("format", self.shows.name()), ("why", why)]);
        eprintln!("{text}");
        lock(&self.counters.error).get_or_insert(text);
        self.writer = None;
    }

    /// Removes what of it this recording created, when nothing was recorded in it (never another file at its name).
    fn remove_if_empty(&self) {
        if let Some(f) = &self.ours {
            cast_mux::remove_if_ours_and_unrecorded(f, &self.at);
        }
    }
}
/// Test seam: what is done with a writer as it opens.
#[cfg(test)]
type OnWriter = Arc<dyn Fn(&Writer) + Send + Sync>;

/// What a status says that is not in memory, read each second by a thread of its own ([`View::status`] is all memory:
/// it never touches the filesystem nor a driver, round 36).
#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct Sampled {
    cpu_ns: u64,
    rss_mb: f64,
    gpu: Option<u32>,
    encoder: Option<u32>,
}

impl Sampled {
    /// Read now, and then each second by a thread that ends with the recording (when nothing holds them any more).
    fn started() -> Arc<Mutex<Sampled>> {
        let read = |nvml: Option<&Nvml>| {
            let (gpu, encoder) = nvml.map(Nvml::sample).unwrap_or((None, None));
            Sampled { cpu_ns: stats::cpu_time_ns(), rss_mb: stats::rss_mb(), gpu, encoder }
        };
        let shared = Arc::new(Mutex::new(read(None)));
        let weak = Arc::downgrade(&shared);
        let _ = std::thread::Builder::new().name("cast-sample".into()).spawn(move || {
            let nvml = Nvml::open();
            while let Some(s) = weak.upgrade() {
                let now = read(nvml.as_ref());
                *lock(&s) = now;
                drop(s);
                std::thread::sleep(std::time::Duration::from_secs(1));
            }
        });
        shared
    }
}

/// The replay buffer: the mux fills it, a clip copies it. It lives in memory, shared: a copy never waits for the mux,
/// which may be held by its disk (round 35: a clip asked on a stuck disk waited 5 s for the mux under the daemon's
/// lock, and then said, falsely, that the buffer was empty). The file's configuration is there once its video track is
/// known.
pub(crate) struct Replay {
    ring: crate::replay::Ring,
    config: Option<cast_mux::Config>,
}

pub(crate) type SharedReplay = Arc<Mutex<Replay>>;

impl Replay {
    pub(crate) fn shared(ring: crate::replay::Ring) -> SharedReplay {
        Arc::new(Mutex::new(Replay { ring, config: None }))
    }
}

/// The media time now, None while paused.
type MediaNow = Arc<dyn Fn() -> Option<u64> + Send + Sync>;

/// The media time of a recording now (its clock, its pauses taken off; None while paused): what the mux tells the
/// writer when nothing comes ([`Writer::tick`]).
fn recording_media_now(clock: MediaClock, pauses: Arc<Pauses>) -> MediaNow {
    Arc::new(move || pauses.media_ns(&clock, monotonic_ns()).and_then(|n| u64::try_from(n).ok()))
}

/// The media time a recording stands at while paused (None while it runs): when the mux closes its fragments.
fn recording_paused_at(clock: MediaClock, pauses: Arc<Pauses>) -> MediaNow {
    Arc::new(move || pauses.is_paused().then(|| pauses.media_now(&clock).max(0) as u64))
}

/// What a recording's mux is given besides its file and channels.
fn recording_extras(
    replay: Option<SharedReplay>,
    iso_paths: Vec<PathBuf>,
    swap: Option<(PathBuf, PathBuf)>,
    markers: Arc<MarkerBook>,
    placeable: Arc<AtomicBool>,
    media_now: MediaNow,
    released: Arc<AtomicBool>,
) -> MuxExtras {
    MuxExtras {
        replay,
        iso_paths,
        iso_from: MIX_TRACK + 1,
        formats: Vec::new(),
        swap,
        markers: Some(markers),
        placeable: Some(placeable),
        media_now: Some(media_now),
        // (set by the caller, which has the pauses)
        paused_at: None,
        released: Some(released),
        #[cfg(test)]
        on_iso: None,
        #[cfg(test)]
        fail_after_frames: None,
        #[cfg(test)]
        fail_after_packets: None,
    }
}

/// How long the mux waits for something before telling the writer the time goes on.
const MUX_TICK: std::time::Duration = std::time::Duration::from_millis(250);

fn mux_thread(
    open: Opener,
    audio: Vec<AudioTrack>,
    rx: Receiver<MuxMsg>,
    recycle_video: SyncSender<Vec<u8>>,
    recycle_audio: SyncSender<Vec<u8>>,
    counters: Arc<Counters>,
    error: Arc<Mutex<Option<String>>>,
    notify: FailNotify,
    extras: MuxExtras,
) -> Result<Summary, String> {
    #[cfg(test)]
    let (fail_after, mut frames_in) = (extras.fail_after_frames, 0u32);
    #[cfg(test)]
    let (fail_after_packets, mut packets_in) = (extras.fail_after_packets, 0u32);
    #[cfg(test)]
    let on_iso = extras.on_iso.clone();
    let MuxExtras { replay, iso_paths, iso_from, formats, mut swap, markers, placeable, media_now, paused_at, released, .. } = extras;
    // the pause whose fragments were closed (its media time): each pause closes them once
    let mut closed_at: Option<u64> = None;
    let release = |w: &Writer| {
        if let Some(r) = &released {
            w.released_by(r.clone());
        }
    };
    let may_place = || placeable.as_ref().is_none_or(|p| p.load(Ordering::Acquire));
    // the other formats' files: a writer each once its track is known; one that fails stops alone
    let mut outs: Vec<FormatOut> = formats
        .into_iter()
        .map(|(f, counters)| FormatOut {
            shows: f.shows.clone(),
            at: f.at().to_path_buf(),
            replacing: f.tmp.is_some(),
            path: f.path,
            ours: f.file.try_clone().ok(),
            file: Some(f.file),
            track: None,
            writer: None,
            wrote_frame: false,
            counters,
        })
        .collect();
    let markers = markers.as_deref();
    // sound reached the file (a recording whose encoder lost every frame still has its sound)
    let mut wrote_audio = false;
    // the ISO sound files: one audio-only writer per track; one that fails stops alone, the recording goes on
    let mut iso: Vec<Option<Writer>> = Vec::new();
    // ISO files this recording created (not replacements): removed if no frame ever came
    let mut iso_created: Vec<PathBuf> = Vec::new();
    let mut wrote_frame = false;
    // ISO files that replace old ones (temporary, final), put in place with the main file
    let mut iso_swaps: Vec<(PathBuf, PathBuf)> = Vec::new();
    let mut open = Some(open);
    let mut writer: Option<Writer> = None;
    let mut failure: Option<String> = None;
    // audio that comes before the video track is known (the encoder opens on the first format)
    let mut early: VecDeque<(usize, Vec<u8>, u64)> = VecDeque::new();
    let mut fragments_seen = 0;
    let mut discard = false;
    let mut live: Option<LiveTap> = None;
    // the video track, once known (a live started later gets its header from it)
    let mut video_track: Option<VideoTrack> = None;
    // After a failure the loop keeps draining, so the capture side never blocks and buffers keep cycling.
    loop {
        let msg = match rx.recv_timeout(MUX_TICK) {
            Ok(m) => m,
            // nothing came for a moment, nothing is waiting: the time goes on for the writer. Only then: never before a
            // message waiting in the queue (the mux behind a slow disk is no still screen: round 31)
            Err(mpsc::RecvTimeoutError::Timeout) => {
                if let (Some(w), Some(now), None) = (writer.as_mut(), media_now.as_ref().and_then(|f| f()), failure.as_ref()) {
                    if let Err(e) = w.tick(now) {
                        fail_mux(e.to_string(), &mut failure, &error, &counters, &mut writer, &*notify);
                    }
                }
                // paused: what came before the pause goes to disk now, in every file (the pause may last long)
                if let Some(at) = paused_at.as_ref().and_then(|f| f()).filter(|at| closed_at != Some(*at)) {
                    closed_at = Some(at);
                    if let (Some(w), None) = (writer.as_mut(), failure.as_ref()) {
                        if let Err(e) = w.close_fragment(at) {
                            fail_mux(e.to_string(), &mut failure, &error, &counters, &mut writer, &*notify);
                        }
                    }
                    for o in outs.iter_mut() {
                        if let Some(Err(e)) = o.writer.as_mut().map(|w| w.close_fragment(at)) {
                            o.fail(e.to_string());
                        }
                    }
                    for slot in iso.iter_mut() {
                        if let Some(Err(e)) = slot.as_mut().map(|w| w.close_fragment(at)) {
                            note_iso_error(&error, &counters, e.to_string());
                            *slot = None;
                        }
                    }
                }
                // (fragments are published off this thread: the first one with video may have reached the disk since)
                if writer.as_ref().is_some_and(|w| w.video_fragments() > 0) && may_place() {
                    put_in_place(&mut swap, &mut iso_swaps, &counters.replace_warning, markers);
                }
                continue;
            }
            Err(mpsc::RecvTimeoutError::Disconnected) => break,
        };
        if failure.is_some() {
            match msg {
                MuxMsg::Finish => break,
                MuxMsg::Discard => {
                    discard = true;
                    break;
                }
                MuxMsg::EndAt(_) => {}
                MuxMsg::Video { data, .. } | MuxMsg::FormatVideo { data, .. } => {
                    let _ = recycle_video.try_send(data);
                }
                MuxMsg::Audio { data, .. } => {
                    let _ = recycle_audio.try_send(data);
                }
                MuxMsg::Start(_) | MuxMsg::Live(_) | MuxMsg::Formats(_) => {}
            }
            continue;
        }
        match msg {
            MuxMsg::Live(tap) => {
                live = tap;
                if let (Some(t), Some(v)) = (&live, video_track.as_ref()) {
                    t.header(v);
                }
            }
            MuxMsg::Formats(tracks) => {
                for (o, track) in outs.iter_mut().zip(tracks) {
                    o.track = track;
                }
            }
            MuxMsg::FormatVideo { k, data, pts_ns, key } => {
                if let Some(o) = outs.get_mut(k) {
                    if let Some(w) = o.writer.as_mut() {
                        match w.write_video(&data, pts_ns, key) {
                            Ok(()) => o.wrote_frame = true,
                            Err(e) => o.fail(e.to_string()),
                        }
                    }
                }
                let _ = recycle_video.send(data);
            }
            MuxMsg::Start(video) => {
                if let Some(t) = &live {
                    t.header(&video);
                }
                video_track = Some(video.clone());
                let config = cast_mux::Config { video: Some(video), audio: audio.clone(), fragment_ns: KEYFRAME_NS, sync: true };
                // (for the replay clips: written at once, no sync of each fragment)
                if let Some(r) = &replay {
                    lock(r).config = Some(cast_mux::Config { sync: false, ..config.clone() });
                }
                // each other format's file gets its writer (its own picture, the same sound), each source alone's too (its
                // picture only); one whose encoder could not open goes now, with nothing in it
                for o in &mut outs {
                    let (Some(track), Some(file)) = (o.track.take(), o.file.take()) else {
                        o.remove_if_empty();
                        continue;
                    };
                    let sound = if o.shows.is_format() { audio.clone() } else { Vec::new() };
                    let c = cast_mux::Config { video: Some(track), audio: sound, fragment_ns: KEYFRAME_NS, sync: true };
                    match Writer::from_file(file, &c) {
                        Ok(w) => {
                            o.writer = Some(w);
                            // a replacement takes the old one's place with the main file, at its first fragment
                            if o.replacing {
                                iso_swaps.push((o.at.clone(), o.path.clone()));
                            }
                        }
                        Err(e) => {
                            o.fail(e.to_string());
                            o.remove_if_empty();
                        }
                    }
                }
                for (i, p) in iso_paths.iter().enumerate() {
                    let Some(track) = audio.get(iso_from + i) else { break };
                    let c = cast_mux::Config { video: None, audio: vec![track.clone()], fragment_ns: KEYFRAME_NS, sync: true };
                    // replacing a recording (approved overwrite) replaces its ISO files the same way: written beside
                    // them, put in place with the main file at its first frame
                    let opened = if swap.is_some() && std::fs::symlink_metadata(p).is_ok() {
                        // only a writer that opened replaces anything: a file whose header failed goes
                        cast_mux::open_replacement(p).and_then(|(f, tmp)| match Writer::from_file(f, &c) {
                            Ok(w) => {
                                iso_swaps.push((tmp, p.clone()));
                                Ok(w)
                            }
                            Err(e) => {
                                let _ = std::fs::remove_file(&tmp);
                                Err(e)
                            }
                        })
                    } else {
                        Writer::create(p, &c, false).inspect(|_| iso_created.push(p.clone()))
                    };
                    iso.push(match opened {
                        Ok(w) => {
                            release(&w);
                            #[cfg(test)]
                            if let Some(f) = &on_iso {
                                f(&w);
                            }
                            Some(w)
                        }
                        Err(e) => {
                            note_iso_error(&error, &counters, format!("{}: {e}", p.display()));
                            None
                        }
                    });
                }
                let Some(open) = open.take() else { continue };
                match open(&config) {
                    Ok(mut w) => {
                        release(&w);
                        let mut result = Ok(());
                        for (track, data, pts) in early.drain(..) {
                            if result.is_ok() {
                                result = w.write_audio(track, &data, pts, FRAME_SAMPLES as u32);
                                wrote_audio |= result.is_ok();
                            }
                            // where any other sound goes: its ISO file and the replay too (round 34: sound that came
                            // before the encoder opened went to the main file only, and the ISO file started up to
                            // half a second later)
                            if let Some(slot) = track.checked_sub(iso_from).and_then(|k| iso.get_mut(k)) {
                                if let Some(iw) = slot.as_mut() {
                                    if let Err(e) = iw.write_audio(0, &data, pts, FRAME_SAMPLES as u32) {
                                        note_iso_error(&error, &counters, e.to_string());
                                        *slot = None;
                                    }
                                }
                            }
                            if let Some(r) = &replay {
                                lock(r).ring.push_audio(track, &data, pts);
                            }
                            write_format_audio(&mut outs, track, &data, pts);
                            let _ = recycle_audio.try_send(data);
                        }
                        match result {
                            Ok(()) => writer = Some(w),
                            Err(e) => fail_mux(e.to_string(), &mut failure, &error, &counters, &mut writer, &*notify),
                        }
                    }
                    Err(e) => fail_mux(e.to_string(), &mut failure, &error, &counters, &mut writer, &*notify),
                }
            }
            MuxMsg::Video { data, pts_ns, key, arrived_ns } => {
                if let Some(w) = writer.as_mut() {
                    match w.write_video(&data, pts_ns, key) {
                        Ok(()) => {
                            wrote_frame = true;
                            // the new recording takes the old one's place once its first fragment is ON DISK (synced):
                            // never before, so a start cancelled, a crash or a power cut in the first seconds loses
                            // nothing; the old recording stays until a playable new one exists
                            if w.video_fragments() > 0 && may_place() {
                                put_in_place(&mut swap, &mut iso_swaps, &counters.replace_warning, markers);
                            }
                            let d = monotonic_ns().saturating_sub(arrived_ns);
                            Counters::add_max(&counters.disk_ns_sum, &counters.disk_ns_max, d);
                            counters.disk_samples.fetch_add(1, Ordering::Relaxed);
                            if key {
                                fragments_seen += 1;
                                counters.fragments.store(fragments_seen, Ordering::Relaxed);
                            }
                            #[cfg(test)]
                            {
                                frames_in += 1;
                                if fail_after == Some(frames_in) {
                                    fail_mux("injected write failure".into(), &mut failure, &error, &counters, &mut writer, &*notify);
                                }
                            }
                        }
                        Err(e) => fail_mux(e.to_string(), &mut failure, &error, &counters, &mut writer, &*notify),
                    }
                    if let Some(r) = &replay {
                        let mut r = lock(r);
                        r.ring.push_video(&data, pts_ns, key);
                        counters.replay_ms.store((r.ring.held_s() * 1000.0) as u64, Ordering::Relaxed);
                    }
                }
                if let Some(t) = live.as_ref().filter(|t| pts_ns >= t.from_ns) {
                    // the live's copy, in its FLV form, from its own pool (never waits: a busy live loses the frame and
                    // waits for the next keyframe on its side)
                    let mut body = t.pool.get();
                    crate::live::video_body_into(&data, key, &mut body);
                    offer_live(&t.tx, crate::live::LiveIn::Video { body, pts_ns, key }, Some(&t.recycle), None);
                }
                let _ = recycle_video.try_send(data);
            }
            MuxMsg::Audio { track, data, pts_ns } => match writer.as_mut() {
                Some(w) => {
                    match w.write_audio(track, &data, pts_ns, FRAME_SAMPLES as u32) {
                        Ok(()) => {
                            wrote_audio = true;
                            // a cut on time (a still screen) can put the first fragment with video on disk: in place now
                            if w.video_fragments() > 0 && may_place() {
                                put_in_place(&mut swap, &mut iso_swaps, &counters.replace_warning, markers);
                            }
                        }
                        Err(e) => fail_mux(e.to_string(), &mut failure, &error, &counters, &mut writer, &*notify),
                    }
                    #[cfg(test)]
                    {
                        packets_in += 1;
                        if fail_after_packets == Some(packets_in) {
                            fail_mux("injected write failure".into(), &mut failure, &error, &counters, &mut writer, &*notify);
                        }
                    }
                    if let Some(r) = &replay {
                        lock(r).ring.push_audio(track, &data, pts_ns);
                    }
                    if let Some(slot) = track.checked_sub(iso_from).and_then(|k| iso.get_mut(k)) {
                        if let Some(w) = slot.as_mut() {
                            if let Err(e) = w.write_audio(0, &data, pts_ns, FRAME_SAMPLES as u32) {
                                note_iso_error(&error, &counters, e.to_string());
                                *slot = None;
                            }
                        }
                    }
                    // the same sound, encoded once, in every format's file
                    write_format_audio(&mut outs, track, &data, pts_ns);
                    let _ = recycle_audio.try_send(data);
                }
                None if early.len() < EARLY_AUDIO_MAX => early.push_back((track, data, pts_ns)),
                None => {
                    // the video track never came: the packet is lost, and it is counted like any other drop
                    counters.audio_dropped.fetch_add(1, Ordering::Relaxed);
                    let _ = recycle_audio.try_send(data);
                }
            },
            MuxMsg::EndAt(ns) => {
                if let Some(w) = writer.as_mut() {
                    w.end_at(ns);
                }
                // every format ends at the same moment
                for w in outs.iter_mut().filter_map(|o| o.writer.as_mut()) {
                    w.end_at(ns);
                }
            }
            MuxMsg::Finish => break,
            MuxMsg::Discard => {
                discard = true;
                break;
            }
        }
    }
    // What the file holds decides. With nothing (no frame, no sound), what this recording opened or created goes and
    // the old recording (if any) stays. Anything recorded is kept: a new file with frames or sound is finished at its
    // name; a replacement takes the old recording's place only with a picture, and one with sound but no frame (an
    // encoder that lost them all) keeps that sound beside the old recording, under a name of its own, never deleted.
    let replacing = swap.is_some();
    // a start that was cancelled keeps nothing either: never in the old recording's place (the person did not start it)
    if discard || !(wrote_frame || wrote_audio) {
        drop(writer.take());
        iso.clear();
        let mut ours: Vec<PathBuf> = std::mem::take(&mut iso_swaps).into_iter().map(|(t, _)| t).chain(swap.take().map(|(t, _)| t)).collect();
        ours.extend(iso_created);
        remove_ours(&ours);
        // the other formats' files go with it (each still ours: never another file at its name)
        for o in &mut outs {
            o.writer = None;
            if let Some(f) = &o.ours {
                cast_mux::remove_if_ours(f, &o.at);
            }
        }
        if discard {
            return Err(tr("The start was cancelled").into());
        }
        return Err(failure.unwrap_or_else(|| tr("No video frame arrived").to_string()));
    }
    for w in iso.into_iter().flatten() {
        if let Err(e) = w.finish() {
            note_iso_error(&error, &counters, e.to_string());
        }
    }
    // the other formats' files are finished before the main one is put in place (a short recording's go with it); one
    // that never got a frame goes, and an old one it was to replace stays
    for o in &mut outs {
        let Some(w) = o.writer.take() else { continue };
        if !o.wrote_frame {
            drop(w);
            iso_swaps.retain(|(t, _)| t != &o.at);
            // (its sound alone is the main file's: nothing of it is lost)
            if let Some(f) = &o.ours {
                cast_mux::remove_if_ours(f, &o.at);
            }
            lock(&o.counters.error).get_or_insert_with(|| tr("No video frame arrived").to_string());
            continue;
        }
        if let Err(e) = w.finish() {
            o.fail(e.to_string());
        }
    }
    // (the markers' last list on disk with the file; and once more after it takes its place, below)
    let flush_markers = || {
        if let Some(m) = markers {
            m.flush();
        }
    };
    flush_markers();
    let finished = match (failure, writer) {
        (Some(e), _) => Err(e),
        (None, Some(w)) => w.finish().map_err(|e| {
            let e = e.to_string();
            fail_mux(e.clone(), &mut None, &error, &counters, &mut None, &|_| {});
            e
        }),
        (None, None) => Err(tr("No video frame arrived").into()),
    };
    // (a start never published that ends anyway is kept beside the old recording below, never in its place)
    if finished.is_ok() && !(replacing && !wrote_frame) && (!replacing || may_place()) {
        // a short recording that ended before its first fragment: finished (on disk) now, so it takes the old one's place now
        put_in_place(&mut swap, &mut iso_swaps, &counters.replace_warning, markers);
        flush_markers();
        return finished;
    }
    // a replacement not in place (sound but no picture, or the writer failed, a full disk): the old recording and its
    // ISO files stay; whatever this one recorded is kept beside them under names of its own (with its markers), never
    // deleted; only hidden files with nothing in them go
    let Some((tmp, final_path)) = swap.take() else { return finished };
    // a start that ended before it was published (a panic, nobody publishing) is kept under a name that says so
    let unstarted = finished.is_ok() && wrote_frame && !may_place();
    let label = if unstarted {
        tr("not started")
    } else if wrote_frame {
        tr("unfinished")
    } else {
        tr("sound only")
    };
    let mut kept: Vec<PathBuf> = keep_or_remove(&tmp, &final_path, label).into_iter().collect();
    for (t, f) in iso_swaps.drain(..) {
        kept.extend(keep_or_remove(&t, &f, label));
    }
    if let (Some(m), Some(k)) = (markers, kept.first()) {
        m.write_for(k);
    }
    let why = match &finished {
        Err(e) => e.clone(),
        Ok(_) if unstarted => tr("The recording never started").to_string(),
        Ok(_) => tr("No video frame arrived").to_string(),
    };
    Err(kept_message(why, &kept))
}

/// A sound packet into every other format's file (the same packet: the sound is encoded once; a source alone's file has
/// none); a file that cannot take it stops alone.
fn write_format_audio(outs: &mut [FormatOut], track: usize, data: &[u8], pts_ns: u64) {
    for o in outs.iter_mut().filter(|o| o.shows.is_format()) {
        if let Some(w) = o.writer.as_mut() {
            if let Err(e) = w.write_audio(track, data, pts_ns, FRAME_SAMPLES as u32) {
                o.fail(e.to_string());
            }
        }
    }
}

/// What a failed replacement says: the reason, the files that play, and the ones with only unfinished data (a torn
/// fragment, nothing a player can show yet), each said as it is.
pub(crate) fn kept_message(why: String, kept: &[PathBuf]) -> String {
    if kept.is_empty() {
        return why;
    }
    let plays = |k: &PathBuf| cast_mux::inspect::inspect_file(k).is_ok_and(|i| i.tracks.iter().any(|t| t.samples > 0));
    let list = |v: Vec<&PathBuf>| v.iter().map(|k| k.display().to_string()).collect::<Vec<_>>().join(", ");
    let (playable, unfinished): (Vec<&PathBuf>, Vec<&PathBuf>) = kept.iter().partition(|k| plays(k));
    match (playable.is_empty(), unfinished.is_empty()) {
        (false, true) => trf("{why}: what was recorded was kept in {path}", &[("why", why), ("path", list(playable))]),
        (true, _) => trf("{why}: nothing playable was recorded; its unfinished data was kept in {path}", &[("why", why), ("path", list(unfinished))]),
        (false, false) => trf(
            "{why}: what was recorded was kept in {path}; unfinished data (nothing playable) in {rest}",
            &[("why", why), ("path", list(playable)), ("rest", list(unfinished))],
        ),
    }
}

/// Whether a file of ours holds anything recorded: a sample, or a tail a recovery can read (unknown: yes, it is kept).
fn holds_something(path: &std::path::Path) -> bool {
    cast_mux::inspect::inspect_file(path).map(|i| i.tracks.iter().any(|t| t.samples > 0) || i.tail_bytes > 0).unwrap_or(true)
}

/// A hidden file of a replacement that is not taking the old one's place: kept beside it (see [`keep_beside`]) when it
/// holds anything, removed when it holds nothing. Returns where it was kept.
fn keep_or_remove(tmp: &std::path::Path, beside: &std::path::Path, label: &str) -> Option<PathBuf> {
    if !std::fs::symlink_metadata(tmp).is_ok_and(|m| m.is_file()) {
        return None;
    }
    if holds_something(tmp) {
        keep_beside(tmp, beside, label).or_else(|| Some(tmp.to_path_buf()))
    } else {
        let _ = std::fs::remove_file(tmp);
        None
    }
}

/// Gives the hidden file `tmp` a visible name of its own next to `beside` (`<name> · <label>.mp4`, `… (2)`…), never over
/// another file: a hard link to the free name, then the hidden one goes; where hard links are not possible (vfat,
/// exfat), a rename that refuses to replace (RENAME_NOREPLACE). Returns where it is.
pub(crate) fn keep_beside(tmp: &std::path::Path, beside: &std::path::Path, label: &str) -> Option<PathBuf> {
    keep_beside_with(tmp, beside, label, |a, b| std::fs::hard_link(a, b))
}

fn keep_beside_with(
    tmp: &std::path::Path,
    beside: &std::path::Path,
    label: &str,
    link: impl Fn(&std::path::Path, &std::path::Path) -> std::io::Result<()>,
) -> Option<PathBuf> {
    let stem = beside.file_stem().map(|s| s.to_string_lossy().to_string()).unwrap_or_default();
    let ext = beside.extension().map(|e| e.to_string_lossy().to_string()).unwrap_or_else(|| "mp4".into());
    for n in 1..100 {
        let name = if n == 1 { format!("{stem} · {label}.{ext}") } else { format!("{stem} · {label} ({n}).{ext}") };
        let target = beside.with_file_name(name);
        match link(tmp, &target) {
            Ok(()) => {
                let _ = std::fs::remove_file(tmp);
                return Some(target);
            }
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(_) => match rename_noreplace(tmp, &target) {
                Ok(()) => return Some(target),
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
                Err(_) => return None,
            },
        }
    }
    None
}

/// `rename(from, to)` that fails with AlreadyExists instead of replacing `to`.
fn rename_noreplace(from: &std::path::Path, to: &std::path::Path) -> std::io::Result<()> {
    use std::os::unix::ffi::OsStrExt;
    let (f, t) = (std::ffi::CString::new(from.as_os_str().as_bytes())?, std::ffi::CString::new(to.as_os_str().as_bytes())?);
    // SAFETY: both are NUL-terminated paths that live through the call; AT_FDCWD resolves them as given.
    let r = unsafe { libc::renameat2(libc::AT_FDCWD, f.as_ptr(), libc::AT_FDCWD, t.as_ptr(), libc::RENAME_NOREPLACE) };
    if r == 0 {
        Ok(())
    } else {
        Err(std::io::Error::last_os_error())
    }
}

/// Removes files this recording created (regular files only, never through a link).
fn remove_ours(paths: &[PathBuf]) {
    for t in paths {
        if std::fs::symlink_metadata(t).is_ok_and(|m| m.is_file()) {
            let _ = std::fs::remove_file(t);
        }
    }
}

/// The new recording (and its ISO files) take the old ones' places: one rename each, only once (the swap is taken).
fn put_in_place(
    swap: &mut Option<(PathBuf, PathBuf)>,
    iso_swaps: &mut Vec<(PathBuf, PathBuf)>,
    error: &Mutex<Option<String>>,
    markers: Option<&MarkerBook>,
) {
    let Some((tmp, final_path)) = swap.take() else { return };
    // the recording first: if it cannot take the old one's place, the old ISO files stay with the old recording too
    match cast_mux::commit_replacement(&tmp, &final_path) {
        // the recording is at its name: its markers are written for it (an older file's, whose inode may be reused, go)
        Ok(()) => {
            if let Some(m) = markers {
                m.placed();
            }
            for (t, f) in iso_swaps.drain(..) {
                if let Err(e) = cast_mux::commit_replacement(&t, &f) {
                    note_replace_error(error, &t, &e);
                }
            }
        }
        Err(e) => {
            note_replace_error(error, &tmp, &e);
            iso_swaps.clear();
        }
    }
}

/// The new recording could not take the old one's place: a warning in the status (the recording goes on: it is not
/// the recording failing).
fn note_replace_error(error: &Mutex<Option<String>>, at: &std::path::Path, e: &std::io::Error) {
    lock(error).get_or_insert(trf(
        "The recording is in {path}: the old one could not be replaced ({why})",
        &[("path", at.display().to_string()), ("why", e.to_string())],
    ));
}

/// An ISO sound file that could not be written: said in the status (the recording itself goes on).
fn note_iso_error(_error: &Mutex<Option<String>>, counters: &Counters, why: String) {
    eprintln!("{}", cast_core::text::humane(&format!("{}: {why}", tr("ISO sound track"))));
    {
        let mut slot = lock(&counters.iso_error);
        slot.get_or_insert(why);
    }
}

/// The sound capture's start: the recording goes on without sound when it fails, and the reason is kept to show.
fn audio_outcome<T>(started: Result<T, cast_capture::CaptureError>) -> (Option<T>, Option<String>) {
    match started {
        Ok(a) => (Some(a), None),
        Err(e) => (None, Some(format!("{}: {}", tr("sound not recorded"), e.0))),
    }
}

#[cfg(test)]
thread_local! {
    /// Test seam: the next `Recorder::start` on this thread panics after the file was opened.
    static PANIC_IN_START: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// Window `id` recorded alone may be captured: it is the app the person approved ([`RecordOptions::approved_windows`]),
/// still. An id the compositor gave another app's window since the approval is refused rather than recorded, and so
/// is a window held to no app at all (never "whichever app has it now"), but the one named in this very process
/// ([`RecordOptions::window_named_here`]).
fn check_single_window(id: u64, options: &RecordOptions, open: &[cast_capture::screencast::Window]) -> Result<(), String> {
    if options.approved_windows.is_empty() && options.window_named_here {
        let here: Vec<(u64, String)> = open.iter().filter(|w| w.id == id).map(|w| (w.id, w.app_id.clone())).collect();
        return crate::scene::check_window(id, &here, open).map_err(|_| trf("Window {id} is not open", &[("id", id.to_string())]));
    }
    crate::scene::check_window(id, &options.approved_windows, open)
}

/// Whether a recording can go to `path`, asked of the file system before anyone is asked anything (the person never
/// approves a recording that could not be written): its folder passes the very rule the file's opening applies
/// ([`cast_mux::open_recording_folder`], one function for both: a real folder, not a link, of this user), this process
/// may write in it, and nothing is at `path` unless `overwrite` (a link is something: it is never followed). Ok(true): a
/// file there would be replaced. [`Recorder::prepare`] checks again when the file is opened.
pub fn check_output_path(path: &Path, overwrite: bool) -> Result<bool, String> {
    use std::os::fd::AsRawFd;
    if !path.is_absolute() {
        return Err(tr("The path must be absolute").into());
    }
    let dir = path.parent().filter(|d| !d.as_os_str().is_empty()).unwrap_or(Path::new("/"));
    let shown = |p: &Path| cast_core::text::escape_unsafe(&p.display().to_string());
    let folder = cast_mux::open_recording_folder(dir).map_err(|e| e.to_string())?;
    // writable and searchable by this process, as the file's creation will be checked (its effective ids), asked of
    // the folder just opened (not of its name again)
    // SAFETY: an open directory and a NUL-terminated "." that live through the call; faccessat only reads them.
    let r = unsafe { libc::faccessat(folder.as_raw_fd(), c".".as_ptr(), libc::W_OK | libc::X_OK, libc::AT_EACCESS) };
    if r != 0 {
        let e = std::io::Error::last_os_error();
        return Err(match e.raw_os_error() {
            Some(libc::EACCES | libc::EPERM) => trf("You may not write in the folder {path}", &[("path", shown(dir))]),
            Some(libc::EROFS) => trf("The folder {path} is on a disk that cannot be written to", &[("path", shown(dir))]),
            _ => cast_core::text::humane(&format!("{}: {e}", shown(dir))),
        });
    }
    match std::fs::symlink_metadata(path) {
        Ok(m) if m.is_dir() => Err(trf("{path} is a folder", &[("path", shown(path))])),
        Ok(_) if !overwrite => Err(tr("The file already exists").into()),
        Ok(_) => Ok(true),
        Err(_) => Ok(false),
    }
}

impl Recorder {
    /// Starts recording; returns once the encoder is running (or with why it could not start).
    pub fn start(options: RecordOptions) -> Result<Recorder, String> {
        Self::start_notify(options, Arc::new(|_| {})).map_err(|e| e.message)
    }

    /// Like [`Recorder::start`]; `notify` is called when the recording fails later (a full disk).
    pub fn start_notify(options: RecordOptions, notify: FailNotify) -> Result<Recorder, StartError> {
        Self::prepare(options)?.start(notify)
    }

    /// The quick first part of a start: the checks and the file opened (see below). The slow rest (the encoder, the
    /// compositor, which may never answer) is [`Starting::start`], on any thread; what this opened can be undone meanwhile
    /// from another one ([`Starting::undoer`]): the command line cancels a start stuck on the compositor at once.
    pub fn prepare(options: RecordOptions) -> Result<Starting, StartError> {
        if !options.path.is_absolute() {
            return Err(StartError::request(tr("The path must be absolute")));
        }
        if options.path.parent().is_none_or(|p| !p.is_dir()) {
            return Err(StartError::request(trf(
                "The folder {path} does not exist",
                &[("path", options.path.parent().unwrap_or(&options.path).display().to_string())],
            )));
        }
        // the file is opened (safely, exclusively) before anything else is started: a path that cannot be written
        // fails here, not minutes into a recording. Replacing a recording (approved overwrite) never touches the old
        // one now: the new one goes to a private file beside it and takes its place once it has frames, so a start
        // that fails loses nothing.
        let replacing = options.overwrite && std::fs::symlink_metadata(&options.path).is_ok();
        let opened = if replacing {
            cast_mux::open_replacement(&options.path).map(|(f, tmp)| (f, Some(tmp)))
        } else {
            cast_mux::open_output(&options.path, false).map(|f| (f, None))
        };
        let (file, tmp) = opened.map_err(|e| {
            StartError::request(if e.kind() == std::io::ErrorKind::AlreadyExists {
                tr("The file already exists").to_string()
            } else {
                format!("{}: {e}", options.path.display())
            })
        })?;
        let path = tmp.clone().unwrap_or_else(|| options.path.clone());
        // a new file at this name (created just now, exclusively): a markers file there is an older recording's, deleted
        // since (its inode may even be reused); it goes now, before any marker of this one
        if tmp.is_none() {
            cast_core::markers::forget(&options.path);
        }
        let ours = file.try_clone().ok();
        // the other formats' files beside it, opened the same way and as early; one that cannot be refuses the start
        // (and the main file goes, nothing in it)
        let formats = match open_format_files(&options, tmp.is_some()) {
            Ok(f) => f,
            Err(e) => {
                if let Some(f) = &ours {
                    cast_mux::remove_if_ours_and_unrecorded(f, &path);
                }
                return Err(e);
            }
        };
        Ok(Starting { options, file, tmp, ours, path, formats })
    }

    fn start_with_file(
        options: RecordOptions,
        file: std::fs::File,
        formats: Vec<FormatFile>,
        notify: FailNotify,
        ours: Option<&std::fs::File>,
        replacement: Option<PathBuf>,
    ) -> Result<Recorder, String> {
        #[cfg(test)]
        if PANIC_IN_START.with(|p| p.get()) {
            panic!("injected panic in the start");
        }
        let t0 = std::time::Instant::now();
        let caps = cast_encode::probe();
        timing("start: encoders probed", t0);
        let kind =
            cast_encode::choose(&caps, options.encoder, options.codec).ok_or_else(|| cast_encode::why_none(&caps, options.encoder, options.codec))?;
        let cursor = if options.cursor { cast_capture::screencast::CURSOR_EMBEDDED } else { 0 };
        // a scene opens a stream per layer (its compositor's job); one source opens its own here
        let stream = match (&options.scene, &options.source) {
            // a camera has no compositor's stream: its own is opened below
            (Some(_), _) | (None, Source::Camera { .. }) => None,
            (None, Source::Image { .. } | Source::Media { .. }) => return Err(tr("A picture is shown only as a layer of a scene").into()),
            (None, Source::Monitor { connector } | Source::Area { connector, .. }) => {
                Some(ScreenCast::connect(options.dbus_address.as_deref()).and_then(|c| c.record_monitor(connector, cursor)).map_err(|e| e.0)?)
            }
            (None, Source::Window { id }) => {
                let cast = ScreenCast::connect(options.dbus_address.as_deref()).map_err(|e| e.0)?;
                check_single_window(*id, &options, &cast.sources().map_err(|e| e.0)?.windows)?;
                Some(cast.record_window(*id, cursor).map_err(|e| e.0)?)
            }
        };

        let clock = MediaClock::starting_now();
        let pauses = watched_pauses();
        let speech = Arc::new(crate::speech::SpeechGate::new(pauses.clone(), clock.origin_ns(), options.mutes.clone()));
        let counters = Arc::new(Counters::default());
        counters.started_ns.store(clock.origin_ns(), Ordering::Relaxed);
        let error = Arc::new(Mutex::new(None));
        let targets = options.audio_targets();
        // room for every format's frames (each a message) and the sound
        let (mux_tx, mux_rx) = mpsc::sync_channel::<MuxMsg>(512 * (1 + formats.len()));
        let (audio_pool, recycle_audio) = Pool::new(2 << 10);
        let live_sound: LiveSound = Arc::new(Mutex::new(None));
        let (audio_state, audio_tracks) = AudioState::new(
            &targets,
            &options.mutes,
            live_sound.clone(),
            clock,
            pauses.clone(),
            audio_pool,
            mux_tx.clone(),
            counters.clone(),
            error.clone(),
            notify.clone(),
        )?;

        // one ISO file per source (the mix is the recording's own sound)
        let iso_paths = options.iso_paths(&targets.iter().map(|(_, n)| n.clone()).collect::<Vec<_>>());
        let ino = ours.and_then(|f| f.metadata().ok()).map(|m| std::os::unix::fs::MetadataExt::ino(&m));
        let markers = Arc::new(MarkerBook::new(options.path.clone(), ino, replacement.is_none()));
        let mux_markers = markers.clone();
        // the replacement goes in place of the old recording once the file has its video track
        let swap = replacement.clone().map(|tmp| (tmp, options.path.clone()));
        // the other formats' files and their counters (shared by their encoders, their writers and the status)
        let format_counters: Vec<Arc<OutputCounters>> = formats.iter().map(|_| Arc::default()).collect();
        let format_files: Vec<(Shows, PathBuf, PathBuf, Option<std::fs::File>)> =
            formats.iter().map(|f| (f.shows.clone(), f.path.clone(), f.at().to_path_buf(), f.file.try_clone().ok())).collect();
        // (their encoders are made on the compositor's thread, with the main one)
        let extras: Vec<(Shows, Arc<OutputCounters>)> = formats.iter().map(|f| f.shows.clone()).zip(format_counters.iter().cloned()).collect();
        // the sources drawn alone, in the order of their files
        let isos: Vec<crate::scene::IsoSource> = formats
            .iter()
            .filter_map(|f| match &f.shows {
                Shows::Alone { iso, .. } => Some(iso.clone()),
                Shows::Format(_) => None,
            })
            .collect();
        let mux_formats: Vec<(FormatFile, Arc<OutputCounters>)> = formats.into_iter().zip(format_counters.iter().cloned()).collect();
        // the replay buffer, sized from the window and the bitrate (allocated once, here)
        let replay = (options.replay_s > 0).then(|| {
            let kbps = if options.bitrate_kbps > 0 { options.bitrate_kbps } else { 12_000 };
            Replay::shared(crate::replay::Ring::new(options.replay_s, crate::replay::Ring::bytes_for(options.replay_s, kbps)))
        });
        let ring = replay.clone();
        let (video_pool, recycle_video) = Pool::new(256 << 10);
        let c2 = counters.clone();
        let e2 = error.clone();
        let mux_notify = notify.clone();
        let vnotify = notify.clone();
        let vpreview = options.preview.clone();
        let open: Opener = Box::new(move |config| Writer::from_file(file, config));
        let media_now = recording_media_now(clock, pauses.clone());
        let paused_at = recording_paused_at(clock, pauses.clone());
        let placeable = closed_gate();
        let p2 = placeable.clone();
        let released = Arc::new(AtomicBool::new(false));
        let r2 = released.clone();
        let mux = std::thread::Builder::new()
            .name("cast-mux".into())
            .spawn(move || {
                let (c3, e3, n3) = (c2.clone(), e2.clone(), mux_notify);
                std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    mux_thread(
                        open,
                        audio_tracks,
                        mux_rx,
                        recycle_video,
                        recycle_audio,
                        c2,
                        e2,
                        n3.clone(),
                        MuxExtras {
                            formats: mux_formats,
                            paused_at: Some(paused_at),
                            ..recording_extras(ring, iso_paths, swap, mux_markers, p2, media_now, r2)
                        },
                    )
                }))
                .unwrap_or_else(|p| {
                    let why = cast_capture::guard::panic_text(&*p);
                    fail_capture(&why, &c3, &e3, &*n3);
                    Err(format!("{}: {why}", tr("The capture crashed")))
                })
            })
            .map_err(|e| e.to_string())?;

        let (opened_tx, opened_rx) = mpsc::channel::<Opened>();
        // a scene's canvas is the picture: nothing of it is cropped
        let crop = if options.scene.is_some() { None } else { options.source.crop() };
        let (codec, fps, bitrate_kbps) = (options.codec, options.fps, options.bitrate_kbps);
        let (vmux, vcounters, verror, vpauses) = (mux_tx.clone(), counters.clone(), error.clone(), pauses.clone());
        let canvas = options.scene.as_ref().map_or((0, 0), |sc| (sc.width, sc.height));
        let live_feed = Arc::new(crate::live_encoder::FeedSlot::default());
        let vlive_feed = live_feed.clone();
        let (single, covers) = (options.scene.is_none().then(|| options.source.clone()), crate::privacy::Covers::here());
        let vburned = markers.burned.clone();
        let make_state = move |gl: Option<GlContext>| VideoState {
            extras: extras
                .into_iter()
                .map(|(shows, counters)| {
                    let (width, height) = shows.canvas(canvas);
                    ExtraOutput {
                        shows,
                        width,
                        height,
                        encoder: None,
                        out: EncodedFrame { data: Vec::with_capacity(1 << 20), keyframe: false },
                        last_key_pts: None,
                        broken: false,
                        counters,
                    }
                })
                .collect(),
            canvas,
            caps,
            preview: vpreview.map(PreviewTap::new),
            kind,
            codec,
            fps,
            bitrate_kbps,
            crop,
            gl,
            encoder: None,
            clock,
            out: EncodedFrame { data: Vec::with_capacity(1 << 20), keyframe: false },
            pool: video_pool,
            mux: vmux,
            counters: vcounters,
            opened: Some(opened_tx),
            error: verror,
            notify: vnotify,
            last_key_pts: None,
            pauses: vpauses,
            after_pause: false,
            rate: cast_core::rate::Rate::new(fps),
            live_slot: vlive_feed,
            live_seen: 0,
            live_feed: None,
            live_retired: Vec::new(),
            source: single,
            covers,
            cover: Vec::new(),
            size: (0, 0),
            covered: false,
            burned: Some(vburned),
        };
        let lost = crate::scene::LostSources::new(options.on_lost.clone());
        let video = match options.scene.clone() {
            Some(scene) => {
                let mut capture = crate::scene::SceneCapture::start_outputs(
                    scene,
                    options.format_set(),
                    isos,
                    options.dbus_address.clone(),
                    crate::scene::Approved { windows: options.approved_windows.clone(), cameras: options.approved_cameras.clone() },
                    cursor,
                    fps,
                    lost.clone(),
                    move |gl| Ok(Box::new(make_state(Some(gl))) as Box<dyn crate::scene::SceneSink>),
                )?;
                capture.set_speech(crate::scene::Speech::Gated(speech.clone()));
                // the sources of every scene it may switch to are captured from now on, on the air or not: a switch
                // never restarts one (like a studio's sources)
                timing("start: scene's captures opened", t0);
                capture.keep(options.scene.iter().chain(options.collection.iter()));
                timing("start: the other scenes' captures opened", t0);
                VideoInput::Scene(Box::new(capture))
            }
            None => {
                let make_sink = move || {
                    // the GPU context lives on this (the capture) thread; without one, only shared memory frames
                    let gl = GlContext::new(None).ok();
                    if kind == EncoderKind::Nvenc && gl.is_none() {
                        return Err(tr("NVENC needs the GPU's OpenGL context").into());
                    }
                    let mut modifiers = gl.as_ref().map(|g| g.dmabuf_modifiers(fourcc::XRGB8888)).unwrap_or_default();
                    modifiers.dedup();
                    Ok((Box::new(make_state(gl)) as Box<dyn VideoSink>, modifiers))
                };
                let started = match (stream.as_ref(), &options.source) {
                    (Some(stream), _) => VideoCapture::start(stream.node_id, make_sink),
                    // a camera: the very node the person approved (its serial), never another of that name
                    (None, Source::Camera { node }) => {
                        let serial = crate::scene::approved_camera(node, &options.approved_cameras)?;
                        cast_capture::cameras::by_serial(serial, node).and_then(|c| VideoCapture::start_camera(&c, make_sink))
                    }
                    (None, _) => return Err(tr("Nothing to record").into()),
                };
                VideoInput::Single(started.map_err(|e| e.0)?)
            }
        };

        let (info, w, h) = match opened_rx.recv_timeout(std::time::Duration::from_secs(10)) {
            Ok(Ok(x)) => x,
            Ok(Err(e)) => {
                video.stop();
                let _ = mux_tx.send(MuxMsg::Finish);
                let _ = mux.join();
                return Err(e);
            }
            Err(_) => {
                video.stop();
                let _ = mux_tx.send(MuxMsg::Finish);
                let _ = mux.join();
                return Err(tr("The screencast sent no frames").into());
            }
        };
        timing("start: encoder open", t0);
        counters.dmabuf.store(video.dmabuf(), Ordering::Relaxed);

        let (audio, audio_error) = if targets.is_empty() {
            (None, None)
        } else {
            let (audio, why) = audio_outcome(AudioCapture::start(targets.iter().map(|(t, _)| t.clone()).collect(), Box::new(audio_state)));
            if let Some(why) = &why {
                eprintln!("{}", cast_core::text::humane(why));
            }
            (audio, why)
        };
        // the mix and each source's
        let audio_tracks = if audio.is_some() { targets.len() as u32 + 1 } else { 0 };
        let live_tracks = usize::from(audio.is_some());
        let captures = captures_of(&targets, audio.is_some());
        speech.set_mic(captures.1);
        let capture = Arc::new(Capture {
            video: Mutex::new(Some(video)),
            audio: Mutex::new(audio),
            stream: Mutex::new(stream),
            halted: std::sync::atomic::AtomicBool::new(false),
        });
        if options.scene.is_some() {
            watch_lost(Arc::downgrade(&capture), lost.clone());
        }
        let watch_view: Arc<std::sync::OnceLock<std::sync::Weak<View>>> = Arc::default();
        watch_stalls(watch_view.clone());
        let iso_video_error = options.video_isos().1;
        let view = Arc::new(View {
            speech,
            audio_tracks,
            live_tracks,
            placeable,
            replay,
            captures,
            options,
            counters,
            capture,
            info,
            size: (w, h),
            cpu_start: stats::cpu_time_ns(),
            sampled: Sampled::started(),
            error,
            audio_error,
            markers,
            clock,
            pauses,
            iso_names: targets.iter().map(|(_, n)| n.clone()).collect(),
            live: Mutex::new(None),
            live_sound,
            live_feed,
            lost,
            format_files,
            format_counters,
            iso_video_error,
            live_mux: mux_tx.clone(),
        });
        let _ = watch_view.set(Arc::downgrade(&view));
        // muted (the panic key too; also while this was still starting): what was said goes off the air
        {
            let muted = Arc::downgrade(&view);
            view.options.mutes.on_mic_muted(move || {
                if let Some(view) = muted.upgrade() {
                    view.hush();
                }
            });
        }
        Ok(Recorder { view, released, output: ours.and_then(|f| f.try_clone().ok()), mux_tx, mux: Some(mux), replacement })
    }

    /// What is asked of it while it runs, shared ([`View`]).
    pub fn view(&self) -> Arc<View> {
        self.view.clone()
    }

    pub fn pause(&self) -> Result<(), String> {
        self.view.pause()
    }

    pub fn resume(&self) -> Result<(), String> {
        self.view.resume()
    }

    pub fn replay_snapshot(&self, last_s: Option<u32>) -> Result<(cast_mux::Config, Vec<crate::replay::Sample>, PathBuf), String> {
        self.view.replay_snapshot(last_s)
    }

    pub fn mark(&self, label: &str, at_s: Option<f64>) -> Result<(cast_core::markers::Marker, crate::rpc::Saving), String> {
        self.view.mark(label, at_s)
    }

    pub fn status(&self) -> Status {
        self.view.status()
    }

    /// The capture side, to stop it from another thread (a recording that failed) without touching the recorder.
    pub fn capture(&self) -> Arc<Capture> {
        self.view.capture.clone()
    }

    /// Ends a start that was cancelled: the capture halts, its live ends, and nothing it recorded is kept, never put in
    /// the old recording's place; what it created (the new file, its ISO files, a hidden replacement) goes.
    pub fn cancel(mut self) {
        self.released.store(true, Ordering::SeqCst);
        self.view.capture.halt();
        undo_writer(&self.view.live, &self.view.live_sound, &self.mux_tx, self.mux.take());
        if let Some(f) = &self.output {
            undo_files(f, &self.view.options.path, self.replacement.as_deref());
        }
        for (_, _, at, f) in &self.view.format_files {
            if let Some(f) = f {
                cast_mux::remove_if_ours(f, at);
            }
        }
    }

    /// The start is the person's now (published as running): a replacement may take the old recording's place.
    pub fn publish(&self) {
        self.view.publish()
    }

    /// Stops capturing (and the live), writes the last fragment and the index; returns what the file holds.
    pub fn stop(mut self) -> Result<(Summary, Status), String> {
        self.view.speech.close();
        self.view.capture.halt();
        // the picture on screen when it stopped lasts until then (a still screen at the end; paused: until the pause)
        let v = &self.view;
        let summary = finish_recording(&v.live, &v.live_sound, &v.pauses, &v.clock, &self.mux_tx, self.mux.take(), &self.released);
        // read after the writer finished: what it said (a replacement that could not take the old one's place) is in it
        let status = Status { recording: false, ..self.status() };
        if summary.is_err() {
            // nothing usable was written: the file we opened, empty or with our header only, does not stay behind
            // (where it was opened, or where it went), and an old recording it was to replace is still there
            for (_, path, at, f) in &self.view.format_files {
                if let Some(f) = f {
                    cast_mux::remove_if_ours_and_unrecorded(f, at);
                    cast_mux::remove_if_ours_and_unrecorded(f, path);
                }
            }
            if let Some(f) = self.output.take() {
                if let Some(tmp) = &self.replacement {
                    cast_mux::remove_if_ours_and_unrecorded(&f, tmp);
                }
                cast_mux::remove_if_ours_and_unrecorded(&f, &self.view.options.path);
                // what was recorded is at its name but not finished (a full disk after it took its place): said so
                // finished here when it can be (a file size limit, a disk full with a little room left): it opens at once
                // (F7); else said with what finishes it
                if let Err(why) = &summary {
                    if let Some(said) = finish_after_failure(why, f, &self.view.options.path) {
                        return Err(said);
                    }
                }
            }
        }
        Ok((summary?, status))
    }
}

impl View {
    /// Starts the live: what is recorded also goes to `dests` (RTMP), as it is made. H.264 only (what RTMP carries).
    /// Never waits (the writer is handed the tap without waiting; the destinations connect on threads of their own).
    /// With `governor`, the live has its own encoder at the rung the quality governor chooses ([`crate::governor`]);
    /// without, it carries the recording's own video.
    pub fn live_start(&self, dests: Vec<crate::live::Destination>, governor: Option<crate::governor::GovernorAsk>) -> Result<(), String> {
        if self.options.codec != VideoCodec::H264 {
            return Err(tr("The live needs a recording in H.264").into());
        }
        if lock(&self.live).is_some() {
            return Err(tr("The live is already on").into());
        }
        // what was said until now is not for the live: the captions on the picture go before its first frame (without the
        // live's lock: a hush takes it inside the gate's)
        self.speech.set_live_since(Some(monotonic_ns()));
        self.speech.hush(|| ());
        let began = self.begin_live(dests, governor);
        if began.is_err() {
            self.speech.set_live_since(None);
        }
        began
    }

    /// [`View::live_start`], the captions out of the way.
    fn begin_live(&self, dests: Vec<crate::live::Destination>, governor: Option<crate::governor::GovernorAsk>) -> Result<(), String> {
        let mut slot = lock(&self.live);
        if slot.is_some() {
            return Err(tr("The live is already on").into());
        }
        let (video_pool, recycle_video) = Pool::new(256 << 10);
        let (sound_pool, recycle_sound) = Pool::new(FRAME_SAMPLES * 2);
        let gov = governor.map(|ask| {
            let rungs = crate::governor::live_ladder(self.size, self.options.fps, self.options.bitrate_kbps, &ask);
            crate::live_encoder::GovShared::new(rungs)
        });
        let mut live = crate::live::Live::start_governed(dests, self.live_tracks, recycle_video.clone(), recycle_sound.clone(), gov.clone())?;
        *lock(&self.live_sound) = Some(LiveSoundTap { tx: live.tap(), pool: sound_pool, recycle: recycle_sound });
        // (frames of before it, still on their way, may show what was said then: not for it, from either encoder)
        let from_ns = self.pauses.media_now(&self.clock).max(0) as u64;
        let tap =
            LiveTap { tx: live.tap(), pool: video_pool, recycle: recycle_video, fps: self.options.fps, kbps: self.options.bitrate_kbps, from_ns };
        // never a wait on the writer here: a writer that is behind says try again
        if let Err(e) = hand_to_writer(&self.live_mux, MuxMsg::Live(Some(tap))) {
            *lock(&self.live_sound) = None;
            live.stop();
            return Err(e);
        }
        // the capture's thread starts the live's own encoder at its next frame
        if let Some(gov) = gov {
            live.set_feed(self.live_feed.clone(), Arc::new(crate::live_encoder::FeedRequest { gov, tap: live.tap(), from_ns }));
        }
        *slot = Some(live);
        Ok(())
    }

    /// The quality governor's state, when the live has one.
    pub fn live_governor(&self) -> Option<serde_json::Value> {
        lock(&self.live).as_ref().and_then(|l| l.governor())
    }

    /// Ends the live (the recording goes on); what each destination did.
    pub fn live_stop(&self) -> Result<Vec<crate::live::DestStatus>, String> {
        let ended = end_live(&self.live, &self.live_sound, &self.live_mux).ok_or_else(|| tr("The live is not on").to_string())?;
        self.speech.set_live_since(None);
        Ok(ended)
    }

    pub fn live_status(&self) -> Vec<crate::live::DestStatus> {
        lock(&self.live).as_ref().map(|l| l.status()).unwrap_or_default()
    }

    /// A caption for the live's captions track (CEA-608 in the video), said then, at the bottom of the picture or at its
    /// top: only what may go out ([`crate::speech`]).
    pub fn live_caption(&self, text: &str, top: bool, spoken: Spoken) -> Result<(), String> {
        // (the gate, then the live: the same order as a hush)
        self.speech.air(spoken, || match lock(&self.live).as_ref() {
            Some(live) if live.caption(text, top) => Ok(()),
            Some(_) => Err(tr("The live is behind: this caption was left out").to_string()),
            None => Err(tr("The live is not on").to_string()),
        })?
    }

    /// Takes what was said off the air: the captions on the picture and on the live's track (the gate closed).
    fn hush(&self) {
        self.speech.hush(|| {
            if let Some(live) = lock(&self.live).as_ref() {
                live.hush();
            }
        });
    }

    /// Captures again the sources the recording lost that are back now ([`crate::scene::SceneCapture::relink`]): what
    /// became of each (none lost: empty). The recording does this by itself every [`RELINK_EVERY`] while a source is
    /// lost; this asks now.
    pub fn relink(&self) -> Result<Vec<crate::scene::Relinked>, String> {
        relink_now(&self.capture, true).ok_or_else(|| tr("This recording has no scenes").into())
    }

    /// Puts scene `index` of the collection on the air with `transition` (a scene recording only).
    pub fn switch_scene(&self, index: usize, transition: crate::scene::Transition) -> Result<(), String> {
        let scene = self.options.collection.get(index).ok_or_else(|| tr("No such scene in this recording").to_string())?;
        match lock(&self.capture.video).as_mut() {
            Some(VideoInput::Scene(s)) => s.switch(scene, transition),
            _ => Err(tr("This recording has no scenes").into()),
        }
    }

    /// The picture at `path` a layer on the air shows changed: shown anew (see
    /// [`crate::scene::SceneCapture::refresh_picture`]). 0 when this recording shows no such picture. The captions' only as
    /// far as its words may go out ([`crate::speech`]).
    pub fn refresh_picture(&self, path: &Path) -> Result<usize, String> {
        match lock(&self.capture.video).as_ref() {
            Some(VideoInput::Scene(s)) => s.refresh_picture(path),
            _ => Ok(0),
        }
    }

    pub fn pause(&self) -> Result<(), String> {
        if self.pauses.pause(monotonic_ns()) {
            self.hush();
            Ok(())
        } else {
            Err(tr("The recording is already paused").into())
        }
    }

    pub fn resume(&self) -> Result<(), String> {
        if self.pauses.resume(monotonic_ns()) {
            Ok(())
        } else {
            Err(tr("The recording is not paused").into())
        }
    }

    /// Mutes or unmutes the computer's sound (the programs' and the media files' with it) and the microphone (`None` leaves
    /// it as it is): silence goes in their place from now on, in the file, its ISO tracks, the replay buffer and the live. What is said to a muted microphone never
    /// goes out either, and what shows of what was said goes at once ([`crate::speech`]: the gate reads this very switch).
    /// What is muted now (the computer's sound, the microphone).
    pub fn set_muted(&self, desktop: Option<bool>, mic: Option<bool>) -> (bool, bool) {
        self.options.mutes.set(desktop, mic)
    }

    /// A copy of the replay buffer and where its clip goes: next to the recording, named by the media time.
    pub fn replay_snapshot(&self, last_s: Option<u32>) -> Result<(cast_mux::Config, Vec<crate::replay::Sample>, PathBuf), String> {
        if self.options.replay_s == 0 {
            return Err(tr("This recording has no replay buffer").into());
        }
        // copied from memory, whatever the mux is doing (held by its disk, even): never waits for it (round 35)
        let (config, samples) = match &self.replay {
            Some(r) => {
                let r = lock(r);
                (r.config.clone(), r.ring.snapshot_of(last_s))
            }
            None => (None, Vec::new()),
        };
        // (truly empty: no picture yet, or nothing kept)
        let Some(config) = config.filter(|_| !samples.is_empty()) else {
            return Err(tr("The replay buffer is empty").into());
        };
        let stem = self.options.path.file_stem().map(|s| s.to_string_lossy().to_string()).unwrap_or_default();
        // its name, from memory only (never the disk: round 36); the clip's thread makes it, exclusively, with a number
        // after it if that name is taken
        let at = cast_core::markers::clock(self.media_s()).replace(':', "-");
        Ok((config, samples, self.options.path.with_file_name(format!("{stem} · replay {at}.mp4"))))
    }

    /// Seconds of media so far (pauses excluded).
    fn media_s(&self) -> f64 {
        self.pauses.media_now(&self.clock) as f64 / 1e9
    }

    /// Marks this moment (media time), or an earlier one (`at_s`: where the Director heard a new subject start), with
    /// `label`: the marker (in memory at once) and what saves it, the markers file next to the recording written again
    /// ([`crate::rpc::Saving`]).
    pub fn mark(&self, label: &str, at_s: Option<f64>) -> Result<(cast_core::markers::Marker, crate::rpc::Saving), String> {
        use cast_core::markers::Marker;
        let at_s = mark_moment(self.media_s(), at_s)?;
        let m = Marker { at_s, label: label.to_string() };
        // the markers carry the recording's identity (its inode): an old recording's markers, left at the same name,
        // are not shown as this one's; a replacement's are written once it is in place
        let generation = self.markers.push(m.clone())?;
        let book = self.markers.clone();
        Ok((m, Box::new(move || generation.map_or(Ok(()), |g| book.save(g)))))
    }

    /// Takes back a marker (the Director's undo): whether there was one, and what saves the markers file without it
    /// ([`crate::rpc::Saving`]).
    pub fn unmark(&self, at_s: f64, label: &str) -> (bool, crate::rpc::Saving) {
        match self.markers.take_back(at_s, label) {
            None => (false, Box::new(|| Ok(()))),
            Some(generation) => {
                let book = self.markers.clone();
                (true, Box::new(move || generation.map_or(Ok(()), |g| book.save(g))))
            }
        }
    }

    /// The sources on the air that send nothing now ([`stats::StalledSource`]): the one recorded, or a scene's.
    pub fn stalled(&self) -> Vec<stats::StalledSource> {
        let (c, now) = (&self.counters, monotonic_ns());
        if self.options.scene.is_none() {
            let (since, seen, pictures) =
                (c.started_ns.load(Ordering::Relaxed), c.source_seen_ns.load(Ordering::Relaxed), c.source_pictures.load(Ordering::Relaxed));
            return stats::StalledSource::at(&self.options.source, now, since, seen, pictures).into_iter().collect();
        }
        match lock(&self.capture.video).as_ref() {
            Some(VideoInput::Scene(s)) => s.stalled(now),
            _ => Vec::new(),
        }
    }

    pub fn status(&self) -> Status {
        let c = &self.counters;
        let frames = c.frames.load(Ordering::Relaxed);
        let started = c.started_ns.load(Ordering::Relaxed);
        // the recording's length: media time, the pauses left out
        let elapsed = self.media_s().max(1e-3);
        let disk_n = c.disk_samples.load(Ordering::Relaxed).max(1);
        let sampled = *lock(&self.sampled);
        let (outputs, iso_video) = self.outputs(elapsed);
        Status {
            recording: !self.capture.halted.load(Ordering::Acquire) && !c.failed.load(Ordering::Acquire),
            path: self.options.path.display().to_string(),
            encoder: self.info.kind.name().into(),
            codec: format!("{:?}", self.info.codec).to_lowercase(),
            device: self.info.device.clone(),
            zero_copy: self.info.zero_copy && c.dmabuf.load(Ordering::Relaxed),
            dmabuf: c.dmabuf.load(Ordering::Relaxed),
            width: self.size.0,
            height: self.size.1,
            duration_s: elapsed,
            frames,
            fps: c.fps_now(monotonic_ns()),
            dropped: c.dropped.load(Ordering::Relaxed),
            audio_dropped: c.audio_dropped.load(Ordering::Relaxed),
            bitrate_kbps: (c.video_bytes.load(Ordering::Relaxed) + c.audio_bytes.load(Ordering::Relaxed)) as f64 * 8.0 / elapsed / 1000.0,
            audio_tracks: self.audio_tracks,
            captures_desktop: self.captures.0,
            captures_mic: self.captures.1,
            muted_desktop: self.options.mutes.now().0,
            muted_mic: self.options.mutes.now().1,
            mic_muted_since_ns: self.options.mutes.mic_muted_since().unwrap_or(0),
            mic_back_ns: self.options.mutes.mic_back(),
            mic_signal: if self.captures.1 {
                let (any, sound) = (c.mic_any_ns.load(Ordering::Relaxed), c.mic_sound_ns.load(Ordering::Relaxed));
                MicSignal::at(cast_core::clock::monotonic_ns(), started, any, sound)
            } else {
                MicSignal::default()
            },
            audio_packets: c.audio_packets.load(Ordering::Relaxed),
            audio_corrections: c.audio_corrections.load(Ordering::Relaxed),
            encode_ms_avg: c.encode_ns_sum.load(Ordering::Relaxed) as f64 / frames.max(1) as f64 / 1e6,
            encode_ms_max: c.encode_ns_max.load(Ordering::Relaxed) as f64 / 1e6,
            latency_ms_avg: c.disk_ns_sum.load(Ordering::Relaxed) as f64 / disk_n as f64 / 1e6,
            latency_ms_max: c.disk_ns_max.load(Ordering::Relaxed) as f64 / 1e6,
            fragments: c.fragments.load(Ordering::Relaxed),
            // the process's CPU over the wall-clock time (a pause still spends time)
            cpu_percent: (sampled.cpu_ns.saturating_sub(self.cpu_start)) as f64 / 1e9 / stats::now_s(started).max(1e-3) * 100.0,
            rss_mb: sampled.rss_mb,
            gpu_percent: sampled.gpu,
            gpu_encoder_percent: sampled.encoder,
            error: lock(&self.error).clone(),
            audio_error: self.audio_error.clone(),
            origin_ns: started,
            markers: self.markers.list(),
            paused: self.pauses.is_paused(),
            speech_since_ns: self.speech.since().unwrap_or(0),
            running_since_ns: self.pauses.running_since(started).unwrap_or(0),
            stretch_since_ns: self.pauses.stretch(started).0,
            paused_since_ns: self.pauses.stretch(started).1,
            replay_s: self.options.replay_s,
            iso_files: self.options.iso_paths(&self.iso_names).iter().map(|p| p.display().to_string()).collect(),
            iso_error: lock(&self.counters.iso_error).clone(),
            warning: lock(&self.counters.replace_warning).clone(),
            lost_sources: self.lost.now(),
            stalled_sources: self.stalled(),
            background_blur: match lock(&self.capture.video).as_ref() {
                Some(VideoInput::Scene(s)) => s.blur_status(),
                _ => Vec::new(),
            },
            replay_held_s: c.replay_ms.load(Ordering::Relaxed) as f64 / 1000.0,
            outputs,
            iso_video,
            iso_video_error: self.iso_video_error.clone(),
        }
    }

    /// Each file being written and how it goes: the main one, then each other format's (over `elapsed` s of media); and
    /// each source alone's (video ISO).
    fn outputs(&self, elapsed: f64) -> (Vec<OutputStatus>, Vec<OutputStatus>) {
        let c = &self.counters;
        let recording = !self.capture.halted.load(Ordering::Acquire) && !c.failed.load(Ordering::Acquire);
        let audio_bytes = c.audio_bytes.load(Ordering::Relaxed);
        let frames = c.frames.load(Ordering::Relaxed);
        let mut out = vec![OutputStatus {
            format: Format::Landscape,
            path: self.options.path.display().to_string(),
            width: self.size.0,
            height: self.size.1,
            encoder: self.info.kind.name().into(),
            recording,
            frames,
            dropped: c.dropped.load(Ordering::Relaxed),
            bitrate_kbps: (c.video_bytes.load(Ordering::Relaxed) + audio_bytes) as f64 * 8.0 / elapsed / 1000.0,
            encode_ms_avg: c.encode_ns_sum.load(Ordering::Relaxed) as f64 / frames.max(1) as f64 / 1e6,
            error: None,
            warning: None,
            source: None,
        }];
        let mut alone = Vec::new();
        for ((shows, path, _, _), oc) in self.format_files.iter().zip(&self.format_counters) {
            let opened = lock(&oc.opened).clone();
            let error = lock(&oc.error).clone();
            let n = oc.frames.load(Ordering::Relaxed);
            let (encoder, width, height) = opened.clone().unwrap_or_else(|| {
                let (w, h) = shows.canvas(self.size);
                (String::new(), w, h)
            });
            // (a source alone's file has no sound)
            let (format, source, sound_bytes) = match shows {
                Shows::Format(f) => (*f, None, audio_bytes),
                Shows::Alone { name, .. } => (Format::Landscape, Some(name.clone()), 0),
            };
            let list = if source.is_some() { &mut alone } else { &mut out };
            list.push(OutputStatus {
                format,
                path: path.display().to_string(),
                width,
                height,
                encoder,
                recording: recording && opened.is_some() && error.is_none(),
                frames: n,
                dropped: oc.dropped.load(Ordering::Relaxed),
                bitrate_kbps: (oc.video_bytes.load(Ordering::Relaxed) + sound_bytes) as f64 * 8.0 / elapsed / 1000.0,
                encode_ms_avg: oc.encode_ns_sum.load(Ordering::Relaxed) as f64 / n.max(1) as f64 / 1e6,
                error,
                warning: lock(&oc.warning).clone(),
                source,
            });
        }
        (out, alone)
    }

    /// The start is the person's now (published as running): a replacement may take the old recording's place.
    pub fn publish(&self) {
        self.placeable.store(true, Ordering::Release);
    }

    /// The flag [`View::publish`] sets (the daemon sets it with its lock held: a flag, not a call).
    pub fn placeable(&self) -> Arc<AtomicBool> {
        self.placeable.clone()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Whether `ready` comes true soon: checked every 20 ms, for up to a minute (what is waited for is the signal; the
    /// minute only bounds one that never comes: a disk busy with another build syncs slowly).
    fn soon(mut ready: impl FnMut() -> bool) -> bool {
        let t0 = std::time::Instant::now();
        while t0.elapsed() < Duration::from_secs(60) {
            if ready() {
                return true;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        ready()
    }
    use std::os::fd::FromRawFd;
    use std::time::{Duration, Instant};

    const PARAMS: &[u8] =
        &[0, 0, 0, 1, 0x67, 0x64, 0x00, 0x28, 0xac, 0xd9, 0x40, 0x78, 0x02, 0x27, 0xe5, 0x84, 0, 0, 0, 1, 0x68, 0xeb, 0xe3, 0xcb, 0x22, 0xc0];

    fn track() -> VideoTrack {
        VideoTrack { codec: VideoCodec::H264, width: 1920, height: 1080, config: avc::avcc(PARAMS).unwrap() }
    }

    fn video(pts_ms: u64, key: bool) -> MuxMsg {
        MuxMsg::Video { data: vec![if key { 0x65 } else { 0x41 }; 64], pts_ns: pts_ms * 1_000_000, key, arrived_ns: monotonic_ns() }
    }

    /// An encoder that writes a tiny access unit per frame: a keyframe when asked.
    struct TinyEncoder {
        info: EncoderInfo,
        key_next: bool,
    }

    impl VideoEncoder for TinyEncoder {
        fn info(&self) -> &EncoderInfo {
            &self.info
        }
        fn parameter_sets(&self) -> &[u8] {
            &[]
        }
        fn encode(&mut self, _f: &VideoFrame, _c: Option<Rect>, _pts: u64, out: &mut EncodedFrame) -> Result<(), cast_encode::EncodeError> {
            let key = std::mem::take(&mut self.key_next);
            out.data.clear();
            out.data.extend_from_slice(&[0, 0, 0, 1, if key { 0x65 } else { 0x41 }, 1, 2, 3]);
            out.keyframe = key;
            Ok(())
        }
        fn force_keyframe(&mut self) {
            self.key_next = true;
        }
    }

    /// A video sink with the tiny encoder, its clock's origin at 1 s, and the writer's queue to read.
    fn tiny_video_state(pauses: Arc<Pauses>, notify: FailNotify) -> (VideoState, Receiver<MuxMsg>) {
        const S: u64 = 1_000_000_000;
        let (mux, rx) = mpsc::sync_channel::<MuxMsg>(64);
        let (pool, _recycle) = Pool::new(1 << 10);
        let info = EncoderInfo { kind: EncoderKind::Openh264, codec: VideoCodec::H264, device: String::new(), hardware: false, zero_copy: false };
        let st = VideoState {
            extras: Vec::new(),
            canvas: (1920, 1080),
            caps: Vec::new(),
            kind: EncoderKind::Openh264,
            codec: VideoCodec::H264,
            fps: 30,
            bitrate_kbps: 1000,
            crop: None,
            gl: None,
            preview: None,
            encoder: Some(Box::new(TinyEncoder { info, key_next: false })),
            clock: MediaClock::with_origin(S),
            out: EncodedFrame::default(),
            pool,
            mux,
            counters: Arc::new(Counters::default()),
            opened: None,
            error: Arc::new(Mutex::new(None)),
            notify,
            last_key_pts: None,
            pauses,
            after_pause: false,
            rate: cast_core::rate::Rate::new(30),
            live_slot: Arc::default(),
            live_seen: 0,
            live_feed: None,
            live_retired: Vec::new(),
            source: None,
            covers: crate::privacy::Covers::default(),
            cover: Vec::new(),
            size: (64, 32),
            covered: false,
            burned: None,
        };
        (st, rx)
    }

    /// An encoder that keeps what it was given: the frame's size, its first pixel and what was cropped of it.
    struct Looking(EncoderInfo, Arc<Mutex<Vec<Given>>>);

    type Given = (u32, u8, Option<Rect>);

    impl VideoEncoder for Looking {
        fn info(&self) -> &EncoderInfo {
            &self.0
        }
        fn parameter_sets(&self) -> &[u8] {
            &[]
        }
        fn encode(&mut self, f: &VideoFrame, c: Option<Rect>, _pts: u64, out: &mut EncodedFrame) -> Result<(), cast_encode::EncodeError> {
            if let VideoFrame::Shm(f) = f {
                lock(&self.1).push((f.width, f.data.iter().copied().max().unwrap_or(0), c));
            }
            out.data.clear();
            out.data.extend_from_slice(&[0, 0, 0, 1, 0x41, 1, 2, 3]);
            Ok(())
        }
        fn force_keyframe(&mut self) {}
    }

    /// A source recorded alone that sends no picture at all: a black one goes in a second into the recording, once, a
    /// keyframe, so the file has a picture and opens (F1: "0 frames", a file no player opened); its own pictures follow
    /// it. One that sent pictures gets none (its last picture lasts); the status says both ([`View::stalled`]).
    #[test]
    fn a_source_with_no_picture_gets_a_black_one() {
        const S: u64 = 1_000_000_000;
        let seen = Arc::new(Mutex::new(Vec::new()));
        let info = EncoderInfo { kind: EncoderKind::Openh264, codec: VideoCodec::H264, device: String::new(), hardware: false, zero_copy: false };
        let (mut st, _rx) = tiny_video_state(Arc::new(Pauses::default()), Arc::new(|_| {}));
        st.encoder = Some(Box::new(Looking(info.clone(), seen.clone())));
        st.source = Some(Source::Monitor { connector: "Virtual-1".into() });
        st.tick(S + 900_000_000);
        assert!(lock(&seen).is_empty(), "its first picture may still come");
        st.tick(S + 1_000_000_000);
        st.tick(S + 1_050_000_000);
        st.tick(S + 5_000_000_000);
        assert_eq!(*lock(&seen), [(64, 0, None)], "one black picture, as big as the recording");
        assert_eq!(st.counters.frames.load(Ordering::Relaxed), 1);
        assert_eq!(st.counters.source_pictures.load(Ordering::Relaxed), 0, "not the source's");
        // its own picture comes: it follows
        let px = vec![200u8; 64 * 32 * 4];
        let frame = VideoFrame::Shm(cast_core::ShmFrame { data: &px, width: 64, height: 32, stride: 256, fourcc: fourcc::XRGB8888 });
        st.frame(&frame, S + 5_100_000_000);
        assert_eq!(lock(&seen).last(), Some(&(64, 200, None)));
        assert_eq!(st.counters.source_pictures.load(Ordering::Relaxed), 1);
        assert_eq!(st.counters.source_seen_ns.load(Ordering::Relaxed), S + 5_100_000_000);
        // a source that sent pictures and stopped: nothing more goes in (its last picture lasts)
        let n = lock(&seen).len();
        st.tick(S + 30_000_000_000);
        assert_eq!(lock(&seen).len(), n);
        // a cursor that moved over a still screen (an empty buffer): the source is there
        st.skipped();
        assert!(st.counters.source_seen_ns.load(Ordering::Relaxed) > S + 5_100_000_000);
    }

    /// A screen recorded alone, covered: the cover goes in every frame's place (nothing of the screen, none of its crop),
    /// and at once on a screen that sends no frame; a camera is never covered; uncovered, the screen is back.
    #[test]
    fn a_covered_screen_is_never_encoded() {
        const S: u64 = 1_000_000_000;
        let area = Source::Area { connector: "DP-1".into(), x: 8, y: 8, width: 64, height: 32 };
        for (source, covered) in [(area.clone(), true), (Source::Window { id: 3 }, true), (Source::Camera { node: "c".into() }, false)] {
            let (mut st, _rx) = tiny_video_state(Arc::new(Pauses::default()), Arc::new(|_| {}));
            let seen = Arc::new(Mutex::new(Vec::new()));
            let info = EncoderInfo { kind: EncoderKind::Openh264, codec: VideoCodec::H264, device: String::new(), hardware: false, zero_copy: false };
            st.encoder = Some(Box::new(Looking(info, seen.clone())));
            st.crop = source.crop();
            st.source = Some(source.clone());
            let px = vec![200u8; 128 * 64 * 4];
            let frame = VideoFrame::Shm(cast_core::ShmFrame { data: &px, width: 128, height: 64, stride: 512, fourcc: fourcc::XRGB8888 });
            st.frame(&frame, S + 100_000_000);
            assert_eq!(*lock(&seen), [(128, 200, source.crop())], "as it is: {source:?}");
            st.tick(S + 150_000_000);
            assert_eq!(lock(&seen).len(), 1, "nothing to do");
            st.covers.set_now(true);
            // the screen sends nothing: covered all the same, once
            st.tick(S + 200_000_000);
            st.tick(S + 250_000_000);
            if covered {
                assert_eq!(lock(&seen)[1..], [(64, 0, None)], "the cover, as big as the recording: {source:?}");
            }
            let n = lock(&seen).len();
            st.frame(&frame, S + 300_000_000);
            let last = *lock(&seen).last().unwrap();
            assert_eq!(lock(&seen).len(), n + 1);
            assert_eq!(last, if covered { (64, 0, None) } else { (128, 200, None) }, "{source:?}");
            st.covers.set_now(false);
            st.frame(&frame, S + 400_000_000);
            assert_eq!(lock(&seen).last(), Some(&(128, 200, source.crop())), "back, its crop too: {source:?}");
        }
    }

    /// The same of a preview of one source: covered, its picture is black, with or without frames.
    #[test]
    fn a_covered_screen_is_never_previewed() {
        let shared = Arc::new(cast_core::preview::Shared::create().unwrap());
        shared.want_until(u64::MAX);
        let covers = crate::privacy::Covers::default();
        let mut p = PreviewOnly {
            tap: PreviewTap::new(shared.clone()),
            gl: None,
            crop: None,
            source: Source::Monitor { connector: "DP-1".into() },
            covers: covers.clone(),
        };
        let px = vec![200u8; 64 * 36 * 4];
        let frame = VideoFrame::Shm(cast_core::ShmFrame { data: &px, width: 64, height: 36, stride: 256, fourcc: fourcc::XRGB8888 });
        let mut out = Vec::new();
        p.frame(&frame, 1_000_000_000);
        shared.read(&mut out).unwrap();
        assert!(out.iter().any(|b| *b > 0));
        covers.set_now(true);
        p.tick(2_000_000_000);
        shared.read(&mut out).unwrap();
        assert!(out.chunks(4).all(|p| p[..3] == [0, 0, 0]), "with no frame");
        p.frame(&frame, 3_000_000_000);
        shared.read(&mut out).unwrap();
        assert!(out.chunks(4).all(|p| p[..3] == [0, 0, 0]), "with one");
    }

    /// A recording's pauses are watched from the start: the process is seen running every moment (so a freeze is
    /// time taken off), and the watch ends with the recording.
    #[test]
    fn a_recordings_pauses_are_watched() {
        let p = watched_pauses();
        let first = p.last_seen().expect("seen at once");
        std::thread::sleep(RUN_TICK * 3);
        assert!(p.last_seen().unwrap() > first, "seen again while it runs");
        let weak = Arc::downgrade(&p);
        drop(p);
        std::thread::sleep(RUN_TICK * 2);
        assert!(weak.upgrade().is_none(), "the watch holds nothing of it");
    }

    /// The stop sees a freeze just before it (SIGSTOP, then SIGTERM: the watch had no moment to look): the frozen time is
    /// not in the recording's length.
    #[test]
    fn the_stop_does_not_count_a_freeze_just_before_it() {
        let now = monotonic_ns();
        let clock = MediaClock::with_origin(now - 50_000_000_000);
        let p = Pauses::default();
        // last seen 40 s ago (frozen since)
        p.running_at(now - 40_000_000_000, RUN_TICK.as_nanos() as u64);
        let end = stop_time(&p, &clock);
        assert!((10_000_000_000..10_500_000_000).contains(&end), "{end}");
    }

    /// The recording of an area with nothing of it on the monitor (or too little to show anything) fails with a
    /// reason: no encoder is opened on the whole monitor instead.
    #[test]
    fn the_recording_of_an_area_off_the_monitor_fails_instead_of_recording_the_monitor() {
        for off in [
            Rect { x: 5000, y: 0, width: 640, height: 360 },
            Rect { x: 0, y: 0, width: 1, height: 1 },
            Rect { x: 1910, y: 0, width: 640, height: 360 },
        ] {
            let (mut st, _rx) = tiny_video_state(Arc::new(Pauses::default()), Arc::new(|_| {}));
            st.encoder = None;
            st.crop = Some(off);
            st.format(&StreamFormat { width: 1920, height: 1080, fourcc: fourcc::XRGB8888, modifier: None });
            assert!(st.encoder.is_none(), "{off:?}: no encoder");
            let e = lock(&st.error).clone().expect("an error");
            let want = trf(
                "The area {w}×{h} at {x},{y} is not on the monitor ({mw}×{mh}): nothing is recorded",
                &[
                    ("w", off.width.to_string()),
                    ("h", off.height.to_string()),
                    ("x", off.x.to_string()),
                    ("y", off.y.to_string()),
                    ("mw", "1920".into()),
                    ("mh", "1080".into()),
                ],
            );
            assert_eq!(e, want);
        }
    }

    /// The panic key silences every sound: the microphone's track by its own mute, all the others (the computer's, a
    /// program's, a media file's) by the computer's.
    #[test]
    fn every_sound_is_muted_with_the_microphone_or_the_computer() {
        let mut o = RecordOptions::new(Source::Monitor { connector: "DP-1".into() }, "/x/a.mp4".into());
        o.app_audio = vec![cast_capture::AppSound { binary: "firefox".into(), name: "Firefox".into() }];
        let clip = Source::Media { path: "/v/vinheta.mkv".into(), looped: true };
        let layers = vec![crate::scene::Layer::plain(clip, Rect { x: 0, y: 0, width: 640, height: 360 })];
        o.scene = Some(crate::scene::Scene { width: 640, height: 360, layers });
        let mutes = MuteSwitch::default();
        let targets = o.audio_targets();
        let silent = || targets.iter().map(|(t, _)| mutes.is_muted(is_computer_sound(t))).collect::<Vec<_>>();
        assert_eq!(targets.len(), 4, "{targets:?}");
        mutes.set(None, Some(true));
        assert_eq!(silent(), [false, true, false, false], "the microphone alone");
        mutes.set(Some(true), Some(false));
        assert_eq!(silent(), [true, false, true, true], "the computer, the media file and the program");
        mutes.set(Some(true), Some(true));
        assert_eq!(silent(), [true; 4], "panic: all of them");
    }

    /// What a recording captures, for the window: the sounds it asked for, when its sound started.
    #[test]
    fn what_a_recording_captures() {
        let d = (AudioTarget::Desktop { sink: None }, "Desktop".to_string());
        let m = (AudioTarget::Mic { source: None }, "Microphone".to_string());
        let app = (AudioTarget::App { app: cast_capture::AppSound { binary: "firefox".into(), name: "Firefox".into() } }, "Firefox".to_string());
        assert_eq!(captures_of(&[d.clone(), m.clone()], true), (true, true));
        assert_eq!(captures_of(std::slice::from_ref(&m), true), (false, true));
        assert_eq!(captures_of(std::slice::from_ref(&d), true), (true, false));
        assert_eq!(captures_of(&[d.clone(), m.clone()], false), (false, false), "the sound did not start");
        assert_eq!(captures_of(&[], true), (false, false));
        // a program's sound is neither the computer's sound nor a microphone
        assert_eq!(captures_of(std::slice::from_ref(&app), true), (false, false));
        assert_eq!(captures_of(&[app, m], true), (false, true));
    }

    /// What is done to the sound in the middle of a run of the class below (from [`ACT_FROM`] to [`ACT_TO`]).
    #[derive(Clone, Copy, Debug, PartialEq)]
    enum Act {
        Nothing,
        MuteMic,
        MuteComputer,
        Panic,
        Pause,
    }

    /// What the microphone gives in a run of the class below.
    #[derive(Clone, Copy, Debug, PartialEq)]
    enum MicGives {
        Sound,
        /// Nothing at all (none plugged in, or the sound server linked it to an output: its buffers are left out).
        Nothing,
        /// Nothing from [`DROP_FROM`] to [`DROP_TO`] (unplugged a while), longer than the mix waits.
        Drops,
        /// Nothing from [`DROP_FROM`] to [`GONE_TO`]: longer than a source is waited for at all ([`crate::mixdown::GONE`]),
        /// then back.
        Gone,
        /// Nothing from [`DROP_FROM`] on: unplugged for good.
        Unplugged,
    }

    const ACT_FROM: u64 = 600_000_000;
    const ACT_TO: u64 = 1_200_000_000;
    const DROP_FROM: u64 = 500_000_000;
    const DROP_TO: u64 = 1_300_000_000;
    const GONE_TO: u64 = 2_900_000_000;
    /// The sources of the class, in the recorder's order (the computer's, the microphone, a media file, a program), each
    /// with its level: a power of two, so that a sum says exactly which are in it (far under the limiter's ceiling: the
    /// mix is the plain sum), and the capture time of its first sample (they never line up).
    const SIG: [f32; 4] = [0.125, 0.0625, 0.03125, 0.015625];
    const OFFSET_NS: [u64; 4] = [0, 3_000_000, 7_000_000, 11_000_000];
    const RUN_NS: u64 = 3_600_000_000;

    /// One run of the class: what each track of the file was given (by sample, NaN where nothing), the file's tracks,
    /// and how far the mix had gone before the end (with the end of what the sources had given then, in samples).
    struct Run {
        tracks: Vec<Vec<f32>>,
        names: Vec<String>,
        mix_before_end: usize,
        given_before_end: usize,
    }

    fn class_targets() -> [(AudioTarget, String); 4] {
        [
            (AudioTarget::Desktop { sink: None }, tr("Computer sound").to_string()),
            (AudioTarget::Mic { source: None }, tr("Microphone").to_string()),
            (AudioTarget::Media { path: "/v/vinheta.mkv".into() }, trf("Sound of {app}", &[("app", "vinheta".into())])),
            (AudioTarget::App { app: cast_capture::AppSound { binary: "firefox".into(), name: "Firefox".into() } }, "Firefox".into()),
        ]
    }

    /// Puts what came on `rx` in `tracks` by sample.
    fn by_sample(rx: &mpsc::Receiver<(usize, u64, Vec<f32>)>, tracks: &mut Vec<Vec<f32>>, what: &str) {
        for (track, pts, pcm) in rx.try_iter() {
            if tracks.len() <= track {
                tracks.resize(track + 1, Vec::new());
            }
            let start = ((pts as u128 * 48_000 + 500_000_000) / 1_000_000_000) as usize;
            let v = &mut tracks[track];
            if v.len() < start + pcm.len() / 2 {
                v.resize(start + pcm.len() / 2, f32::NAN);
            }
            for (i, lr) in pcm.as_chunks::<2>().0.iter().enumerate() {
                assert_eq!(lr[0], lr[1], "{what}: track {track}: both channels alike");
                assert!(v[start + i].is_nan(), "{what}: track {track} given sample {} twice", start + i);
                v[start + i] = lr[0];
            }
        }
    }

    /// Records the sounds `picked` (indexes of [`class_targets`]) for [`RUN_NS`], buffers of 10 ms each arriving in
    /// a turning order, `act` done from [`ACT_FROM`] to [`ACT_TO`].
    fn class_run(picked: &[usize], act: Act, mic: MicGives, what: &str) -> Run {
        let all = class_targets();
        let targets: Vec<(AudioTarget, String)> = picked.iter().map(|&k| all[k].clone()).collect();
        let mutes = MuteSwitch::default();
        let pauses = Arc::new(Pauses::default());
        let (mux, _mux_rx) = mpsc::sync_channel::<MuxMsg>(4096);
        let (pool, _recycle) = Pool::new(1 << 10);
        let (heard, rx) = mpsc::channel();
        let none = Arc::new(Mutex::new(None));
        let counters = Arc::new(Counters::default());
        let (mut st, file) = AudioState::new(
            &targets,
            &mutes,
            none,
            MediaClock::with_origin(0),
            pauses.clone(),
            pool,
            mux,
            counters,
            Default::default(),
            Arc::new(|_| {}),
        )
        .unwrap();
        st.heard = Some(heard);
        let set = |on: bool| match act {
            Act::Nothing => {}
            Act::MuteMic => {
                mutes.set(None, Some(on));
            }
            Act::MuteComputer => {
                mutes.set(Some(on), None);
            }
            Act::Panic => {
                mutes.set(Some(on), Some(on));
            }
            Act::Pause => {
                let _ = if on { pauses.pause(ACT_FROM) } else { pauses.resume(ACT_TO) };
            }
        };
        let buffers: Vec<Vec<f32>> = SIG.iter().map(|s| vec![*s; 480 * 2]).collect();
        // the end of what was given, in media time (a pause takes its time out of it)
        let mut given_ns = 0u64;
        for step in 0..RUN_NS / 10_000_000 {
            let t = step * 10_000_000;
            if t == ACT_FROM || t == ACT_TO {
                set(t == ACT_FROM);
            }
            AudioSink::tick(&mut st, t);
            for j in 0..picked.len() {
                let i = (j + step as usize) % picked.len();
                let (kind, at) = (picked[i], t + OFFSET_NS[picked[i]]);
                if kind == 1 && !mic_gives(mic, at) {
                    continue;
                }
                AudioSink::samples(&mut st, i, &buffers[kind], 480, at as i64);
                let media = match act {
                    Act::Pause if at >= ACT_TO => Some(at - (ACT_TO - ACT_FROM)),
                    Act::Pause if at >= ACT_FROM => None,
                    _ => Some(at),
                };
                given_ns = given_ns.max(media.map_or(0, |m| m + 10_000_000));
            }
        }
        let mut tracks = Vec::new();
        by_sample(&rx, &mut tracks, what);
        let mix_before_end = tracks.first().map_or(0, Vec::len);
        drop(st);
        by_sample(&rx, &mut tracks, what);
        let given_before_end = crate::mixdown::sample_at(given_ns) as usize;
        Run { tracks, names: file.iter().map(|t| t.name.clone()).collect(), mix_before_end, given_before_end }
    }

    /// Whether the microphone gives its sound at capture time `t` in a run of the class.
    fn mic_gives(mic: MicGives, t: u64) -> bool {
        match mic {
            MicGives::Sound => true,
            MicGives::Nothing => false,
            MicGives::Drops => !(DROP_FROM..DROP_TO).contains(&t),
            MicGives::Gone => !(DROP_FROM..GONE_TO).contains(&t),
            MicGives::Unplugged => t < DROP_FROM,
        }
    }

    /// Whether source `kind` is heard at capture time `t` in a run of the class (None: too close to a moment something
    /// changes, where a mute takes the 20 ms it falls in).
    fn class_heard(kind: usize, t: u64, act: Act, mic: MicGives) -> Option<bool> {
        let edges = [OFFSET_NS[kind], ACT_FROM, ACT_TO, DROP_FROM, DROP_TO, GONE_TO, RUN_NS + OFFSET_NS[kind]];
        if edges.iter().any(|e| t.abs_diff(*e) < 30_000_000) {
            return None;
        }
        let given = t >= OFFSET_NS[kind] && t < RUN_NS + OFFSET_NS[kind] && (kind != 1 || mic_gives(mic, t));
        let acting = (ACT_FROM..ACT_TO).contains(&t);
        let muted = acting
            && match act {
                Act::MuteMic => kind == 1,
                Act::MuteComputer => kind != 1,
                Act::Panic => true,
                Act::Nothing | Act::Pause => false,
            };
        Some(given && !muted)
    }

    /// The class of the recording's sound (the model in [`crate::mixdown`]): every combination of the sounds allowed (the
    /// computer's, the microphone, a media file, a program) × nothing, a mute of the microphone, of the computer's sound,
    /// the panic key or a pause × a microphone that gives sound, gives nothing, stops a while, goes for longer than it is
    /// waited for and comes back, or goes for good. The file's first track is the mix: at each sample, exactly the sounds
    /// summed that are on their own tracks then (a mute or a pause takes a voice out of both at once; a microphone back
    /// after it was gone is in both from its first sample), and it goes on while a microphone gives nothing; every other
    /// track holds its own sound alone, heard when it is allowed, given and not muted; a sound not allowed is in no track.
    /// Every track starts with the mix and is as long, silence wherever its sound gave nothing (none there, gone for a
    /// while, gone for good): an editor never finds one shorter.
    #[test]
    fn the_mix_holds_exactly_the_sounds_allowed_and_heard_and_each_track_its_own() {
        let all = class_targets();
        for allowed in 0u32..16 {
            let picked: Vec<usize> = (0..4).filter(|k| allowed & (1 << k) != 0).collect();
            for act in [Act::Nothing, Act::MuteMic, Act::MuteComputer, Act::Panic, Act::Pause] {
                for mic in [MicGives::Sound, MicGives::Nothing, MicGives::Drops, MicGives::Gone, MicGives::Unplugged] {
                    let what = format!("{:?} {act:?} {mic:?}", picked.iter().map(|k| all[*k].1.as_str()).collect::<Vec<_>>());
                    let run = class_run(&picked, act, mic, &what);
                    let n = picked.len();
                    // the tracks: the mix, then each sound allowed, named
                    let mut names: Vec<String> = picked.iter().map(|k| all[*k].1.clone()).collect();
                    if n > 0 {
                        names.insert(0, tr("Mix").to_string());
                    }
                    assert_eq!(run.names, names, "{what}: the file's tracks");
                    assert!(run.tracks.len() <= names.len(), "{what}: sound given to a track the file does not have");
                    let track = |t: usize| run.tracks.get(t).map_or(&[][..], Vec::as_slice);
                    // every track as long as the mix, from where it starts, without a hole
                    if n > 0 {
                        let start = |t: usize| track(t).iter().position(|v| !v.is_nan());
                        let media_ns = if act == Act::Pause { RUN_NS - (ACT_TO - ACT_FROM) } else { RUN_NS };
                        assert!(track(0).len() as u64 + 2 * FRAME_SAMPLES as u64 >= media_ns * 48 / 1_000_000, "{what}: the mix is short");
                        for (t, name) in names.iter().enumerate() {
                            assert_eq!((start(t), track(t).len()), (start(0), track(0).len()), "{what}: {name} starts and ends with the mix");
                            let from = start(t).unwrap_or(0);
                            assert!(track(t)[from..].iter().all(|v| !v.is_nan()), "{what}: {name} has a hole");
                        }
                    }
                    // each sound's track: its own sound alone, when it is heard
                    for (k, &kind) in picked.iter().enumerate() {
                        for (p, v) in track(1 + k).iter().enumerate() {
                            assert!(v.is_nan() || *v == 0.0 || *v == SIG[kind], "{what}: {} holds {v} at sample {p}", names[1 + k]);
                            let media = p as u64 * 1_000_000_000 / 48_000;
                            let t = if act == Act::Pause && media >= ACT_FROM { media + (ACT_TO - ACT_FROM) } else { media };
                            if let Some(heard) = class_heard(kind, t, act, mic) {
                                assert_eq!(*v == SIG[kind], heard, "{what}: {} at {:.3} s ({v})", names[1 + k], t as f64 / 1e9);
                            }
                        }
                    }
                    // the mix: at each sample, the sounds summed (a program's is in the computer's) heard on their tracks
                    let summed = |kind: usize| kind != 3 || !picked.contains(&0);
                    // (to the end of the sounds summed: a program's, in the computer's sound, may last a little longer)
                    let end = (0..n).filter(|&k| summed(picked[k])).map(|k| track(1 + k).len()).max().unwrap_or(0);
                    for p in 0..end {
                        let m = track(0).get(p).copied().unwrap_or(f32::NAN);
                        let want: f32 =
                            (0..n).filter(|&k| summed(picked[k]) && track(1 + k).get(p) == Some(&SIG[picked[k]])).map(|k| SIG[picked[k]]).sum();
                        assert_eq!(m, want, "{what}: the mix at sample {p} ({:.3} s of media)", p as f64 / 48_000.0);
                    }
                    // the mix never stops for a microphone that gives nothing: at the end (it gives, or it is gone) the
                    // mix is only as far behind as a source back is still taken from its first sample
                    if picked.iter().any(|k| *k != 1) {
                        let behind = run.given_before_end.saturating_sub(run.mix_before_end);
                        assert!(behind <= crate::mixdown::BACK as usize + 2 * FRAME_SAMPLES, "{what}: the mix waited {behind} samples");
                    }
                }
            }
        }
    }

    /// Each media file of the scenes (the one on the air and the ones it may switch to) has its sound on a track of its
    /// own, once however many layers show it, named after the file.
    #[test]
    fn each_media_file_has_its_sound_on_a_track() {
        let mut o = RecordOptions::new(Source::Monitor { connector: "DP-1".into() }, PathBuf::from("/x/aula.mp4"));
        o.desktop_audio = None;
        o.mic = None;
        let r = Rect { x: 0, y: 0, width: 640, height: 360 };
        let media = |p: &str| crate::scene::Layer::plain(Source::Media { path: p.into(), looped: true }, r);
        let scene = |layers| crate::scene::Scene { width: 1920, height: 1080, layers };
        o.scene = Some(scene(vec![media("/v/vinheta.mkv"), media("/v//./vinheta.mkv")]));
        o.collection = vec![scene(vec![media("/v/fundo.webm")])];
        let t = o.audio_targets();
        assert_eq!(
            t,
            vec![
                (AudioTarget::Media { path: "/v/vinheta.mkv".into() }, trf("Sound of {app}", &[("app", "vinheta".into())])),
                (AudioTarget::Media { path: "/v/fundo.webm".into() }, trf("Sound of {app}", &[("app", "fundo".into())])),
            ]
        );
    }

    /// Each program's sound is a track of its own after the computer's sound and the microphone, named after the
    /// program (its ISO file too, never with a folder sign in it), at most four.
    #[test]
    fn each_programs_sound_is_a_track_of_its_own() {
        let mut o = RecordOptions::new(Source::Monitor { connector: "DP-1".into() }, PathBuf::from("/x/aula.mp4"));
        let app = |b: &str, n: &str| cast_capture::AppSound { binary: b.into(), name: n.into() };
        o.app_audio = vec![app("firefox", "Firefox"), app("", "a/b"), app("x1", ""), app("x2", "X2"), app("x3", "X3")];
        o.iso_audio = true;
        let t = o.audio_targets();
        assert_eq!(t.len(), 2 + MAX_APP_SOUNDS);
        assert_eq!(t[2].0, AudioTarget::App { app: app("firefox", "Firefox") });
        assert_eq!(t[2].1, trf("Sound of {app}", &[("app", "Firefox".into())]));
        assert_eq!(t[3].1, trf("Sound of {app}", &[("app", "a_b".into())]));
        assert_eq!(t[4].1, trf("Sound of {app}", &[("app", "x1".into())]));
        let names: Vec<String> = t.iter().map(|(_, n)| n.clone()).collect();
        let isos = o.iso_paths(&names);
        assert!(isos.iter().all(|p| p.parent() == Some(Path::new("/x"))), "{isos:?}");
        assert!(isos[2].to_string_lossy().contains("firefox"), "{isos:?}");
    }

    /// A named device is taken by the serial the service resolved (that very node), else by its name; the defaults
    /// name none.
    #[test]
    fn a_named_device_is_taken_by_its_serial() {
        let mut o = RecordOptions::new(Source::Monitor { connector: "DP-1".into() }, PathBuf::from("/x/a.mp4"));
        assert_eq!(
            o.audio_targets().iter().map(|(t, _)| t.clone()).collect::<Vec<_>>(),
            vec![AudioTarget::Desktop { sink: None }, AudioTarget::Mic { source: None }]
        );
        o.mic = Some(AudioChoice::Named("lab-mic".into()));
        o.desktop_audio = Some(AudioChoice::Off);
        assert_eq!(o.audio_targets()[0].0, AudioTarget::Mic { source: Some("lab-mic".into()) });
        o.mic_serial = Some("42".into());
        assert_eq!(o.audio_targets()[0].0, AudioTarget::Mic { source: Some("42".into()) });
    }

    /// A sink told of a failure (a panic the capture's guard caught) fails the recording visibly: the threads stop, the
    /// status has the error, and the daemon is told (it sends recording_failed).
    /// The live picture of a single source comes at 20 pictures a second when the source sends more (two frames of
    /// three at 30 fps: the old gap rule took one of two, 15), every frame when it sends fewer, with jitter, and never
    /// in a burst; a paced feed (a scene preview's compositor) is shown whole.
    /// The live picture of an area shows only the area (a frame in memory too: it was the whole monitor squashed),
    /// and an area with nothing of it on the frame shows nothing at all (never the whole monitor); the recording of
    /// such an area fails with a reason instead of encoding the whole monitor.
    #[test]
    fn the_live_picture_and_the_recording_of_an_area_show_the_area_or_nothing() {
        // a 64 × 32 frame: left half red, right half blue (BGRA)
        let mut px = Vec::new();
        for _y in 0..32 {
            for x in 0..64 {
                px.extend_from_slice(if x < 32 { &[0, 0, 255, 255] } else { &[255, 0, 0, 255] });
            }
        }
        let frame = VideoFrame::Shm(cast_core::ShmFrame { data: &px, width: 64, height: 32, stride: 256, fourcc: fourcc::XRGB8888 });
        let shared = Arc::new(cast_core::preview::Shared::create().unwrap());
        shared.want_until(u64::MAX);
        let mut tap = PreviewTap::new(shared.clone());
        let mut out = Vec::new();
        tap.frame(&frame, 1_000_000_000, Some(Rect { x: 32, y: 0, width: 32, height: 32 }), None);
        let f = shared.read(&mut out).expect("a picture");
        assert_eq!((f.width, f.height), (32, 32));
        assert!(out.chunks(4).all(|p| p[..3] == [255, 0, 0]), "only the area (blue), nothing of the rest");
        // off the frame (or too small to be on it): nothing is written
        let seq = f.seq;
        for (k, off) in [Rect { x: 64, y: 0, width: 32, height: 32 }, Rect { x: 0, y: 0, width: 1, height: 1 }].into_iter().enumerate() {
            tap.frame(&frame, 2_000_000_000 + k as u64 * 1_000_000_000, Some(off), None);
            assert_eq!(shared.read(&mut out).unwrap().seq, seq, "{off:?}: nothing shown");
        }
        // the recording of an area off the monitor: no encoder opens on the whole monitor, the recording fails visibly
        let told = Arc::new(Mutex::new(Vec::new()));
        let t2 = told.clone();
        let (mut st, _rx) = tiny_video_state(Arc::new(Pauses::default()), Arc::new(move |e| t2.lock().unwrap().push(e)));
        st.encoder = None;
        st.crop = Some(Rect { x: 5000, y: 0, width: 640, height: 360 });
        st.format(&StreamFormat { width: 1920, height: 1080, fourcc: fourcc::XRGB8888, modifier: None });
        assert!(st.encoder.is_none(), "no encoder");
        let e = st.error.lock().unwrap().clone().expect("an error");
        let want = trf(
            "The area {w}×{h} at {x},{y} is not on the monitor ({mw}×{mh}): nothing is recorded",
            &[("w", "640".into()), ("h", "360".into()), ("x", "5000".into()), ("y", "0".into()), ("mw", "1920".into()), ("mh", "1080".into())],
        );
        assert_eq!(e, want);
    }

    #[test]
    fn the_live_picture_is_paced_by_slots() {
        let shared = Arc::new(cast_core::preview::Shared::create().unwrap());
        for (fps, want) in [(10u64, 10.0), (25, 20.0), (30, 20.0), (60, 20.0), (144, 20.0)] {
            let mut tap = PreviewTap::new(shared.clone());
            let (mut shown, mut last, mut least) = (0u32, None::<u64>, u64::MAX);
            for i in 0..fps * 10 {
                // ±2 ms of jitter on every frame
                let now = 1_000_000_000 + i * 1_000_000_000 / fps + (i % 3) * 2_000_000 - 2_000_000;
                if tap.due(now) {
                    shown += 1;
                    if let Some(l) = last {
                        least = least.min(now - l);
                    }
                    last = Some(now);
                }
            }
            let per_s = f64::from(shown) / 10.0;
            assert!((per_s - want).abs() <= 1.0, "{fps} fps: {per_s} pictures a second, want {want}");
            assert!(least >= 20_000_000 || fps <= 20, "{fps} fps: no burst ({} ms)", least / 1_000_000);
        }
        let mut paced = PreviewTap::paced(shared);
        assert!((0..100u64).all(|i| paced.due(1_000_000_000 + i * 50_000_000)), "every canvas of a paced feed");
    }

    #[test]
    fn a_failing_video_sink_ends_the_recording_visibly() {
        let told = Arc::new(Mutex::new(Vec::new()));
        let t2 = told.clone();
        let (mut st, rx) = tiny_video_state(Arc::new(Pauses::default()), Arc::new(move |e| t2.lock().unwrap().push(e)));
        VideoSink::failed(&mut st, "the encoder exploded");
        assert!(st.counters.failed.load(Ordering::Acquire));
        let error = st.error.lock().unwrap().clone().unwrap();
        assert!(error.contains("the encoder exploded"));
        assert_eq!(*told.lock().unwrap(), vec![error]);
        // nothing more is encoded once the recording failed
        let px = [0u8; 16];
        let frame = VideoFrame::Shm(cast_core::ShmFrame { width: 2, height: 2, stride: 8, fourcc: fourcc::XRGB8888, data: &px });
        st.frame(&frame, 2_000_000_000);
        assert!(rx.try_recv().is_err());
    }

    #[test]
    fn a_pause_leaves_its_frames_out_and_the_file_goes_on_from_a_keyframe() {
        const S: u64 = 1_000_000_000;
        let pauses = Arc::new(Pauses::default());
        let (mut st, rx) = tiny_video_state(pauses.clone(), Arc::new(|_| {}));
        let px = [0u8; 16];
        let frame = VideoFrame::Shm(cast_core::ShmFrame { width: 2, height: 2, stride: 8, fourcc: fourcc::XRGB8888, data: &px });
        // frames at 1,5 s and 1,7 s of media; a pause from 2 s to 5 s of the clock; frames inside it; then after
        st.frame(&frame, S + 1_500_000_000);
        st.frame(&frame, S + 1_700_000_000);
        pauses.pause(S + 2 * S);
        st.frame(&frame, S + 2_500_000_000);
        st.frame(&frame, S + 4 * S);
        pauses.resume(S + 5 * S);
        st.frame(&frame, S + 5_100_000_000);
        st.frame(&frame, S + 5_200_000_000);
        let got: Vec<(u64, bool)> =
            rx.try_iter().filter_map(|m| if let MuxMsg::Video { pts_ns, key, .. } = m { Some((pts_ns, key)) } else { None }).collect();
        assert_eq!(
            got,
            vec![(1_500_000_000, true), (1_700_000_000, false), (2_100_000_000, true), (2_200_000_000, false)],
            "the pause's frames are left out, the media time goes on with no gap, from a keyframe"
        );
        assert_eq!(st.counters.dropped.load(Ordering::Relaxed), 0, "a pause is not a dropped frame");
    }

    #[test]
    fn keyframes_come_every_two_seconds_of_media_time() {
        assert!(keyframe_due(None, 0), "the first frame");
        assert!(!keyframe_due(Some(0), 1_999_999_999));
        assert!(keyframe_due(Some(0), 2_000_000_000));
        assert!(!keyframe_due(Some(5_000_000_000), 6_999_999_999));
        assert!(keyframe_due(Some(5_000_000_000), 7_000_000_000));
        assert_eq!(KEYFRAME_NS, 2_000_000_000);
    }

    /// The video sink keeps the recording's rate (round 30: a 30 fps source in a "10 fps" recording gave 299 frames in
    /// 10.5 s) and the last state of a change (round 31: a frame 10 ms after another, then a still screen, never went
    /// in): an early frame is held back, the capture told when to hand it again, and handed again it goes in at that
    /// time; a 60 fps source at 30 gives 30 frames a second.
    #[test]
    fn the_video_sink_keeps_the_rate_and_the_last_change() {
        const S: u64 = 1_000_000_000;
        let (mut st, rx) = tiny_video_state(Arc::new(Pauses::default()), Arc::new(|_| {}));
        let px = [0u8; 16];
        let frame = VideoFrame::Shm(cast_core::ShmFrame { width: 2, height: 2, stride: 8, fourcc: fourcc::XRGB8888, data: &px });
        let pts = |rx: &Receiver<MuxMsg>| {
            rx.try_iter().filter_map(|m| if let MuxMsg::Video { pts_ns, .. } = m { Some(pts_ns) } else { None }).collect::<Vec<_>>()
        };
        // (the clock's origin at 1 s: a frame received at 2 s is at 1 s of media)
        assert_eq!(st.frame(&frame, 2 * S), None, "the first goes in");
        let again = st.frame(&frame, 2 * S + 10_000_000).expect("10 ms later: held back");
        assert!((2 * S + 10_000_000..2 * S + 34_000_000).contains(&again), "handed again within a frame: {again}");
        assert_eq!(pts(&rx), [S], "held: not encoded yet");
        assert_eq!(st.frame(&frame, again), None, "handed again, it goes in");
        assert_eq!(pts(&rx), [again - S], "at its time");
        // a 60 fps source for 2 s: 60 frames (each early one held back, then a newer one comes first)
        let from = 3 * S;
        let mut held = 0;
        for k in 0..120 {
            if st.frame(&frame, from + k * S / 60).is_some() {
                held += 1;
            }
        }
        let got = pts(&rx);
        assert!((59..=61).contains(&got.len()), "{} frames in 2 s at 30 fps", got.len());
        assert!((59..=61).contains(&held), "{held} held back");
    }

    /// One window is captured only as the app the person approved: a window held to no app is refused (the service
    /// always holds it to one), another app's window with that id is refused, and only a window named in this very
    /// process (the command line) is held to the app that has it when it starts.
    #[test]
    fn a_window_held_to_no_app_is_never_captured() {
        let open = vec![cast_capture::Window { id: 7, title: "Notes".into(), app_id: "org.lab.Editor".into() }];
        let mut o = RecordOptions::new(Source::Window { id: 7 }, "/x/a.mp4".into());
        assert_eq!(check_single_window(7, &o, &open), Err(trf("Window {id} was not approved for this recording", &[("id", "7".into())])));
        o.approved_windows = vec![(7, "org.lab.Other".into())];
        assert_eq!(check_single_window(7, &o, &open), Err(trf("Window {id} is not the one approved any more", &[("id", "7".into())])));
        o.approved_windows = vec![(7, "org.lab.Editor".into())];
        assert_eq!(check_single_window(7, &o, &open), Ok(()));
        assert_eq!(check_single_window(7, &o, &[]), Err(trf("Window {id} is not open", &[("id", "7".into())])));
        // named on the command line: the app that has it now, and only a window that is open
        let mut here = RecordOptions::new(Source::Window { id: 7 }, "/x/a.mp4".into());
        here.window_named_here = true;
        assert_eq!(check_single_window(7, &here, &open), Ok(()));
        assert_eq!(check_single_window(8, &here, &open), Err(trf("Window {id} is not open", &[("id", "8".into())])));
        // an approval given still wins over "named here"
        here.approved_windows = vec![(7, "org.lab.Other".into())];
        assert!(check_single_window(7, &here, &open).is_err());
    }

    #[test]
    fn normalize_limits_fps_and_bitrate_for_every_caller() {
        let mut o = RecordOptions::new(Source::Window { id: 1 }, "/x/a.mp4".into());
        (o.fps, o.bitrate_kbps) = (0, u32::MAX);
        o.normalize();
        assert_eq!((o.fps, o.bitrate_kbps), (MIN_FPS, MAX_BITRATE_KBPS));
        (o.fps, o.bitrate_kbps) = (100_000, 8000);
        o.normalize();
        assert_eq!((o.fps, o.bitrate_kbps), (MAX_FPS, 8000));
    }

    fn scratch(name: &str) -> PathBuf {
        let dir = cast_core::testing::path(&format!("kalango-cast-recorder-{name}"));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    /// The check made before the person is asked and the file's opening apply one rule to the folder (round F8: a path
    /// through a folder that is a symbolic link passed the check, the person approved, and only then the recording was
    /// refused with "the folder is not a folder"): every folder the opening refuses, the check refuses first, with the
    /// same sentence; one the opening takes, the check takes.
    #[test]
    fn the_check_before_asking_refuses_every_folder_the_opening_refuses_with_the_same_words() {
        let dir = scratch("one-folder-rule");
        let real = dir.join("Videos");
        std::fs::create_dir(&real).unwrap();
        std::os::unix::fs::symlink(&real, dir.join("link")).unwrap();
        std::os::unix::fs::symlink(dir.join("nothing"), dir.join("dangling")).unwrap();
        std::fs::write(dir.join("file"), b"x").unwrap();
        let shown = |p: &Path| p.display().to_string();
        let canonical = std::fs::canonicalize(&real).unwrap();
        let cases = [
            (
                dir.join("link/y.mp4"),
                trf(
                    "The folder {path} is a symbolic link: record into the folder it points to, {real}",
                    &[("path", shown(&dir.join("link"))), ("real", shown(&canonical))],
                ),
            ),
            (
                dir.join("dangling/y.mp4"),
                trf(
                    "The folder {path} is a symbolic link that leads to no folder: record into a real folder",
                    &[("path", shown(&dir.join("dangling")))],
                ),
            ),
            (dir.join("file/y.mp4"), trf("{path} is not a folder", &[("path", shown(&dir.join("file")))])),
            (dir.join("none/y.mp4"), trf("The folder {path} does not exist", &[("path", shown(&dir.join("none")))])),
        ];
        for (path, said) in cases {
            assert_eq!(check_output_path(&path, false), Err(said.clone()), "{}", path.display());
            let opened = cast_mux::open_output(&path, false).map(|_| ()).map_err(|e| e.to_string());
            assert_eq!(opened, Err(said), "the opening says the same: {}", path.display());
        }
        // a link on the way to the folder is followed, by both (only the folder itself may not be one)
        std::fs::create_dir(real.join("sub")).unwrap();
        assert_eq!(check_output_path(&dir.join("link/sub/y.mp4"), false), Ok(false));
        assert!(cast_mux::open_output(&dir.join("link/sub/y.mp4"), false).is_ok());
        assert_eq!(check_output_path(&real.join("y.mp4"), false), Ok(false), "the real folder");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_panic_in_the_start_leaves_no_empty_file_and_is_an_error() {
        let dir = scratch("panic");
        let path = dir.join("a.mp4");
        PANIC_IN_START.with(|p| p.set(true));
        let r = Recorder::start(RecordOptions::new(Source::Window { id: 1 }, path.clone()));
        PANIC_IN_START.with(|p| p.set(false));
        assert!(r.err().is_some_and(|e| e.contains("injected panic")));
        assert!(!path.exists(), "the empty file open_output created was removed");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A new recording at a name where a deleted one had markers: those markers go at the start (the inode can be reused).
    #[test]
    fn a_new_recording_starts_without_an_older_ones_markers() {
        let dir = scratch("stale-markers");
        let path = dir.join("a.mp4");
        std::fs::write(cast_core::markers::sidecar(&path), r#"{"marcadores":[{"at_s":1.0,"label":"old"}]}"#).unwrap();
        let mut o = RecordOptions::new(Source::Window { id: 1 }, path.clone());
        o.dbus_address = Some("unix:path=/nonexistent/kalango-cast-test-bus".into());
        assert!(Recorder::start(o).is_err());
        assert!(!cast_core::markers::sidecar(&path).exists(), "the older recording's markers are gone");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Approved overwrite: a start that fails leaves the old recording as it was, and no new file behind.
    #[test]
    fn replacing_a_recording_loses_nothing_when_the_start_fails() {
        let dir = scratch("replace");
        let path = dir.join("a.mp4");
        let old = [&[0u8, 0, 0, 16][..], b"ftypisom", &[0, 0, 0, 0], b"old recording"].concat();
        std::fs::write(&path, &old).unwrap();
        let mut o = RecordOptions::new(Source::Window { id: 1 }, path.clone());
        o.overwrite = true;
        // no compositor on this bus: the start fails after the file was opened
        o.dbus_address = Some("unix:path=/nonexistent/kalango-cast-test-bus".into());
        assert!(Recorder::start(o).is_err());
        assert_eq!(std::fs::read(&path).unwrap(), old, "the old recording is untouched");
        let left: Vec<_> = std::fs::read_dir(&dir).unwrap().flatten().map(|e| e.file_name()).collect();
        assert_eq!(left.len(), 1, "no new file is left behind: {left:?}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_failed_start_never_removes_a_file_it_did_not_create() {
        let dir = scratch("foreign");
        let path = dir.join("a.mp4");
        std::fs::write(&path, b"").unwrap();
        // not ours (no overwrite): refused at the open, and the empty file that is there stays
        let r = Recorder::start(RecordOptions::new(Source::Window { id: 1 }, path.clone()));
        assert!(r.is_err());
        assert!(path.exists());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_panic_in_a_capture_callback_ends_the_recording_visibly() {
        let counters = Counters::default();
        let error = Mutex::new(None);
        let told = Mutex::new(Vec::new());
        fail_capture("encoder exploded", &counters, &error, &|e| told.lock().unwrap().push(e));
        assert!(counters.failed.load(Ordering::Acquire), "the capture threads stop");
        let text = error.lock().unwrap().clone().unwrap();
        assert!(text.contains("encoder exploded") && text.starts_with(tr("The capture crashed")), "{text}");
        assert_eq!(*told.lock().unwrap(), vec![text]);
    }

    #[test]
    fn a_sound_that_cannot_start_is_reported_not_only_printed() {
        let (a, why) = audio_outcome::<u8>(Err(cast_capture::CaptureError("no PipeWire".into())));
        assert!(a.is_none());
        assert!(why.unwrap().contains("no PipeWire"));
        let (a, why) = audio_outcome(Ok(7u8));
        assert_eq!((a, why), (Some(7), None));
        let status = Status { audio_error: Some("x".into()), ..Status::default() };
        assert_eq!(serde_json::to_value(&status).unwrap()["audio_error"], "x");
    }

    /// The video samples of a file's published fragments: (start, duration) in 90 kHz ticks.
    fn video_samples(p: &std::path::Path) -> Vec<(u64, u64)> {
        video_fragments_of(p).into_iter().flatten().map(|(t, d, _)| (t, d)).collect()
    }

    /// The video samples of each published fragment: (start, duration, flags).
    fn video_fragments_of(p: &std::path::Path) -> Vec<Vec<(u64, u64, u32)>> {
        let d = std::fs::read(p).unwrap();
        let be32 = |at: usize| u32::from_be_bytes(d[at..at + 4].try_into().unwrap());
        let boxes = |at: usize, end: usize| {
            let mut out = Vec::new();
            let mut i = at;
            while i + 8 <= end {
                let size = be32(i) as usize;
                if size < 8 || i + size > end {
                    break;
                }
                out.push((d[i + 4..i + 8].to_vec(), i, size));
                i += size;
            }
            out
        };
        let mut fragments = Vec::new();
        for (k, m, size) in boxes(0, d.len()) {
            if k != b"moof" {
                continue;
            }
            let mut samples = Vec::new();
            for (k, t, tsize) in boxes(m + 8, m + size) {
                if k != b"traf" {
                    continue;
                }
                let parts = boxes(t + 8, t + tsize);
                let at = |kind: &[u8]| parts.iter().find(|p| p.0 == kind).unwrap().1;
                if be32(at(b"tfhd") + 12) != 1 {
                    continue;
                }
                let mut time = u64::from_be_bytes(d[at(b"tfdt") + 12..at(b"tfdt") + 20].try_into().unwrap());
                let trun = at(b"trun");
                for j in 0..be32(trun + 12) as usize {
                    let dur = u64::from(be32(trun + 20 + j * 12));
                    samples.push((time, dur, be32(trun + 28 + j * 12)));
                    time += dur;
                }
            }
            if !samples.is_empty() {
                fragments.push(samples);
            }
        }
        fragments
    }

    /// While messages keep coming the mux never tells the writer the time goes on (only when nothing came for a
    /// moment): a "now" far ahead of the frames (a capture clock running ahead of a busy mux) never cuts a fragment
    /// off its keyframe (round 31: a tick before each queued message pushed the picture to disk at every frame).
    #[test]
    fn the_mux_never_ticks_while_messages_come() {
        let dir = cast_core::testing::path("cast-mux-busy");
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("busy.mp4");
        let p2 = path.clone();
        let open: Opener = Box::new(move |config| Writer::create(&p2, config, false));
        let (tx, rx) = mpsc::sync_channel::<MuxMsg>(512);
        let (rv, _) = mpsc::sync_channel(1);
        let (ra, _) = mpsc::sync_channel(1);
        let media_now: MediaNow = Arc::new(|| Some(100_000_000_000));
        let extras = MuxExtras { media_now: Some(media_now), ..MuxExtras::default() };
        let mux = std::thread::spawn(move || {
            mux_thread(open, vec![], rx, rv, ra, Arc::new(Counters::default()), Arc::new(Mutex::new(None)), Arc::new(|_| {}), extras)
        });
        tx.send(MuxMsg::Start(track())).unwrap();
        // 4.5 s of frames 50 ms apart, sent in real time (never 250 ms without one), a keyframe every 2 s
        for k in 0..90u64 {
            tx.send(video(k * 50, k % 40 == 0)).unwrap();
            std::thread::sleep(Duration::from_millis(50));
        }
        tx.send(MuxMsg::EndAt(4_500_000_000)).unwrap();
        tx.send(MuxMsg::Finish).unwrap();
        assert!(mux.join().unwrap().is_ok());
        let fragments = video_fragments_of(&path);
        assert_eq!(fragments.len(), 3, "a fragment at each keyframe: {:?}", fragments.iter().map(Vec::len).collect::<Vec<_>>());
        assert!(fragments.iter().all(|f| f[0].2 == 0x0200_0000), "each starts at its keyframe");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A recording's mux as the recorder makes it ([`recording_extras`], [`recording_media_now`]): when nothing comes,
    /// it tells the writer the time goes on, so a still screen reaches the disk (round 31: the recorder's wiring was
    /// untested; without it a picture held 1.6 s would not be on disk).
    #[test]
    fn a_recordings_mux_puts_a_still_picture_on_disk() {
        let dir = cast_core::testing::path("cast-mux-still");
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("still.mp4");
        let p2 = path.clone();
        let open: Opener = Box::new(move |config| Writer::create(&p2, config, false));
        let (tx, rx) = mpsc::sync_channel::<MuxMsg>(64);
        let (rv, _) = mpsc::sync_channel(1);
        let (ra, _) = mpsc::sync_channel(1);
        let markers = Arc::new(MarkerBook::new(path.clone(), None, true));
        let gate = Arc::new(AtomicBool::new(true));
        let extras = recording_extras(
            None,
            vec![],
            None,
            markers,
            gate,
            recording_media_now(MediaClock::starting_now(), Arc::new(Pauses::default())),
            Arc::new(AtomicBool::new(false)),
        );
        assert!(extras.media_now.is_some());
        let mux = std::thread::spawn(move || {
            mux_thread(open, vec![], rx, rv, ra, Arc::new(Counters::default()), Arc::new(Mutex::new(None)), Arc::new(|_| {}), extras)
        });
        tx.send(MuxMsg::Start(track())).unwrap();
        tx.send(video(0, true)).unwrap();
        // the screen still: nothing comes; within about a second the picture is on disk, lasting a second or more
        // (waited for up to 20 s: a loaded machine syncs slowly)
        let until = std::time::Instant::now() + Duration::from_secs(20);
        let on_disk = loop {
            std::thread::sleep(Duration::from_millis(100));
            // (the file is made when the mux takes the start: on a loaded machine, maybe not yet)
            let i = cast_mux::inspect::inspect_file(&path);
            if i.as_ref().is_ok_and(|i| i.fragments >= 1) || std::time::Instant::now() > until {
                break i.unwrap();
            }
        };
        let video_end = on_disk.video().map_or(0, |v| v.end_ticks);
        assert!(on_disk.fragments >= 1 && video_end >= 90_000, "the still picture on disk: {on_disk:?}");
        tx.send(MuxMsg::Finish).unwrap();
        assert!(mux.join().unwrap().is_ok());
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A pause puts what came before it on disk at once, in a fragment (F21: a crash during a pause lost 1.3 s of before
    /// it, the pause never closing the fragment it was in); after the pause the file goes on, the picture before the pause
    /// lasting until the next one.
    #[test]
    fn a_pause_puts_what_came_before_it_on_disk() {
        let dir = cast_core::testing::path("cast-mux-pause-close");
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("paused.mp4");
        let p2 = path.clone();
        let open: Opener = Box::new(move |config| Writer::create(&p2, config, false));
        let (tx, rx) = mpsc::sync_channel::<MuxMsg>(256);
        let (rv, _) = mpsc::sync_channel(1);
        let (ra, _) = mpsc::sync_channel(1);
        let (clock, pauses) = (MediaClock::starting_now(), Arc::new(Pauses::default()));
        let extras = MuxExtras {
            media_now: Some(recording_media_now(clock, pauses.clone())),
            paused_at: Some(recording_paused_at(clock, pauses.clone())),
            ..MuxExtras::default()
        };
        let mux = std::thread::spawn(move || {
            mux_thread(open, vec![], rx, rv, ra, Arc::new(Counters::default()), Arc::new(Mutex::new(None)), Arc::new(|_| {}), extras)
        });
        tx.send(MuxMsg::Start(track())).unwrap();
        // 0.6 s of frames at their own times (less than a fragment: nothing cuts one), then the pause
        let mut sent = 0u64;
        while clock.now() < 600_000_000 {
            tx.send(video(clock.now().max(0) as u64 / 1_000_000, sent == 0)).unwrap();
            sent += 1;
            std::thread::sleep(Duration::from_millis(33));
        }
        assert!(pauses.pause(monotonic_ns()));
        let paused_at = pauses.media_now(&clock) as u64;
        let on_disk = || cast_mux::inspect::inspect_file(&path).ok().and_then(|i| i.video().map(|v| (v.samples, v.end_ticks)));
        assert!(soon(|| on_disk().is_some_and(|(n, _)| n == sent)), "every frame before the pause on disk: {:?} of {sent}", on_disk());
        let (_, end) = on_disk().unwrap();
        assert!(end + 9_000 >= paused_at * 90 / 1_000_000, "the last picture lasts until the pause: {end} ticks, paused at {paused_at} ns");
        // the pause goes on: nothing more is written for it
        std::thread::sleep(Duration::from_millis(600));
        assert_eq!(on_disk().map(|(n, _)| n), Some(sent));
        // resumed: the file goes on from a keyframe at the pause's media time
        assert!(pauses.resume(monotonic_ns()));
        for k in 0..5u64 {
            tx.send(video(paused_at / 1_000_000 + k * 33, k == 0)).unwrap();
        }
        tx.send(MuxMsg::Finish).unwrap();
        assert!(mux.join().unwrap().is_ok());
        let i = cast_mux::inspect::inspect_file(&path).unwrap();
        assert_eq!(i.video().map(|v| v.samples), Some(sent + 5), "{i:?}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The mux falls behind (frames queued while a tick's "now" is already 4.5 s): the frames that come after keep
    /// their own times, none squeezed, no hole (round 31: a slow fsync crushed 129 of 544 frames to 0 spacing).
    #[test]
    fn frames_queued_behind_a_tick_keep_their_times() {
        let dir = cast_core::testing::path("cast-mux-behind");
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("behind.mp4");
        let p2 = path.clone();
        let open: Opener = Box::new(move |config| Writer::create(&p2, config, false));
        let (tx, rx) = mpsc::sync_channel::<MuxMsg>(512);
        let (rv, _) = mpsc::sync_channel(1);
        let (ra, _) = mpsc::sync_channel(1);
        // "now" as the mux sees it: set by the test
        let now = Arc::new(std::sync::atomic::AtomicU64::new(0));
        let n2 = now.clone();
        let media_now: MediaNow = Arc::new(move || Some(n2.load(Ordering::Acquire)));
        let extras = MuxExtras { media_now: Some(media_now), ..MuxExtras::default() };
        let mux = std::thread::spawn(move || {
            mux_thread(open, vec![], rx, rv, ra, Arc::new(Counters::default()), Arc::new(Mutex::new(None)), Arc::new(|_| {}), extras)
        });
        tx.send(MuxMsg::Start(track())).unwrap();
        let frame = |ms: u64| video(ms, ms.is_multiple_of(2_000));
        let mut sent = Vec::new();
        let mut ms = 0;
        while ms < 3_000 {
            tx.send(frame(ms)).unwrap();
            sent.push(ms);
            ms += 50;
        }
        // the mux is 1.5 s behind: its clock says 4.5 s and ticks (nothing queued for a moment), then the frames come
        now.store(4_500_000_000, Ordering::Release);
        std::thread::sleep(Duration::from_millis(700));
        while ms < 8_000 {
            tx.send(frame(ms)).unwrap();
            sent.push(ms);
            ms += 50;
        }
        tx.send(MuxMsg::EndAt(8_000_000_000)).unwrap();
        tx.send(MuxMsg::Finish).unwrap();
        assert!(mux.join().unwrap().is_ok());
        let samples = video_samples(&path);
        assert_eq!(samples.len(), sent.len());
        for (k, (start, _)) in samples.iter().enumerate().skip(1) {
            assert_eq!(*start, sent[k] * 90, "frame {k} at its own time");
        }
        for w in samples.windows(2) {
            assert_eq!(w[0].0 + w[0].1, w[1].0, "each lasts until the next");
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The mux fills the replay buffer, which lives in memory: a copy is taken from it at any time, never through the
    /// mux, so a mux held by a stuck disk (its publisher's queue full, round 35) does not hold the copy back, nor makes
    /// it look empty.
    #[test]
    fn the_writer_keeps_a_replay_copied_from_memory_even_when_its_disk_is_stuck() {
        let dir = cast_core::testing::path("cast-replay-stuck");
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("a.mp4");
        let (tx, rx) = mpsc::sync_channel::<MuxMsg>(64);
        let (rv, _) = mpsc::sync_channel(1);
        let (ra, _) = mpsc::sync_channel(1);
        let stuck: Arc<Mutex<Option<Arc<AtomicBool>>>> = Arc::default();
        let (p2, s2) = (path.clone(), stuck.clone());
        let open: Opener = Box::new(move |config| {
            let w = Writer::create(&p2, config, false)?;
            w.stuck_disk().store(true, Ordering::SeqCst);
            *s2.lock().unwrap() = Some(w.stuck_disk());
            Ok(w)
        });
        let counters = Arc::new(Counters::default());
        let c2 = counters.clone();
        let replay = Replay::shared(crate::replay::Ring::new(30, 64 << 20));
        let r2 = replay.clone();
        let mux = std::thread::spawn(move || {
            mux_thread(
                open,
                vec![],
                rx,
                rv,
                ra,
                c2,
                Arc::new(Mutex::new(None)),
                Arc::new(|_| {}),
                MuxExtras { replay: Some(r2), ..MuxExtras::default() },
            )
        });
        tx.send(MuxMsg::Start(track())).unwrap();
        // 12 s of frames, a keyframe every 2 s: fragments pile up behind the stuck disk until the mux is held
        let feeder = std::thread::spawn(move || {
            for i in 0..360u64 {
                if tx.send(video(i * 33, i % 60 == 0)).is_err() {
                    break;
                }
            }
            tx
        });
        let end = Instant::now() + Duration::from_secs(10);
        // (the buffer grows until the mux is held: then it stays)
        let mut last = (0, Instant::now());
        while Instant::now() < end {
            let now = counters.replay_ms.load(Ordering::Relaxed);
            if now != last.0 {
                last = (now, Instant::now());
            } else if now >= 2_000 && last.1.elapsed() > Duration::from_millis(500) {
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(!feeder.is_finished(), "the mux is held by its disk (the frames wait in its queue)");
        let t0 = Instant::now();
        let (config, samples) = {
            let r = lock(&replay);
            (r.config.clone().expect("the file's configuration"), r.ring.snapshot())
        };
        assert!(t0.elapsed() < Duration::from_millis(200), "the copy waited {:?}", t0.elapsed());
        assert!(!config.sync, "a clip is written without syncing each fragment");
        assert!(samples.len() > 100, "a buffer that is not empty: {}", samples.len());
        assert!(matches!(samples[0], crate::replay::Sample::Video { key: true, .. }), "from a keyframe");
        // the disk comes back: everything goes on
        stuck.lock().unwrap().as_ref().unwrap().store(false, Ordering::SeqCst);
        let tx = feeder.join().unwrap();
        tx.send(MuxMsg::Finish).unwrap();
        assert!(mux.join().unwrap().is_ok());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn each_sound_also_goes_to_its_iso_file() {
        let dir = cast_core::testing::path("cast-iso");
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let iso = dir.join("a · ISO microphone.mp4");
        let (tx, rx) = mpsc::sync_channel::<MuxMsg>(256);
        let (rv, _) = mpsc::sync_channel(1);
        let (ra, _) = mpsc::sync_channel(1);
        let open: Opener = Box::new(|config| {
            // SAFETY: memfd_create with a static NUL-terminated name; the fd is owned by the File made from it.
            let fd = unsafe { libc::memfd_create(c"cast-iso".as_ptr(), 0) };
            assert!(fd >= 0);
            // SAFETY: fd is a fresh valid descriptor nothing else owns.
            Writer::from_file(unsafe { std::fs::File::from_raw_fd(fd) }, config)
        });
        let audio = vec![cast_mux::AudioTrack { channels: 2, pre_skip: 312, input_sample_rate: 48_000, name: "Microphone".into() }];
        let counters = Arc::new(Counters::default());
        let c2 = counters.clone();
        let paths = vec![iso.clone()];
        let mux = std::thread::spawn(move || {
            mux_thread(
                open,
                audio,
                rx,
                rv,
                ra,
                c2,
                Arc::new(Mutex::new(None)),
                Arc::new(|_| {}),
                MuxExtras { iso_paths: paths, ..MuxExtras::default() },
            )
        });
        tx.send(MuxMsg::Start(track())).unwrap();
        for i in 0..150u64 {
            tx.send(MuxMsg::Audio { track: 0, data: vec![0xfc, 0xff, 0xfe], pts_ns: i * 20_000_000 }).unwrap();
            if i % 2 == 0 {
                tx.send(video(i * 20, i == 0)).unwrap();
            }
        }
        tx.send(MuxMsg::Finish).unwrap();
        let _ = mux.join().unwrap();
        let i = cast_mux::inspect::inspect_file(&iso).unwrap();
        let a: Vec<_> = i.audio().collect();
        assert_eq!(a.len(), 1);
        assert_eq!(a[0].samples, 150, "every packet of the sound, in its own file");
        assert!(i.video().is_none());
        assert!(counters.iso_error.lock().unwrap().is_none());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    fn tiny(kind: EncoderKind) -> Box<dyn VideoEncoder> {
        let info = EncoderInfo { kind, codec: VideoCodec::H264, device: String::new(), hardware: false, zero_copy: false };
        Box::new(TinyEncoder { info, key_next: false })
    }

    /// On the GPU (skipped where there is none), with no screen: a scene preview of three formats writes them side by
    /// side in each frame of the live picture's region, each at its part and with its own layout, and says which.
    #[test]
    fn a_scene_preview_of_several_formats_shows_them_side_by_side() {
        let dir = std::env::temp_dir().join(format!("cast-preview-formats-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let write = |name: &str, rgba: [u8; 4]| {
            let p = dir.join(name);
            std::fs::write(&p, cast_core::picture::encode(4, 4, &rgba.repeat(16))).unwrap();
            std::fs::set_permissions(&p, std::os::unix::fs::PermissionsExt::from_mode(0o600)).unwrap();
            p
        };
        let r = |x, y, w, h| Rect { x, y, width: w, height: h };
        use crate::scene::{Layer, Scene};
        let scene = Scene {
            width: 1920,
            height: 1080,
            layers: vec![
                Layer::plain(Source::Image { path: write("red.kci", [255, 0, 0, 255]) }, r(0, 0, 1920, 1080)),
                Layer {
                    places: cast_core::FormatPlaces { vertical: Some(r(0, 0, 1080, 600).into()), square: None },
                    ..Layer::plain(Source::Image { path: write("blue.kci", [0, 0, 255, 255]) }, r(1408, 778, 480, 270))
                },
            ],
        };
        let shared = Arc::new(cast_core::preview::Shared::create().unwrap());
        shared.want_until(u64::MAX);
        let all = Format::Landscape.bit() | Format::Vertical.bit() | Format::Square.bit();
        let preview = match Preview::start_scene(&scene, all, false, None, crate::scene::Approved::default(), shared.clone()) {
            Ok(p) => p,
            Err(e) if e.starts_with(tr("The scene needs the GPU's OpenGL context")) => {
                eprintln!("no GPU here ({e}): skipped");
                return;
            }
            Err(e) => panic!("{e}"),
        };
        let mut buf = Vec::new();
        let t = Instant::now();
        // (the first canvases may come before the scene is on the air: black)
        let f = loop {
            match shared.read(&mut buf) {
                Some(f) if f.layout == all && buf[(200 * f.stride + 200 * 4) as usize + 2] > 200 => break f,
                _ if t.elapsed() > Duration::from_secs(5) => panic!("no frame of the three formats came"),
                _ => std::thread::sleep(Duration::from_millis(20)),
            }
        };
        assert_eq!((f.width, f.height), (1280, 432));
        // (blue, red) at a point of the frame
        let px = |x: u32, y: u32| {
            let i = (y * f.stride + x * 4) as usize;
            (buf[i], buf[i + 2])
        };
        assert_eq!((px(200, 200), px(700, 380)), ((0, 255), (255, 0)), "16:9: red, blue in the corner");
        assert_eq!((px(768 + 122, 60), px(768 + 122, 215), px(768 + 122, 400)), ((255, 0), (0, 255), (0, 0)), "9:16: its own layout");
        assert_eq!((px(1012 + 50, 134), px(1012 + 134, 20)), ((0, 255), (0, 0)), "1:1: the 16:9 fitted");
        preview.stop();
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// The other formats' frames go at the main frame's media time, each to its own file's place, and start their
    /// fragments with the main one's keyframes (every file's fragments begin at the same moments); one that lost a frame
    /// starts again from a keyframe of its own.
    #[test]
    fn the_other_formats_go_at_the_main_frames_time_and_keyframes() {
        const S: u64 = 1_000_000_000;
        let (mut st, rx) = tiny_video_state(Arc::new(Pauses::default()), Arc::new(|_| {}));
        let counters: Vec<Arc<OutputCounters>> = vec![Arc::default(), Arc::default()];
        for (f, c) in [Format::Vertical, Format::Square].into_iter().zip(&counters) {
            let (width, height) = f.canvas((1920, 1080));
            st.extras.push(ExtraOutput {
                shows: Shows::Format(f),
                width,
                height,
                encoder: Some(tiny(EncoderKind::Openh264)),
                out: EncodedFrame::default(),
                last_key_pts: None,
                broken: false,
                counters: c.clone(),
            });
        }
        use crate::scene::SceneSink;
        assert!(st.draws(Format::Landscape) && st.draws(Format::Vertical) && st.draws(Format::Square));
        let canvas = |id, (width, height): (u32, u32)| TextureFrame { id, width, height };
        let canvases = [canvas(1, (1920, 1080)), canvas(2, (1080, 1920)), canvas(3, (1080, 1080))];
        // 3 s at 10 frames a second (the writer's queue read as it goes)
        let mut main: Vec<(u64, bool)> = Vec::new();
        let mut other: [Vec<(u64, bool)>; 2] = Default::default();
        for i in 0..30u64 {
            st.canvases(&canvases, S + i * 100_000_000);
            while let Ok(m) = rx.try_recv() {
                match m {
                    MuxMsg::Video { pts_ns, key, .. } => main.push((pts_ns, key)),
                    MuxMsg::FormatVideo { k, pts_ns, key, .. } => other[k].push((pts_ns, key)),
                    _ => {}
                }
            }
        }
        assert_eq!(main.len(), 30);
        for o in &other {
            assert_eq!(o, &main, "each format: the same moments, the same keyframes");
        }
        assert_eq!(main.iter().filter(|(_, k)| *k).map(|(p, _)| *p).collect::<Vec<_>>(), [0, 2 * S]);
        assert_eq!(counters[0].frames.load(Ordering::Relaxed), 30);
        // a format that lost a frame starts again from a keyframe of its own (the others go on)
        st.extras[1].broken = true;
        st.canvases(&canvases, S + 30 * 100_000_000);
        let keys: Vec<(bool, Option<usize>)> = std::iter::from_fn(|| rx.try_recv().ok())
            .filter_map(|m| match m {
                MuxMsg::Video { key, .. } => Some((key, None)),
                MuxMsg::FormatVideo { k, key, .. } => Some((key, Some(k))),
                _ => None,
            })
            .collect();
        assert_eq!(keys, [(false, None), (false, Some(0)), (true, Some(1))]);
        // one whose encoder could not open is not drawn, nor sent
        st.extras[0].encoder = None;
        assert!(!st.draws(Format::Vertical) && st.draws(Format::Square));
        st.canvases(&canvases, S + 31 * 100_000_000);
        assert!(std::iter::from_fn(|| rx.try_recv().ok()).all(|m| !matches!(m, MuxMsg::FormatVideo { k: 0, .. })));
        // a pause leaves every format's frame out
        st.pauses.pause(S + 32 * 100_000_000);
        st.canvases(&canvases, S + 33 * 100_000_000);
        assert!(rx.try_recv().is_err());
    }

    /// Each source alone's canvas (after the formats') goes at the main frame's media time with its keyframes, to its own
    /// file's place; it is drawn only while its encoder runs; one is encoded only by NVENC (a recording on the CPU
    /// records none, and says why).
    #[test]
    fn a_source_alone_goes_at_the_main_frames_time_only_while_its_encoder_runs() {
        const S: u64 = 1_000_000_000;
        let (mut st, rx) = tiny_video_state(Arc::new(Pauses::default()), Arc::new(|_| {}));
        let alone = |n: &str| Shows::Alone { iso: crate::scene::IsoSource::whole(Source::Monitor { connector: n.into() }, false), name: n.into() };
        let counters: Vec<Arc<OutputCounters>> = (0..3).map(|_| Arc::default()).collect();
        for (shows, c) in [Shows::Format(Format::Square), alone("DP-1"), alone("DP-2")].into_iter().zip(&counters) {
            let (width, height) = shows.canvas((1920, 1080));
            st.extras.push(ExtraOutput {
                shows,
                width,
                height,
                encoder: Some(tiny(EncoderKind::Nvenc)),
                out: EncodedFrame::default(),
                last_key_pts: None,
                broken: false,
                counters: c.clone(),
            });
        }
        use crate::scene::SceneSink;
        assert_eq!((st.extras[1].width, st.extras[1].height), (1920, 1080), "the scene's size");
        assert!(st.draws(Format::Square) && st.draws_iso(0) && st.draws_iso(1) && !st.draws_iso(2));
        let canvas = |id, (width, height): (u32, u32)| TextureFrame { id, width, height };
        let canvases = [canvas(1, (1920, 1080)), canvas(2, (1080, 1080)), canvas(3, (1920, 1080)), canvas(4, (1920, 1080))];
        let mut main: Vec<(u64, bool)> = Vec::new();
        let mut other: [Vec<(u64, bool)>; 3] = Default::default();
        for i in 0..30u64 {
            st.canvases(&canvases, S + i * 100_000_000);
            while let Ok(m) = rx.try_recv() {
                match m {
                    MuxMsg::Video { pts_ns, key, .. } => main.push((pts_ns, key)),
                    MuxMsg::FormatVideo { k, pts_ns, key, .. } => other[k].push((pts_ns, key)),
                    _ => {}
                }
            }
        }
        assert_eq!(main.len(), 30);
        for o in &other {
            assert_eq!(o, &main, "each file: the same moments, the same keyframes");
        }
        // one whose encoder could not open is not drawn
        st.extras[2].encoder = None;
        assert!(st.draws_iso(0) && !st.draws_iso(1));
        // a recording encoded on the CPU: no source alone is opened, and it says why (its format still is)
        let (mut cpu, _rx) = tiny_video_state(Arc::new(Pauses::default()), Arc::new(|_| {}));
        let c = Arc::new(OutputCounters::default());
        cpu.extras.push(ExtraOutput {
            shows: alone("DP-1"),
            width: 1920,
            height: 1080,
            encoder: None,
            out: EncodedFrame::default(),
            last_key_pts: None,
            broken: false,
            counters: c.clone(),
        });
        assert!(matches!(cpu.open_extras()[..], [None]));
        let why = tr("a source alone is encoded only by the GPU's encoder (NVENC), which this recording does not use");
        assert_eq!(lock(&c.error).clone(), Some(trf("{format} is not recorded: {why}", &[("format", "ISO DP-1".into()), ("why", why.into())])));
    }

    #[test]
    fn another_format_falls_back_to_another_encoder_and_says_so() {
        let cap = |kind, available| cast_encode::Capability {
            kind,
            available,
            hardware: true,
            codecs: vec![VideoCodec::H264],
            device: String::new(),
            reason: None,
        };
        let caps = vec![cap(EncoderKind::Nvenc, true), cap(EncoderKind::Vaapi, true), cap(EncoderKind::Openh264, true)];
        assert_eq!(extra_kinds(EncoderKind::Nvenc, &caps, VideoCodec::H264), [EncoderKind::Nvenc, EncoderKind::Openh264], "never VA-API");
        assert_eq!(extra_kinds(EncoderKind::Openh264, &caps[..1], VideoCodec::Hevc), [EncoderKind::Openh264]);
        // NVENC has no session left: OpenH264 takes it, and what NVENC said is kept
        let kinds = [EncoderKind::Nvenc, EncoderKind::Openh264];
        let got = open_first(&kinds, |k| if k == EncoderKind::Nvenc { Err("NVENCSTATUS 10".to_string()) } else { Ok(k) });
        assert_eq!(got, Ok((EncoderKind::Openh264, vec!["nvenc: NVENCSTATUS 10".to_string()])));
        assert_eq!(open_first(&kinds, |_| Err::<(), _>("no".to_string())), Err(vec!["nvenc: no".to_string(), "openh264: no".to_string()]));
        // the bitrate asked for the main picture, scaled to each format's pixels; automatic stays automatic
        assert_eq!(extra_bitrate(6000, (1920, 1080), (1080, 1920)), 6000);
        assert_eq!(extra_bitrate(6000, (1920, 1080), (1080, 1080)), 3375);
        assert_eq!(extra_bitrate(0, (1920, 1080), (1080, 1080)), 0);
    }

    /// Each other format gets a file of its own next to the recording, with its own picture and the same sound, ended at
    /// the same moment; one whose encoder could not open leaves no file; a file already there refuses the start.
    #[test]
    fn each_format_has_its_own_file_with_the_same_sound() {
        let dir = std::env::temp_dir().join(format!("cast-formats-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let mut o = RecordOptions::new(Source::Monitor { connector: "DP-1".into() }, dir.join("a.mp4"));
        o.formats = vec![Format::Landscape, Format::Vertical, Format::Square];
        let names: Vec<String> = o.format_paths().iter().map(|(_, p)| p.file_name().unwrap().to_string_lossy().to_string()).collect();
        assert_eq!(names, ["a · 9x16.mp4", "a · 1x1.mp4"]);
        let files = open_format_files(&o, false).unwrap();
        let (vertical, square) = (dir.join("a · 9x16.mp4"), dir.join("a · 1x1.mp4"));
        assert!(vertical.exists() && square.exists(), "opened before anything starts");
        let counters: Vec<Arc<OutputCounters>> = vec![Arc::default(), Arc::default()];
        let main = dir.join("a.mp4");
        let file = cast_mux::open_output(&main, false).unwrap();
        let (tx, rx) = mpsc::sync_channel::<MuxMsg>(1024);
        let (rv, _) = mpsc::sync_channel(1);
        let (ra, _) = mpsc::sync_channel(1);
        let open: Opener = Box::new(move |config| Writer::from_file(file, config));
        let audio = vec![cast_mux::AudioTrack { channels: 2, pre_skip: 312, input_sample_rate: 48_000, name: "Microphone".into() }];
        let formats = files.into_iter().zip(counters.iter().cloned()).collect();
        let mux = std::thread::spawn(move || {
            mux_thread(
                open,
                audio,
                rx,
                rv,
                ra,
                Arc::new(Counters::default()),
                Arc::new(Mutex::new(None)),
                Arc::new(|_| {}),
                MuxExtras { formats, ..MuxExtras::default() },
            )
        });
        let tall = VideoTrack { width: 1080, height: 1920, ..track() };
        // the square one's encoder could not open: its file goes at the start
        tx.send(MuxMsg::Formats(vec![Some(tall), None])).unwrap();
        tx.send(MuxMsg::Start(track())).unwrap();
        for i in 0..150u64 {
            tx.send(MuxMsg::Audio { track: 0, data: vec![0xfc, 0xff, 0xfe], pts_ns: i * 20_000_000 }).unwrap();
            if i % 2 == 0 {
                tx.send(video(i * 20, i % 100 == 0)).unwrap();
                let key = i % 100 == 0;
                tx.send(MuxMsg::FormatVideo { k: 0, data: vec![if key { 0x65 } else { 0x41 }; 64], pts_ns: i * 20_000_000, key }).unwrap();
            }
        }
        tx.send(MuxMsg::EndAt(3_000_000_000)).unwrap();
        tx.send(MuxMsg::Finish).unwrap();
        mux.join().unwrap().unwrap();
        assert!(!square.exists(), "no encoder, no file");
        let (a, b) = (cast_mux::inspect::inspect_file(&main).unwrap(), cast_mux::inspect::inspect_file(&vertical).unwrap());
        assert_eq!(a.video().unwrap().samples, 75);
        assert_eq!(b.video().unwrap().samples, 75, "the 9:16 file has its own frames");
        assert_eq!(b.audio().next().unwrap().samples, 150, "and the same sound");
        assert_eq!(a.duration_s(), b.duration_s(), "ended at the same moment");
        // a file already at a format's name (not a replacement): the start is refused, naming it, and nothing is left
        std::fs::remove_file(&main).unwrap();
        let e = open_format_files(&o, false).map(|_| ()).unwrap_err();
        assert_eq!(e.message, trf("The file {name} already exists", &[("name", "a · 9x16.mp4".into())]));
        assert!(!square.exists(), "what was opened for it went");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// With ISO on, every video source of the scenes a recording may show (a screen, an area, a window, a camera, a
    /// media file; not a picture) is recorded alone in a file of its own, each once whatever the layers and scenes that
    /// show it, named for what it is (each name once, a name a file can have); a window that a layer shows only with the
    /// focus is shown alone only then too. More than [`max_video_iso`]: none, and why. Without ISO, or one source
    /// recorded alone (the recording is it): none.
    #[test]
    fn each_video_source_of_a_scene_is_recorded_alone_once_by_its_name() {
        use crate::scene::{IsoSource, Layer, Scene};
        let r = Rect { x: 0, y: 0, width: 640, height: 360 };
        let screen = Source::Monitor { connector: "DP-1".into() };
        let window = Source::Window { id: 7 };
        let camera = Source::Camera { node: "v4l2_input.pci-0000_00_14.0-usb-0_1_1.0".into() };
        let picture = Layer::plain(Source::Image { path: "/x/logo.kci".into() }, r);
        let layers = vec![Layer::plain(screen.clone(), r), picture.clone(), Layer { only_focused: true, ..Layer::plain(window.clone(), r) }];
        let other = Scene { width: 1920, height: 1080, layers: vec![Layer::plain(screen.clone(), r), Layer::plain(camera.clone(), r), picture] };
        let mut o = RecordOptions::new(screen.clone(), "/v/aula.mp4".into());
        o.scene = Some(Scene { width: 1920, height: 1080, layers });
        o.collection = vec![other.clone()];
        o.approved_windows = vec![(7, "org.gnome/Calc".into())];
        // (three alone at 30 frames a second: see max_video_iso)
        o.fps = 30;
        assert_eq!(o.video_isos(), (Vec::new(), None), "ISO off: none");
        o.iso_audio = true;
        let named = |k: &str, v: &str| trf(k, &[("name", v.to_string())]);
        let alone = |source: &Source, only_focused| IsoSource::whole(source.clone(), only_focused);
        let expect = |list: Vec<(IsoSource, String)>| -> Vec<(IsoSource, String, PathBuf)> {
            list.into_iter().map(|(i, n)| (i, n.clone(), PathBuf::from(format!("/v/aula · ISO {n}.mp4")))).collect()
        };
        assert_eq!(
            o.video_isos(),
            (
                expect(vec![
                    (alone(&screen, false), named("screen {name}", "DP-1")),
                    (alone(&window, true), named("window {name}", "org.gnome_Calc")),
                    (alone(&camera, false), trf("camera {n}", &[("n", "1".into())])),
                ]),
                None
            ),
            "each once, in the order they are shown; the picture is no video source"
        );
        // an area, and two media files of one name in two folders
        let area = Source::Area { connector: "DP-1".into(), x: 10, y: 20, width: 800, height: 600 };
        let media = |p: &str| Source::Media { path: p.into(), looped: false };
        let (m1, m2) = (media("/m/a/intro.mp4"), media("/m/b/intro.mp4"));
        let mut a = RecordOptions::new(screen.clone(), "/v/aula.mp4".into());
        a.iso_audio = true;
        a.fps = 30;
        a.scene = Some(Scene { width: 1920, height: 1080, layers: [&area, &m1, &m2].map(|s| Layer::plain(s.clone(), r)).to_vec() });
        let area_name = trf("area {w}×{h} of {name}", &[("w", "800".into()), ("h", "600".into()), ("name", "DP-1".into())]);
        let intro = named("media {name}", "intro");
        assert_eq!(
            a.video_isos(),
            (expect(vec![(alone(&area, false), area_name), (alone(&m1, false), intro.clone()), (alone(&m2, false), format!("{intro} 2"))]), None)
        );
        // too many for the size, rate and formats: none of them, and why
        a.fps = 60;
        let at_60 = a.video_isos();
        assert_eq!(
            at_60.1,
            Some(trf(
                "The scenes have {n} video sources: at this size, rate and formats at most {max} are recorded each in a file of its own without losing frames of the recording, so none is (the sound's ISO files are)",
                &[("n", "3".into()), ("max", "2".into())]
            ))
        );
        assert!(at_60.0.is_empty());
        a.formats = vec![Format::Landscape, Format::Vertical, Format::Square];
        a.fps = 30;
        a.scene.as_mut().unwrap().width = 3840;
        a.scene.as_mut().unwrap().height = 2160;
        assert_eq!(
            a.video_isos(),
            (Vec::new(), Some(tr("At this size, rate and formats the GPU's encoder has no room for a source alone without losing frames of the recording: none is recorded in a file of its own (the sound's ISO files are)").to_string()))
        );
        a.formats = vec![Format::Landscape];
        a.scene.as_mut().unwrap().width = 1920;
        a.scene.as_mut().unwrap().height = 1080;
        a.fps = 60;
        a.collection = vec![other];
        assert_eq!(
            a.video_isos(),
            (
                Vec::new(),
                Some(trf(
                    "The scenes have {n} video sources: at this size, rate and formats at most {max} are recorded each in a file of its own without losing frames of the recording, so none is (the sound's ISO files are)",
                    &[("n", "5".into()), ("max", "2".into())]
                ))
            )
        );
        // drawn as its layers let it show (what all of them show, the most blurred); one no single cut could hide what
        // each of its layers hides for is not recorded alone, and why (the others are)
        let crop = |x| Some(Rect { x, y: 0, width: 100, height: 100 });
        let blur = |strength| Some(crate::scene::BackgroundBlur { on: true, strength });
        let mut c = RecordOptions::new(screen.clone(), "/v/aula.mp4".into());
        c.iso_audio = true;
        let layers = vec![
            Layer { crop: crop(0), ..Layer::plain(screen.clone(), r) },
            Layer { crop: crop(500), ..Layer::plain(screen.clone(), r) },
            Layer { background_blur: blur(0.3), ..Layer::plain(camera.clone(), r) },
            Layer { crop: crop(40), background_blur: blur(0.8), ..Layer::plain(camera.clone(), r) },
        ];
        c.scene = Some(Scene { width: 1920, height: 1080, layers });
        let (files, why) = c.video_isos();
        assert_eq!(files.len(), 1, "the screen is not");
        let cam = &files[0].0;
        assert_eq!((cam.blur, cam.shown(1280, 720)), (Some(0.8), Some(Rect { x: 40, y: 0, width: 100, height: 100 })));
        let refused = trf(
            "{source} is not recorded alone: {why}",
            &[("source", named("screen {name}", "DP-1")), ("why", tr("no part of it is shown by every layer that shows it").into())],
        );
        assert_eq!(why, Some(refused));
        // one source recorded alone: the recording is it
        let mut single = RecordOptions::new(screen, "/v/aula.mp4".into());
        single.iso_audio = true;
        assert_eq!(single.video_isos(), (Vec::new(), None));
    }

    /// How many sources alone a recording takes, as measured (see [`max_video_iso`]): two at 1080p60 (one with 9:16
    /// and 1:1 too), three at 30 fps, fewer on bigger canvases, none where the recording alone takes what four 1080p60
    /// encodes do; never more than [`MAX_VIDEO_ISO`].
    #[test]
    fn the_sources_alone_are_as_many_as_the_encoders_keep_up_with() {
        let hd = (1920, 1080);
        assert_eq!([0, 1, 2].map(|extra| max_video_iso(60, hd, extra)), [2, 2, 1]);
        assert_eq!([0, 1, 2].map(|extra| max_video_iso(30, hd, extra)), [3, 3, 3]);
        assert_eq!(max_video_iso(50, hd, 0), 2);
        assert_eq!((max_video_iso(60, (2560, 1440), 0), max_video_iso(60, (2560, 1440), 1)), (1, 0));
        assert_eq!((max_video_iso(60, (3840, 2160), 0), max_video_iso(30, (3840, 2160), 0)), (0, 1));
        assert_eq!((max_video_iso(60, (1280, 720), 2), max_video_iso(24, (1280, 720), 2)), (2, 3));
        assert_eq!(max_video_iso(240, hd, 0), 0);
        assert_eq!(max_video_iso(0, (0, 0), 0), MAX_VIDEO_ISO, "never more than the most");
    }

    /// With ISO on, each source alone gets a file of its own next to the recording, opened with the other formats'
    /// before anything starts: its picture only (its sound is in the sound's ISO files), from the recording's first
    /// frame on its clock and ending with it, frame for frame; one whose encoder could not open leaves no file.
    #[test]
    fn each_source_alone_has_a_file_of_its_picture_on_the_recordings_clock() {
        use crate::scene::{Layer, Scene};
        let dir = std::env::temp_dir().join(format!("cast-alone-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let r = Rect { x: 0, y: 0, width: 640, height: 360 };
        let (screen, camera, other) =
            (Source::Monitor { connector: "DP-1".into() }, Source::Camera { node: "c".into() }, Source::Monitor { connector: "HDMI-1".into() });
        let mut o = RecordOptions::new(screen.clone(), dir.join("a.mp4"));
        o.formats = vec![Format::Landscape, Format::Vertical];
        o.iso_audio = true;
        // (three alone and a 9:16 file: at 30 frames a second, see max_video_iso)
        o.fps = 30;
        o.scene = Some(Scene { width: 1920, height: 1080, layers: [&screen, &camera, &other].map(|s| Layer::plain(s.clone(), r)).to_vec() });
        let files = open_format_files(&o, false).unwrap();
        let names: Vec<String> = files.iter().map(|f| f.path.file_name().unwrap().to_string_lossy().to_string()).collect();
        let iso = |n: String| format!("a · ISO {n}.mp4");
        let (tela, camera_1, hdmi) = (
            trf("screen {name}", &[("name", "DP-1".into())]),
            trf("camera {n}", &[("n", "1".into())]),
            trf("screen {name}", &[("name", "HDMI-1".into())]),
        );
        assert_eq!(names, ["a · 9x16.mp4".to_string(), iso(tela.clone()), iso(camera_1.clone()), iso(hdmi.clone())]);
        assert!(files.iter().all(|f| f.path.exists()), "opened before anything starts");
        let counters: Vec<Arc<OutputCounters>> = files.iter().map(|_| Arc::default()).collect();
        let main = dir.join("a.mp4");
        let file = cast_mux::open_output(&main, false).unwrap();
        let (tx, rx) = mpsc::sync_channel::<MuxMsg>(4096);
        let (rv, _) = mpsc::sync_channel(1);
        let (ra, _) = mpsc::sync_channel(1);
        let open: Opener = Box::new(move |config| Writer::from_file(file, config));
        let audio = vec![cast_mux::AudioTrack { channels: 2, pre_skip: 312, input_sample_rate: 48_000, name: "Microphone".into() }];
        let formats = files.into_iter().zip(counters.iter().cloned()).collect();
        let mux = std::thread::spawn(move || {
            mux_thread(
                open,
                audio,
                rx,
                rv,
                ra,
                Arc::new(Counters::default()),
                Arc::new(Mutex::new(None)),
                Arc::new(|_| {}),
                MuxExtras { formats, ..MuxExtras::default() },
            )
        });
        let tall = VideoTrack { width: 1080, height: 1920, ..track() };
        // the third source's encoder could not open (NVENC had no session left): its file goes at the start
        tx.send(MuxMsg::Formats(vec![Some(tall), Some(track()), Some(track()), None])).unwrap();
        tx.send(MuxMsg::Start(track())).unwrap();
        // the first canvas 60 ms after the start (the sound from 0), then one every 40 ms
        for i in 0..150u64 {
            tx.send(MuxMsg::Audio { track: 0, data: vec![0xfc, 0xff, 0xfe], pts_ns: i * 20_000_000 }).unwrap();
            if i >= 3 && i % 2 == 1 {
                let key = (i - 3) % 100 == 0;
                tx.send(video(i * 20, key)).unwrap();
                for k in 0..3 {
                    tx.send(MuxMsg::FormatVideo { k, data: vec![if key { 0x65 } else { 0x41 }; 64], pts_ns: i * 20_000_000, key }).unwrap();
                }
            }
        }
        tx.send(MuxMsg::EndAt(3_000_000_000)).unwrap();
        tx.send(MuxMsg::Finish).unwrap();
        mux.join().unwrap().unwrap();
        assert!(!dir.join(iso(hdmi)).exists(), "no encoder, no file");
        let main_info = cast_mux::inspect::inspect_file(&main).unwrap();
        let v = main_info.video().unwrap();
        for n in [tela, camera_1] {
            let i = cast_mux::inspect::inspect_file(&dir.join(iso(n.clone()))).unwrap();
            let w = i.video().unwrap();
            assert!(i.is_ours() && i.audio().next().is_none(), "{n}: its picture only");
            assert_eq!(w.samples, v.samples, "{n}: frame for frame");
            assert_eq!((w.start_s(), w.end_s()), (v.start_s(), v.end_s()), "{n}: the recording's clock, from its first frame to its end");
            assert_eq!(i.duration_s(), main_info.duration_s(), "{n}: ended with it");
        }
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// A clip has sound over its whole span (round 36: with the sound no longer put in the replay buffer once the
    /// video was known, a clip kept only the sound from before the first picture: a silent clip, and no test said so).
    /// Sound before the picture, then 10 s of both; the buffer's copy holds sound from its first picture to its last.
    #[test]
    fn a_clip_has_sound_over_its_whole_span() {
        let (tx, rx) = mpsc::sync_channel::<MuxMsg>(1024);
        let (rv, _) = mpsc::sync_channel(1);
        let (ra, _) = mpsc::sync_channel(1);
        let open: Opener = Box::new(|config| {
            // SAFETY: memfd_create with a static NUL-terminated name; the fd is owned by the File made from it.
            let fd = unsafe { libc::memfd_create(c"cast-clip-sound".as_ptr(), 0) };
            assert!(fd >= 0);
            // SAFETY: fd is a fresh valid descriptor nothing else owns.
            Writer::from_file(unsafe { std::fs::File::from_raw_fd(fd) }, config)
        });
        let audio = vec![cast_mux::AudioTrack { channels: 2, pre_skip: 312, input_sample_rate: 48_000, name: "Microphone".into() }];
        let replay = Replay::shared(crate::replay::Ring::new(30, 64 << 20));
        let r2 = replay.clone();
        let mux = std::thread::spawn(move || {
            mux_thread(
                open,
                audio,
                rx,
                rv,
                ra,
                Arc::new(Counters::default()),
                Arc::new(Mutex::new(None)),
                Arc::new(|_| {}),
                MuxExtras { replay: Some(r2), ..MuxExtras::default() },
            )
        });
        // sound before the first picture (kept aside until the video is known), then both for 10 s
        for i in 0..5u64 {
            tx.send(MuxMsg::Audio { track: 0, data: vec![0xfc, 0xff, 0xfe], pts_ns: i * 20_000_000 }).unwrap();
        }
        tx.send(MuxMsg::Start(track())).unwrap();
        for i in 5..500u64 {
            tx.send(MuxMsg::Audio { track: 0, data: vec![0xfc, 0xff, 0xfe], pts_ns: i * 20_000_000 }).unwrap();
            if i % 3 == 0 {
                // a picture every 60 ms, a keyframe every 2 s
                tx.send(video(i * 20, i % 99 == 0)).unwrap();
            }
        }
        tx.send(MuxMsg::Finish).unwrap();
        assert!(mux.join().unwrap().is_ok());
        let samples = lock(&replay).ring.snapshot();
        let video: Vec<u64> =
            samples.iter().filter_map(|s| if let crate::replay::Sample::Video { pts_ns, .. } = s { Some(*pts_ns) } else { None }).collect();
        let sound: Vec<u64> =
            samples.iter().filter_map(|s| if let crate::replay::Sample::Audio { pts_ns, .. } = s { Some(*pts_ns) } else { None }).collect();
        let (first, last) = (*video.first().expect("pictures"), *video.last().unwrap());
        assert!(last - first > 5_000_000_000, "seconds of pictures: {first}..{last}");
        let covered = sound.iter().filter(|p| (first..=last).contains(*p)).count() as u64 * 20_000_000;
        assert!(covered * 10 >= (last - first) * 9, "sound over {covered} ns of the {} ns of pictures", last - first);
        assert!(sound.last().is_some_and(|p| *p + 100_000_000 >= last), "sound up to the last picture");
    }

    /// A recording's writers (the file and its ISO files) are told when it stops: from then on, held in a sync by their
    /// disk while the file is finished, they count in that disk's limit (round 34: a stuck disk could pile up stopped
    /// recordings without end). Before, while it records, they do not.
    #[test]
    fn a_stopped_recordings_writers_count_in_their_disks_limit() {
        let dir = cast_core::testing::path("cast-released");
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let (main, iso) = (dir.join("a.mp4"), dir.join("a · ISO microphone.mp4"));
        let (tx, rx) = mpsc::sync_channel::<MuxMsg>(512);
        let (rv, _) = mpsc::sync_channel(1);
        let (ra, _) = mpsc::sync_channel(1);
        // the disk does not finish anything: each writer's syncs held, and a watch on each one's publisher (its own
        // state: the disk's count is the process's, and other tests write on that disk too)
        type Held = Arc<Mutex<Vec<(Arc<AtomicBool>, cast_mux::PublisherWatch)>>>;
        let held: Held = Arc::default();
        let hold = |held: &Held, w: &Writer| {
            w.stuck_disk().store(true, Ordering::SeqCst);
            held.lock().unwrap().push((w.stuck_disk(), w.publisher_watch().unwrap()));
        };
        let (m2, h2, h3) = (main.clone(), held.clone(), held.clone());
        let open: Opener = Box::new(move |config| {
            let w = Writer::create(&m2, config, false)?;
            hold(&h2, &w);
            Ok(w)
        });
        let audio = vec![cast_mux::AudioTrack { channels: 2, pre_skip: 312, input_sample_rate: 48_000, name: "Microphone".into() }];
        let released = Arc::new(AtomicBool::new(false));
        let extras = MuxExtras {
            iso_paths: vec![iso.clone()],
            released: Some(released.clone()),
            on_iso: Some(Arc::new(move |w: &Writer| hold(&h3, w))),
            ..MuxExtras::default()
        };
        let mux =
            std::thread::spawn(move || mux_thread(open, audio, rx, rv, ra, Arc::default(), Arc::new(Mutex::new(None)), Arc::new(|_| {}), extras));
        tx.send(MuxMsg::Start(track())).unwrap();
        for i in 0..160u64 {
            tx.send(MuxMsg::Audio { track: 0, data: vec![0xfc, 0xff, 0xfe], pts_ns: i * 20_000_000 }).unwrap();
            if i % 2 == 0 {
                tx.send(video(i * 20, i % 100 == 0)).unwrap();
            }
        }
        let end = Instant::now() + Duration::from_secs(10);
        while held.lock().unwrap().len() < 2 && Instant::now() < end {
            std::thread::sleep(Duration::from_millis(5));
        }
        std::thread::sleep(Duration::from_millis(200));
        assert_eq!(held.lock().unwrap().len(), 2, "the file and its ISO file");
        let waiting = || held.lock().unwrap().iter().map(|(_, w)| w.waits()).collect::<Vec<_>>();
        assert_eq!(waiting(), [false, false], "a recording that goes on does not count");
        // the recording's end (as `Recorder::stop` does it), on a thread: it waits for the stuck disk
        let r2 = released.clone();
        let ending = std::thread::spawn(move || finish_at(&tx, 3_200_000_000, Some(mux), &r2));
        let end = Instant::now() + Duration::from_secs(10);
        while waiting() != [true, true] && Instant::now() < end {
            std::thread::sleep(Duration::from_millis(5));
        }
        assert_eq!(waiting(), [true, true], "the file and its ISO file, told it stopped, count while their disk holds them");
        for (stuck, _) in held.lock().unwrap().iter() {
            stuck.store(false, Ordering::SeqCst);
        }
        assert!(ending.join().unwrap().is_ok());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// Sound that comes before the encoder opens (a slow encoder, a pause at the start) reaches the ISO file as it reaches
    /// the main one: the ISO file starts with the main file's sound, at the same time (round 34: it started half a
    /// second later once).
    #[test]
    fn early_sound_reaches_the_iso_file_too() {
        let dir = cast_core::testing::path("cast-iso-early");
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let (main, iso) = (dir.join("a.mp4"), dir.join("a · ISO microphone.mp4"));
        let (tx, rx) = mpsc::sync_channel::<MuxMsg>(512);
        let (rv, _) = mpsc::sync_channel(1);
        let (ra, _) = mpsc::sync_channel(1);
        let m2 = main.clone();
        let open: Opener = Box::new(move |config| Writer::create(&m2, config, false));
        let audio = vec![cast_mux::AudioTrack { channels: 2, pre_skip: 312, input_sample_rate: 48_000, name: "Microphone".into() }];
        let counters = Arc::new(Counters::default());
        let c2 = counters.clone();
        let paths = vec![iso.clone()];
        let mux = std::thread::spawn(move || {
            mux_thread(
                open,
                audio,
                rx,
                rv,
                ra,
                c2,
                Arc::new(Mutex::new(None)),
                Arc::new(|_| {}),
                MuxExtras { iso_paths: paths, ..MuxExtras::default() },
            )
        });
        // half a second of sound before the encoder opens
        for i in 0..25u64 {
            tx.send(MuxMsg::Audio { track: 0, data: vec![0xfc, 0xff, 0xfe, i as u8], pts_ns: i * 20_000_000 }).unwrap();
        }
        tx.send(MuxMsg::Start(track())).unwrap();
        for i in 25..150u64 {
            tx.send(MuxMsg::Audio { track: 0, data: vec![0xfc, 0xff, 0xfe, i as u8], pts_ns: i * 20_000_000 }).unwrap();
            if i % 2 == 0 {
                tx.send(video(i * 20, i == 26)).unwrap();
            }
        }
        tx.send(MuxMsg::Finish).unwrap();
        assert!(mux.join().unwrap().is_ok());
        let (m, i) = (cast_mux::inspect::inspect_file(&main).unwrap(), cast_mux::inspect::inspect_file(&iso).unwrap());
        let (ms, is) = (m.audio().next().unwrap().clone(), i.audio().next().unwrap().clone());
        assert_eq!(is.samples, 150, "every packet of the sound in the ISO file, the early ones too");
        assert_eq!(is.samples, ms.samples, "as many as in the main file");
        assert_eq!(is.first_ticks, Some(0), "from the recording's start");
        assert_eq!(is.end_ticks, ms.end_ticks, "ending where the main file's sound ends");
        assert!(counters.iso_error.lock().unwrap().is_none());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// The writer with a replacement: the old recording, the file opened beside it, and the writer's thread.
    /// (old recording's path, its bytes, the replacement's path, the writer's queue, the writer's thread)
    type ReplacingRig = (PathBuf, Vec<u8>, PathBuf, SyncSender<MuxMsg>, JoinHandle<Result<Summary, String>>);

    fn replacing_rig(name: &str) -> ReplacingRig {
        let dir = cast_core::testing::path(&format!("cast-replace-{name}"));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("a.mp4");
        let old = [&[0u8, 0, 0, 16][..], b"ftypisom", &[0, 0, 0, 0], b"old recording"].concat();
        std::fs::write(&path, &old).unwrap();
        let (file, tmp) = cast_mux::open_replacement(&path).unwrap();
        let (tx, rx) = mpsc::sync_channel::<MuxMsg>(64);
        let (rv, _) = mpsc::sync_channel(1);
        let (ra, _) = mpsc::sync_channel(1);
        let open: Opener = Box::new(move |config| Writer::from_file(file, config));
        let swap = Some((tmp.clone(), path.clone()));
        let mux = std::thread::spawn(move || {
            mux_thread(
                open,
                vec![],
                rx,
                rv,
                ra,
                Arc::new(Counters::default()),
                Arc::new(Mutex::new(None)),
                Arc::new(|_| {}),
                MuxExtras { swap, ..MuxExtras::default() },
            )
        });
        (path, old, tmp, tx, mux)
    }

    /// The new recording takes the old one's place once its first fragment is on disk (one rename); frames still in
    /// the writer's buffer do not replace anything (a crash then would lose the old recording with nothing in place).
    #[test]
    fn a_replacement_takes_the_old_recordings_place_at_its_first_fragment() {
        let (path, old, tmp, tx, mux) = replacing_rig("ok");
        tx.send(MuxMsg::Start(track())).unwrap();
        for i in 0..10 {
            tx.send(video(i * 100, i % 5 == 0)).unwrap();
        }
        // 1 s of frames: no fragment yet (they are cut on the keyframe after 2 s)
        std::thread::sleep(Duration::from_millis(150));
        assert_eq!(std::fs::read(&path).unwrap(), old, "untouched while nothing of the new one is on disk");
        assert!(tmp.exists());
        // the keyframe at 2,5 s closes the first fragment: now the new one is in place
        for i in 10..30 {
            tx.send(video(i * 100, i % 5 == 0)).unwrap();
        }
        // (under a loaded disk the first fragment's syncs can take a while: see soon)
        let in_place = soon(|| !tmp.exists());
        assert!(in_place, "in place once the first fragment is on disk");
        tx.send(MuxMsg::Finish).unwrap();
        assert!(mux.join().unwrap().is_ok());
        let i = cast_mux::inspect::inspect_file(&path).unwrap();
        assert_eq!(i.video().unwrap().samples, 30, "the new recording is in place");
        assert!(!tmp.exists());
        let _ = std::fs::remove_dir_all(path.parent().unwrap());
    }

    /// A short recording that ends before its first fragment is finished first, then takes the old one's place.
    #[test]
    fn a_short_replacement_is_finished_then_put_in_place() {
        let (path, _old, tmp, tx, mux) = replacing_rig("short");
        tx.send(MuxMsg::Start(track())).unwrap();
        for i in 0..5 {
            tx.send(video(i * 100, i == 0)).unwrap();
        }
        tx.send(MuxMsg::Finish).unwrap();
        assert!(mux.join().unwrap().is_ok());
        assert_eq!(cast_mux::inspect::inspect_file(&path).unwrap().video().unwrap().samples, 5);
        assert!(!tmp.exists());
        let _ = std::fs::remove_dir_all(path.parent().unwrap());
    }

    /// The ISO files of a replaced recording are replaced with it; an ISO file this recording created is removed if
    /// no frame ever came.
    #[test]
    fn iso_files_follow_the_recording() {
        let dir = cast_core::testing::path("cast-replace-iso");
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let run = |name: &str, old_iso: bool, frames: u64| -> (PathBuf, PathBuf) {
            let path = dir.join(format!("{name}.mp4"));
            let iso = dir.join(format!("{name} · ISO microphone.mp4"));
            let old = [&[0u8, 0, 0, 16][..], b"ftypisom", &[0, 0, 0, 0], b"old"].concat();
            std::fs::write(&path, &old).unwrap();
            if old_iso {
                std::fs::write(&iso, &old).unwrap();
            }
            let (file, tmp) = cast_mux::open_replacement(&path).unwrap();
            let (tx, rx) = mpsc::sync_channel::<MuxMsg>(256);
            let (rv, _) = mpsc::sync_channel(1);
            let (ra, _) = mpsc::sync_channel(1);
            let open: Opener = Box::new(move |config| Writer::from_file(file, config));
            let audio = vec![cast_mux::AudioTrack { channels: 2, pre_skip: 312, input_sample_rate: 48_000, name: "Microphone".into() }];
            let extras = MuxExtras { swap: Some((tmp, path.clone())), iso_paths: vec![iso.clone()], ..MuxExtras::default() };
            let counters = Arc::new(Counters::default());
            let mux = std::thread::spawn(move || mux_thread(open, audio, rx, rv, ra, counters, Arc::new(Mutex::new(None)), Arc::new(|_| {}), extras));
            tx.send(MuxMsg::Start(track())).unwrap();
            for i in 0..frames {
                tx.send(MuxMsg::Audio { track: 0, data: vec![0xfc, 0xff, 0xfe], pts_ns: i * 20_000_000 }).unwrap();
                tx.send(video(i * 20, i == 0)).unwrap();
            }
            tx.send(MuxMsg::Finish).unwrap();
            let _ = mux.join();
            (path, iso)
        };
        let (_, iso) = run("replaced", true, 50);
        let i = cast_mux::inspect::inspect_file(&iso).unwrap();
        assert_eq!(i.audio().next().map(|a| a.samples), Some(50), "the old ISO file was replaced by this recording's");
        let (path, iso) = run("cancelled", false, 0);
        assert!(!iso.exists(), "an ISO file created by a start with no frame does not stay");
        assert!(std::fs::read(&path).unwrap().ends_with(b"old"));
        let left: Vec<String> =
            std::fs::read_dir(&dir).unwrap().flatten().map(|e| e.file_name().to_string_lossy().to_string()).filter(|n| n.starts_with('.')).collect();
        assert!(left.is_empty(), "no hidden replacement left: {left:?}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// An encoder that loses every frame still leaves the person's sound: a new file with sound and no frame is finished
    /// and kept, and so is its ISO file.
    #[test]
    fn sound_without_frames_is_kept() {
        let dir = scratch("sound-only");
        let path = dir.join("s.mp4");
        let iso = dir.join("s · ISO microphone.mp4");
        let file = cast_mux::open_output(&path, false).unwrap();
        let (tx, rx) = mpsc::sync_channel::<MuxMsg>(256);
        let (rv, _) = mpsc::sync_channel(1);
        let (ra, _) = mpsc::sync_channel(1);
        let open: Opener = Box::new(move |config| Writer::from_file(file, config));
        let audio = vec![cast_mux::AudioTrack { channels: 2, pre_skip: 312, input_sample_rate: 48_000, name: "Microphone".into() }];
        let extras = MuxExtras { iso_paths: vec![iso.clone()], ..MuxExtras::default() };
        let mux = std::thread::spawn(move || {
            mux_thread(open, audio, rx, rv, ra, Arc::new(Counters::default()), Arc::new(Mutex::new(None)), Arc::new(|_| {}), extras)
        });
        tx.send(MuxMsg::Start(track())).unwrap();
        for i in 0..100u64 {
            tx.send(MuxMsg::Audio { track: 0, data: vec![0xfc, 0xff, 0xfe], pts_ns: i * 20_000_000 }).unwrap();
        }
        tx.send(MuxMsg::Finish).unwrap();
        let summary = mux.join().unwrap().expect("the sound is kept");
        assert_eq!(summary.audio_packets, 100);
        assert_eq!(cast_mux::inspect::inspect_file(&path).unwrap().audio().next().map(|a| a.samples), Some(100));
        assert_eq!(cast_mux::inspect::inspect_file(&iso).unwrap().audio().next().map(|a| a.samples), Some(100), "the ISO file stays");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_marker_is_now_or_a_moment_already_recorded() {
        assert_eq!(mark_moment(90.0, None), Ok(90.0));
        assert_eq!(mark_moment(90.0, Some(36.0)), Ok(36.0));
        assert_eq!(mark_moment(90.0, Some(90.0)), Ok(90.0));
        assert!(mark_moment(90.0, Some(91.0)).is_err(), "not in the future");
        assert!(mark_moment(90.0, Some(-1.0)).is_err());
        assert!(mark_moment(90.0, Some(f64::NAN)).is_err());
    }

    /// The Director's undo takes back the one marker it names (time and label), and the file follows.
    #[test]
    fn a_marker_can_be_taken_back() {
        use cast_core::markers::Marker;
        use std::os::unix::fs::MetadataExt;
        let dir = scratch("unmark");
        let path = dir.join("u.mp4");
        std::fs::write(&path, b"x").unwrap();
        let book = MarkerBook::new(path.clone(), Some(std::fs::metadata(&path).unwrap().ino()), true);
        book.add(Marker { at_s: 10.0, label: "Abertura".into() }).unwrap();
        book.add(Marker { at_s: 90.0, label: "Pão".into() }).unwrap();
        assert!(!book.remove(90.0, "Outro").unwrap(), "the label must match");
        assert!(!book.remove(91.0, "Pão").unwrap(), "and the time");
        assert!(book.remove(90.0, "Pão").unwrap());
        assert!(!book.remove(90.0, "Pão").unwrap(), "only once");
        // (written by the book's own thread: its newest list on disk, however slow the disk is now)
        book.flush();
        let left: Vec<String> = cast_core::markers::read(&path).into_iter().map(|m| m.label).collect();
        assert_eq!(left, ["Abertura"], "the file follows");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A replacement's markers wait until it is in place (the old recording keeps its chapters while the new one may
    /// still fail); in place, they are written for it, and one without markers takes the old file's away (the deleted
    /// file's inode can come back).
    /// A marker that cannot be written says why (round 35: nothing tested it), and stays in memory.
    #[test]
    fn a_marker_that_cannot_be_written_says_why() {
        use std::os::unix::fs::{MetadataExt, PermissionsExt};
        let dir = cast_core::testing::path("kalango-cast-marks-ro");
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("a.mp4");
        std::fs::write(&path, b"x").unwrap();
        let book = MarkerBook::new(path.clone(), Some(std::fs::metadata(&path).unwrap().ino()), true);
        // a folder it cannot write in
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o500)).unwrap();
        let r = book.add(cast_core::markers::Marker { at_s: 1.0, label: "um".into() });
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700)).unwrap();
        let e = r.expect_err("a marker that could not be written");
        assert!(e.starts_with(tr("The markers could not be saved")), "{e}");
        assert_eq!(book.list().len(), 1, "kept in memory");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Two marks at once never lose one (round 36: each handed its own copy of the list to the writer, the copies could
    /// arrive in the wrong order, and the older one, written last, lost the newer marker, the end too). The newer mark
    /// saves first, then the older one: the file has both. And many marks from many threads, the disk held now and
    /// then: every one is on disk at the end.
    #[test]
    fn marks_at_once_never_lose_one() {
        use std::os::unix::fs::MetadataExt;
        let dir = cast_core::testing::path("kalango-cast-marks-race");
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("a.mp4");
        std::fs::write(&path, b"x").unwrap();
        let mark = |at: f64, label: &str| cast_core::markers::Marker { at_s: at, label: label.into() };
        let labels = |p: &std::path::Path| cast_core::markers::read(p).into_iter().map(|m| m.label).collect::<Vec<_>>();
        let book = Arc::new(MarkerBook::new(path.clone(), Some(std::fs::metadata(&path).unwrap().ino()), true));
        let older = book.push(mark(1.0, "a")).unwrap().unwrap();
        let newer = book.push(mark(2.0, "b")).unwrap().unwrap();
        book.save(newer).unwrap();
        book.save(older).unwrap();
        book.flush();
        assert_eq!(labels(&path), ["a", "b"]);
        // many at once
        let threads: Vec<_> = (0..8)
            .map(|t| {
                let book = book.clone();
                std::thread::spawn(move || {
                    for k in 0..25 {
                        let g = book.push(mark(3.0 + k as f64, &format!("{t}-{k}"))).unwrap().unwrap();
                        if k % 7 == 3 {
                            book.stuck.store(true, Ordering::SeqCst);
                            std::thread::sleep(Duration::from_millis(3));
                            book.stuck.store(false, Ordering::SeqCst);
                        }
                        book.save(g).unwrap();
                    }
                })
            })
            .collect();
        for t in threads {
            t.join().unwrap();
        }
        book.stuck.store(false, Ordering::SeqCst);
        book.flush();
        let on_disk = labels(&path);
        assert_eq!(on_disk.len(), 2 + 8 * 25, "every marker on disk");
        // the end has the newest list written, by construction: even marks whose saving never ran
        assert!(book.push(mark(500.0, "unsaved-1")).unwrap().is_some());
        assert!(book.push(mark(501.0, "unsaved-2")).unwrap().is_some());
        book.flush();
        let at_end = labels(&path);
        assert_eq!(at_end.len(), 2 + 8 * 25 + 2);
        assert_eq!(at_end[at_end.len() - 2..], ["unsaved-1", "unsaved-2"]);
        // the end waits for the newest list itself, never one before it (round 37: a mutant that waited for the
        // generation before the newest survived): with the disk holding the writer, the end does not end
        assert!(book.push(mark(502.0, "last")).unwrap().is_some());
        book.stuck.store(true, Ordering::SeqCst);
        let b2 = book.clone();
        let ending = std::thread::spawn(move || b2.flush());
        std::thread::sleep(Duration::from_millis(300));
        assert!(!ending.is_finished(), "the end came before the newest list was written");
        book.stuck.store(false, Ordering::SeqCst);
        ending.join().unwrap();
        assert_eq!(labels(&path).last().map(String::as_str), Some("last"), "on disk when the end comes");
        for t in 0..8 {
            for k in 0..25 {
                assert!(on_disk.contains(&format!("{t}-{k}")), "{t}-{k} lost");
            }
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A mark never waits on a disk that does not finish anything (round 34: it held the daemon's lock): it
    /// answers within its wait, kept in memory, listed at once, and on disk once the disk finishes; and only the newest
    /// list is written.
    #[test]
    fn a_mark_never_waits_on_a_stuck_disk() {
        use std::os::unix::fs::MetadataExt;
        let dir = cast_core::testing::path("kalango-cast-marks-stuck");
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("a.mp4");
        std::fs::write(&path, b"x").unwrap();
        let book = MarkerBook::new(path.clone(), Some(std::fs::metadata(&path).unwrap().ino()), true);
        book.add(cast_core::markers::Marker { at_s: 0.5, label: "one".into() }).unwrap();
        // (a disk that finishes: written, usually before the answer; under load it may take longer than the wait)
        book.flush();
        assert_eq!(cast_core::markers::read(&path).len(), 1, "a disk that finishes: written");
        book.stuck.store(true, Ordering::SeqCst);
        for (k, label) in ["two", "three"].into_iter().enumerate() {
            let t0 = Instant::now();
            book.add(cast_core::markers::Marker { at_s: 1.0 + k as f64, label: label.into() }).unwrap();
            // (its wait, and room for a loaded machine: never the disk's)
            assert!(t0.elapsed() < MARK_WAIT + Duration::from_secs(2), "the mark waited {:?}", t0.elapsed());
        }
        let t0 = Instant::now();
        assert_eq!(book.list().len(), 3, "listed at once");
        assert!(t0.elapsed() < Duration::from_secs(1), "the list waited {:?}", t0.elapsed());
        assert_eq!(cast_core::markers::read(&path).len(), 1, "not on disk yet");
        book.stuck.store(false, Ordering::SeqCst);
        book.flush();
        let on_disk: Vec<String> = cast_core::markers::read(&path).into_iter().map(|m| m.label).collect();
        assert_eq!(on_disk, ["one", "two", "three"]);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn markers_follow_the_replacement() {
        use std::os::unix::fs::MetadataExt;
        for with_marker in [true, false] {
            let dir = scratch(&format!("replace-markers-{with_marker}"));
            let path = dir.join("a.mp4");
            std::fs::write(&path, [&[0u8, 0, 0, 16][..], b"ftypisom", &[0, 0, 0, 0], b"old"].concat()).unwrap();
            let old = vec![cast_core::markers::Marker { at_s: 1.0, label: "old chapter".into() }];
            cast_core::markers::write(&path, std::fs::metadata(&path).unwrap().ino(), &old).unwrap();
            let (file, tmp) = cast_mux::open_replacement(&path).unwrap();
            let book = Arc::new(MarkerBook::new(path.clone(), Some(file.metadata().unwrap().ino()), false));
            let (tx, rx) = mpsc::sync_channel::<MuxMsg>(64);
            let (rv, _) = mpsc::sync_channel(1);
            let (ra, _) = mpsc::sync_channel(1);
            let open: Opener = Box::new(move |config| Writer::from_file(file, config));
            let extras = MuxExtras { swap: Some((tmp.clone(), path.clone())), markers: Some(book.clone()), ..MuxExtras::default() };
            let mux = std::thread::spawn(move || {
                mux_thread(open, vec![], rx, rv, ra, Arc::new(Counters::default()), Arc::new(Mutex::new(None)), Arc::new(|_| {}), extras)
            });
            tx.send(MuxMsg::Start(track())).unwrap();
            if with_marker {
                book.add(cast_core::markers::Marker { at_s: 0.5, label: "new chapter".into() }).unwrap();
            }
            assert_eq!(cast_core::markers::read(&path), old, "the old recording keeps its chapters while the new one is not in place");
            for i in 0..30 {
                tx.send(video(i * 100, i % 5 == 0)).unwrap();
            }
            tx.send(MuxMsg::Finish).unwrap();
            assert!(mux.join().unwrap().is_ok());
            assert!(!tmp.exists());
            let now: Vec<String> = cast_core::markers::read(&path).into_iter().map(|m| m.label).collect();
            if with_marker {
                assert_eq!(now, ["new chapter"]);
            } else {
                assert!(now.is_empty());
                assert!(!cast_core::markers::sidecar(&path).exists(), "the old file's markers went with it");
            }
            let _ = std::fs::remove_dir_all(&dir);
        }
    }

    /// A replacement whose writer fails before its first fragment (a full disk): the old recording stays and nothing
    /// hidden is left beside it.
    #[test]
    fn a_failed_replacement_leaves_nothing_hidden() {
        let dir = scratch("replace-fails");
        let path = dir.join("a.mp4");
        let old = [&[0u8, 0, 0, 16][..], b"ftypisom", &[0, 0, 0, 0], b"old"].concat();
        std::fs::write(&path, &old).unwrap();
        let (file, tmp) = cast_mux::open_replacement(&path).unwrap();
        let (tx, rx) = mpsc::sync_channel::<MuxMsg>(64);
        let (rv, _) = mpsc::sync_channel(1);
        let (ra, _) = mpsc::sync_channel(1);
        let open: Opener = Box::new(move |config| Writer::from_file(file, config));
        let extras = MuxExtras { swap: Some((tmp.clone(), path.clone())), fail_after_frames: Some(3), ..MuxExtras::default() };
        let mux = std::thread::spawn(move || {
            mux_thread(open, vec![], rx, rv, ra, Arc::new(Counters::default()), Arc::new(Mutex::new(None)), Arc::new(|_| {}), extras)
        });
        tx.send(MuxMsg::Start(track())).unwrap();
        for i in 0..10 {
            tx.send(video(i * 100, i == 0)).unwrap();
        }
        tx.send(MuxMsg::Finish).unwrap();
        assert!(mux.join().unwrap().is_err());
        assert_eq!(std::fs::read(&path).unwrap(), old, "the old recording stays");
        assert!(!tmp.exists(), "the hidden replacement does not stay behind");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The writer with a replacement and its ISO file (old main and ISO kept to compare).
    /// (old main path, its bytes, old ISO path, its bytes, the replacement's path, the writer's queue, its thread)
    type IsoRig = (PathBuf, Vec<u8>, PathBuf, Vec<u8>, PathBuf, SyncSender<MuxMsg>, JoinHandle<Result<Summary, String>>);

    fn iso_rig(name: &str, markers: Option<Arc<MarkerBook>>, fail_after_frames: Option<u32>) -> IsoRig {
        iso_rig_with(name, markers, fail_after_frames, None)
    }

    fn iso_rig_with(name: &str, markers: Option<Arc<MarkerBook>>, fail_after_frames: Option<u32>, fail_after_packets: Option<u32>) -> IsoRig {
        iso_rig_full(name, markers, fail_after_frames, fail_after_packets).0
    }

    fn iso_rig_full(
        name: &str,
        markers: Option<Arc<MarkerBook>>,
        fail_after_frames: Option<u32>,
        fail_after_packets: Option<u32>,
    ) -> (IsoRig, Arc<Counters>, Arc<Mutex<Option<String>>>) {
        let dir = cast_core::testing::path(&format!("kalango-cast-recorder-{name}"));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("a.mp4");
        let iso = dir.join("a · ISO microphone.mp4");
        let old = [&[0u8, 0, 0, 16][..], b"ftypisom", &[0, 0, 0, 0], b"old"].concat();
        let old_iso = [&[0u8, 0, 0, 16][..], b"ftypisom", &[0, 0, 0, 0], b"old iso"].concat();
        std::fs::write(&path, &old).unwrap();
        std::fs::write(&iso, &old_iso).unwrap();
        let (file, tmp) = cast_mux::open_replacement(&path).unwrap();
        let (tx, rx) = mpsc::sync_channel::<MuxMsg>(512);
        let (rv, _) = mpsc::sync_channel(1);
        let (ra, _) = mpsc::sync_channel(1);
        let open: Opener = Box::new(move |config| Writer::from_file(file, config));
        let audio = vec![cast_mux::AudioTrack { channels: 2, pre_skip: 312, input_sample_rate: 48_000, name: "Microphone".into() }];
        let extras = MuxExtras {
            swap: Some((tmp.clone(), path.clone())),
            iso_paths: vec![iso.clone()],
            markers,
            fail_after_frames,
            fail_after_packets,
            ..MuxExtras::default()
        };
        let (counters, error) = (Arc::new(Counters::default()), Arc::new(Mutex::new(None)));
        let (c2, e2) = (counters.clone(), error.clone());
        let mux = std::thread::spawn(move || mux_thread(open, audio, rx, rv, ra, c2, e2, Arc::new(|_| {}), extras));
        ((path, old, iso, old_iso, tmp, tx, mux), counters, error)
    }

    fn hidden_in(dir: &std::path::Path) -> Vec<String> {
        std::fs::read_dir(dir).unwrap().flatten().map(|e| e.file_name().to_string_lossy().to_string()).filter(|n| n.starts_with('.')).collect()
    }

    /// An approved replacement that gets sound but no frame (an encoder that lost them all): the old recording stays,
    /// and the new sound is kept beside it under a name of its own (its ISO file too), never deleted.
    #[test]
    fn a_replacement_with_sound_only_keeps_the_sound_beside_the_old_one() {
        let (path, old, iso, old_iso, tmp, tx, mux) = iso_rig("replace-sound-only", None, None);
        tx.send(MuxMsg::Start(track())).unwrap();
        for i in 0..100u64 {
            tx.send(MuxMsg::Audio { track: 0, data: vec![0xfc, 0xff, 0xfe], pts_ns: i * 20_000_000 }).unwrap();
        }
        tx.send(MuxMsg::Finish).unwrap();
        let e = mux.join().unwrap().expect_err("no picture: it did not replace anything");
        assert!(e.contains(tr("sound only")), "says where the sound is: {e}");
        assert_eq!(std::fs::read(&path).unwrap(), old, "the old recording stays");
        assert_eq!(std::fs::read(&iso).unwrap(), old_iso, "and its ISO file");
        let dir = path.parent().unwrap();
        let kept = dir.join(format!("a · {}.mp4", tr("sound only")));
        assert_eq!(cast_mux::inspect::inspect_file(&kept).unwrap().audio().next().map(|a| a.samples), Some(100), "the new sound is all there");
        let kept_iso = dir.join(format!("a · ISO microphone · {}.mp4", tr("sound only")));
        assert_eq!(cast_mux::inspect::inspect_file(&kept_iso).unwrap().audio().next().map(|a| a.samples), Some(100));
        assert!(!tmp.exists());
        assert!(hidden_in(dir).is_empty(), "nothing hidden left: {:?}", hidden_in(dir));
        let _ = std::fs::remove_dir_all(dir);
    }

    /// A replacement that recorded sound and then failed (a full disk): the sound on disk is kept beside the old
    /// recording, with the markers, never deleted.
    #[test]
    fn a_failed_replacement_keeps_what_it_recorded() {
        use std::os::unix::fs::MetadataExt;
        let dir = scratch("replace-sound-fails");
        let probe = dir.join("probe");
        std::fs::write(&probe, b"x").unwrap();
        let book = Arc::new(MarkerBook::new(dir.join("a.mp4"), Some(std::fs::metadata(&probe).unwrap().ino()), false));
        book.add(cast_core::markers::Marker { at_s: 2.0, label: "fala".into() }).unwrap();
        let (path, old, iso, old_iso, tmp, tx, mux) = {
            let _ = std::fs::remove_dir_all(&dir);
            iso_rig_with("replace-sound-fails", Some(book.clone()), None, Some(400))
        };
        tx.send(MuxMsg::Start(track())).unwrap();
        // 10 s of sound (it reaches the disk on time), then the disk fills up
        for i in 0..500u64 {
            tx.send(MuxMsg::Audio { track: 0, data: vec![0xfc, 0xff, 0xfe], pts_ns: i * 20_000_000 }).unwrap();
        }
        tx.send(MuxMsg::Finish).unwrap();
        let e = mux.join().unwrap().expect_err("it failed");
        assert!(e.contains(tr("sound only")), "says where the sound is: {e}");
        assert_eq!(std::fs::read(&path).unwrap(), old, "the old recording stays");
        assert_eq!(std::fs::read(&iso).unwrap(), old_iso);
        let dir = path.parent().unwrap();
        let kept = dir.join(format!("a · {}.mp4", tr("sound only")));
        let i = cast_mux::inspect::inspect_file(&kept).unwrap();
        assert!(i.audio().next().map(|a| a.samples).unwrap_or(0) >= 250 || i.tail_bytes > 0, "the sound on disk is kept");
        assert_eq!(cast_core::markers::read(&kept).into_iter().map(|m| m.label).collect::<Vec<_>>(), ["fala"], "with its markers");
        assert!(!tmp.exists());
        assert!(hidden_in(dir).is_empty(), "nothing hidden left: {:?}", hidden_in(dir));
        let _ = std::fs::remove_dir_all(dir);
    }

    /// With a still screen, the cut on time puts the first fragment with a picture on disk: the replacement takes the old
    /// one's place then, without waiting for another frame.
    #[test]
    fn a_still_screen_replacement_is_put_in_place_with_its_sound() {
        let (path, old, _iso, _old_iso, tmp, tx, mux) = iso_rig("replace-still", None, None);
        tx.send(MuxMsg::Start(track())).unwrap();
        tx.send(video(0, true)).unwrap();
        for i in 0..400u64 {
            tx.send(MuxMsg::Audio { track: 0, data: vec![0xfc, 0xff, 0xfe], pts_ns: i * 20_000_000 }).unwrap();
        }
        let placed = soon(|| !tmp.exists());
        assert!(placed, "in place once its picture is on disk");
        assert_ne!(std::fs::read(&path).unwrap(), old);
        tx.send(MuxMsg::Finish).unwrap();
        assert!(mux.join().unwrap().is_ok());
        let _ = std::fs::remove_dir_all(path.parent().unwrap());
    }

    /// A replacement with a frame (still only in memory: it came late, after 3 s of sound) that fails: what reached
    /// the disk (its ISO sound) is kept as "incompleta", and the message says where.
    #[test]
    fn a_failed_replacement_with_frames_is_kept_as_unfinished() {
        let (path, old, _iso, _old_iso, _tmp, tx, mux) = iso_rig("replace-unfinished", None, Some(1));
        tx.send(MuxMsg::Start(track())).unwrap();
        for i in 0..150u64 {
            tx.send(MuxMsg::Audio { track: 0, data: vec![0xfc, 0xff, 0xfe], pts_ns: i * 20_000_000 }).unwrap();
        }
        tx.send(video(3_000, true)).unwrap();
        tx.send(MuxMsg::Finish).unwrap();
        let e = mux.join().unwrap().expect_err("it failed");
        let dir = path.parent().unwrap();
        let kept = dir.join(format!("a · ISO microphone · {}.mp4", tr("unfinished")));
        assert!(kept.exists(), "{e}");
        assert!(e.contains(&kept.display().to_string()), "the message says where: {e}");
        assert_eq!(std::fs::read(&path).unwrap(), old);
        assert!(hidden_in(dir).is_empty(), "{:?}", hidden_in(dir));
        let _ = std::fs::remove_dir_all(dir);
    }

    /// Where hard links are not possible (vfat, exfat), the name of its own comes from a rename that never replaces.
    #[test]
    fn without_hard_links_the_kept_file_is_renamed_without_replacing() {
        let dir = scratch("keep-no-links");
        let beside = dir.join("a.mp4");
        let first = dir.join("a · x.mp4");
        std::fs::write(&first, b"earlier").unwrap();
        let tmp = dir.join(".a.mp4.nova-2.mp4");
        std::fs::write(&tmp, b"new").unwrap();
        let no_links = |_: &std::path::Path, _: &std::path::Path| Err(std::io::Error::from_raw_os_error(libc::EPERM));
        let kept = keep_beside_with(&tmp, &beside, "x", no_links).unwrap();
        assert_eq!(kept, dir.join("a · x (2).mp4"));
        assert_eq!(std::fs::read(&first).unwrap(), b"earlier");
        assert_eq!(std::fs::read(&kept).unwrap(), b"new");
        assert!(!tmp.exists());
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A replacement that cannot take the old one's place is a warning (the recording goes on), never the error.
    #[test]
    fn a_blocked_placement_is_a_warning() {
        let dir = scratch("placement-warning");
        let path = dir.join("a.mp4");
        std::fs::write(&path, [&[0u8, 0, 0, 16][..], b"ftypisom", &[0, 0, 0, 0], b"old"].concat()).unwrap();
        let (_f, tmp) = cast_mux::open_replacement(&path).unwrap();
        std::fs::hard_link(&path, dir.join("second-name.mp4")).unwrap();
        let warning = Mutex::new(None);
        let mut swap = Some((tmp.clone(), path.clone()));
        put_in_place(&mut swap, &mut Vec::new(), &warning, None);
        assert!(lock(&warning).as_deref().is_some_and(|w| w.contains(&tmp.display().to_string())), "the warning says where it is");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The message of a failed replacement says which kept file plays and which holds only unfinished data.
    #[test]
    fn the_message_says_what_plays() {
        let dir = scratch("kept-message");
        let audio = vec![cast_mux::AudioTrack { channels: 2, pre_skip: 312, input_sample_rate: 48_000, name: "Microphone".into() }];
        let config = cast_mux::Config { video: None, audio, fragment_ns: 2_000_000_000, sync: true };
        let plays = dir.join("a · ISO microphone · incompleta.mp4");
        let mut w = Writer::create(&plays, &config, false).unwrap();
        for i in 0..200u64 {
            w.write_audio(0, &[0xfc, 0xff, 0xfe], i * 20_000_000, 960).unwrap();
        }
        w.finish().unwrap();
        let torn = dir.join("a · incompleta.mp4");
        Writer::create(&torn, &config, false).unwrap();
        use std::io::Write as _;
        std::fs::OpenOptions::new().append(true).open(&torn).unwrap().write_all(&[0, 0, 0x10, 0, b'f', b'r', b'e', b'e', 1, 2]).unwrap();
        let both = kept_message("Disco cheio".into(), &[torn.clone(), plays.clone()]);
        assert!(both.contains(&plays.display().to_string()) && both.contains(&torn.display().to_string()), "{both}");
        let only_torn = kept_message("Disco cheio".into(), std::slice::from_ref(&torn));
        assert_eq!(
            only_torn,
            trf(
                "{why}: nothing playable was recorded; its unfinished data was kept in {path}",
                &[("why", "Disco cheio".into()), ("path", torn.display().to_string())]
            )
        );
        assert_eq!(kept_message("Disco cheio".into(), &[]), "Disco cheio");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The name of its own never replaces another file: an earlier kept one stays, the new one gets "(2)".
    #[test]
    fn keeping_beside_never_replaces_a_file() {
        let dir = scratch("keep-beside");
        let beside = dir.join("a.mp4");
        let first = dir.join("a · x.mp4");
        std::fs::write(&first, b"earlier").unwrap();
        let tmp = dir.join(".a.mp4.nova-1.mp4");
        std::fs::write(&tmp, b"new").unwrap();
        let kept = keep_beside(&tmp, &beside, "x").unwrap();
        assert_eq!(kept, dir.join("a · x (2).mp4"));
        assert_eq!(std::fs::read(&first).unwrap(), b"earlier");
        assert_eq!(std::fs::read(&kept).unwrap(), b"new");
        assert!(!tmp.exists());
        std::fs::write(&tmp, b"newer").unwrap();
        rename_noreplace(&tmp, &first).expect_err("never over a file");
        assert_eq!(std::fs::read(&first).unwrap(), b"earlier");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A fragment of sound alone (seconds of sound before any frame) is not a picture: the old recording stays until a
    /// fragment with video is on disk.
    #[test]
    fn a_fragment_of_sound_alone_does_not_replace_a_recording() {
        let (path, old, _iso, _old_iso, tmp, tx, mux) = iso_rig("replace-sound-first", None, None);
        tx.send(MuxMsg::Start(track())).unwrap();
        // 8 s of sound: it reaches the disk (a fragment of sound alone) while no frame came
        for i in 0..400u64 {
            tx.send(MuxMsg::Audio { track: 0, data: vec![0xfc, 0xff, 0xfe], pts_ns: i * 20_000_000 }).unwrap();
        }
        // one frame, only in the writer's buffer
        tx.send(video(8000, true)).unwrap();
        std::thread::sleep(Duration::from_millis(300));
        assert_eq!(std::fs::read(&path).unwrap(), old, "not replaced by a fragment of sound alone");
        assert!(tmp.exists());
        tx.send(MuxMsg::Finish).unwrap();
        assert!(mux.join().unwrap().is_ok());
        assert_eq!(cast_mux::inspect::inspect_file(&path).unwrap().video().unwrap().samples, 1, "finished with its frame: now in place");
        let _ = std::fs::remove_dir_all(path.parent().unwrap());
    }

    /// When the new recording cannot take the old one's place (it became a file with two names), the old ISO files stay
    /// with it, and the new recording's markers are not written over the old one's.
    #[test]
    fn a_failed_placement_leaves_the_old_iso_files_and_markers_alone() {
        use std::os::unix::fs::MetadataExt;
        let dir = scratch("replace-blocked");
        let _ = std::fs::remove_dir_all(&dir);
        let probe = dir.join("probe");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(&probe, b"x").unwrap();
        let book = Arc::new(MarkerBook::new(dir.join("a.mp4"), Some(std::fs::metadata(&probe).unwrap().ino()), false));
        let ((path, old, iso, old_iso, _tmp, tx, mux), counters, error) = iso_rig_full("replace-blocked", Some(book.clone()), None, None);
        // after the replacement opened, the old recording gets a second name: it is no longer one it may replace
        std::fs::hard_link(&path, path.with_file_name("other-name.mp4")).unwrap();
        book.add(cast_core::markers::Marker { at_s: 1.0, label: "new chapter".into() }).unwrap();
        tx.send(MuxMsg::Start(track())).unwrap();
        for i in 0..30u64 {
            tx.send(MuxMsg::Audio { track: 0, data: vec![0xfc, 0xff, 0xfe], pts_ns: i * 100_000_000 }).unwrap();
            tx.send(video(i * 100, i % 5 == 0)).unwrap();
        }
        tx.send(MuxMsg::Finish).unwrap();
        let _ = mux.join().unwrap();
        assert_eq!(std::fs::read(&path).unwrap(), old, "the old recording stays");
        assert_eq!(std::fs::read(&iso).unwrap(), old_iso, "its ISO file stays with it");
        assert!(!cast_core::markers::sidecar(&path).exists(), "no markers written for a recording not in place");
        assert!(lock(&counters.replace_warning).is_some(), "said as a warning");
        assert!(lock(&error).is_none(), "the recording did not fail: it went on");
        let _ = std::fs::remove_dir_all(path.parent().unwrap());
    }

    /// A replacement that cannot take the old one's place is a warning on every path that tries: with a still screen
    /// (its sound brings the picture to disk) and at the end of a short one (nothing on disk before the end).
    #[test]
    fn a_blocked_placement_is_a_warning_on_every_path() {
        // a still screen: the placement is tried when the sound brings the picture to disk
        let ((path, old, _iso, _old_iso, _tmp, tx, mux), counters, error) = iso_rig_full("blocked-still", None, None, None);
        std::fs::hard_link(&path, path.with_file_name("other-name.mp4")).unwrap();
        tx.send(MuxMsg::Start(track())).unwrap();
        tx.send(video(0, true)).unwrap();
        for i in 0..400u64 {
            tx.send(MuxMsg::Audio { track: 0, data: vec![0xfc, 0xff, 0xfe], pts_ns: i * 20_000_000 }).unwrap();
        }
        let tried = soon(|| lock(&counters.replace_warning).is_some());
        assert!(tried, "said as a warning while it records");
        assert!(lock(&error).is_none(), "not a failure: it goes on");
        tx.send(MuxMsg::Finish).unwrap();
        assert!(mux.join().unwrap().is_ok());
        assert_eq!(std::fs::read(&path).unwrap(), old);
        let _ = std::fs::remove_dir_all(path.parent().unwrap());
        // a short one: the placement is tried at the end only
        let ((path, old, _iso, _old_iso, _tmp, tx, mux), counters, error) = iso_rig_full("blocked-short", None, None, None);
        std::fs::hard_link(&path, path.with_file_name("other-name.mp4")).unwrap();
        tx.send(MuxMsg::Start(track())).unwrap();
        tx.send(video(0, true)).unwrap();
        tx.send(video(33, false)).unwrap();
        tx.send(MuxMsg::Audio { track: 0, data: vec![0xfc, 0xff, 0xfe], pts_ns: 0 }).unwrap();
        tx.send(MuxMsg::Finish).unwrap();
        let _ = mux.join().unwrap();
        assert!(lock(&counters.replace_warning).is_some(), "said as a warning at the end");
        assert!(lock(&error).is_none(), "not a failure");
        assert_eq!(std::fs::read(&path).unwrap(), old);
        let _ = std::fs::remove_dir_all(path.parent().unwrap());
    }

    /// A start cancelled after its first frames (its picture not on disk yet; with it on disk, the start is held back
    /// until published: `a_replacement_waits_for_the_start_to_be_published`) never takes the old recording's place:
    /// the old one and its ISO file stay as they were, and nothing hidden is left.
    #[test]
    fn a_cancelled_start_never_replaces_the_old_recording() {
        let (path, old, iso, old_iso, tmp, tx, mux) = iso_rig("cancelled", None, None);
        tx.send(MuxMsg::Start(track())).unwrap();
        for i in 0..25u64 {
            tx.send(MuxMsg::Audio { track: 0, data: vec![0xfc, 0xff, 0xfe], pts_ns: i * 20_000_000 }).unwrap();
            tx.send(video(i * 33, i == 0)).unwrap();
        }
        tx.send(MuxMsg::Discard).unwrap();
        let e = mux.join().unwrap().expect_err("cancelled");
        assert_eq!(e, tr("The start was cancelled"));
        assert_eq!(std::fs::read(&path).unwrap(), old, "the old recording stays");
        assert_eq!(std::fs::read(&iso).unwrap(), old_iso, "and its ISO file");
        assert!(!tmp.exists());
        let dir = path.parent().unwrap();
        assert!(hidden_in(dir).is_empty(), "{:?}", hidden_in(dir));
        let _ = std::fs::remove_dir_all(dir);
    }

    /// A start still under way (not published) never puts its replacement in the old one's place, even with fragments on
    /// disk: cancelled then, the old recording stays and nothing of the new one is left; published, it takes the place.
    #[test]
    fn a_replacement_waits_for_the_start_to_be_published() {
        for publish in [false, true] {
            let dir = scratch(if publish { "published" } else { "unpublished" });
            let path = dir.join("a.mp4");
            let old = [&[0u8, 0, 0, 16][..], b"ftypisom", &[0, 0, 0, 0], b"old"].concat();
            std::fs::write(&path, &old).unwrap();
            let (file, tmp) = cast_mux::open_replacement(&path).unwrap();
            let held = file.try_clone().unwrap();
            let placeable = Arc::new(AtomicBool::new(false));
            let (tx, rx) = mpsc::sync_channel::<MuxMsg>(512);
            let (rv, _) = mpsc::sync_channel(1);
            let (ra, _) = mpsc::sync_channel(1);
            let open: Opener = Box::new(move |config| Writer::from_file(file, config));
            let extras = MuxExtras { swap: Some((tmp.clone(), path.clone())), placeable: Some(placeable.clone()), ..MuxExtras::default() };
            let mux = std::thread::spawn(move || {
                mux_thread(open, vec![], rx, rv, ra, Arc::new(Counters::default()), Arc::new(Mutex::new(None)), Arc::new(|_| {}), extras)
            });
            tx.send(MuxMsg::Start(track())).unwrap();
            for i in 0..150u64 {
                tx.send(video(i * 33, i % 60 == 0)).unwrap();
            }
            std::thread::sleep(Duration::from_millis(300));
            assert_eq!(std::fs::read(&path).unwrap(), old, "fragments on disk, but not published: the old one stays");
            if publish {
                placeable.store(true, Ordering::Release);
                tx.send(video(150 * 33, false)).unwrap();
                tx.send(MuxMsg::Finish).unwrap();
                assert!(mux.join().unwrap().is_ok());
                assert_ne!(std::fs::read(&path).unwrap(), old, "published: in place");
            } else {
                tx.send(MuxMsg::Discard).unwrap();
                let _ = mux.join().unwrap();
                undo_files(&held, &path, Some(&tmp));
                assert_eq!(std::fs::read(&path).unwrap(), old, "cancelled: the old one stays");
                assert!(!tmp.exists() && hidden_in(&dir).is_empty(), "{:?}", hidden_in(&dir));
            }
            let _ = std::fs::remove_dir_all(&dir);
        }
    }

    /// The gate starts closed; the stop's time is now, or the start of the pause it is in.
    #[test]
    fn the_gate_starts_closed_and_a_pause_holds_the_end() {
        assert!(!closed_gate().load(Ordering::Acquire));
        const S: u64 = 1_000_000_000;
        let clock = MediaClock::with_origin(monotonic_ns().saturating_sub(6 * S));
        let pauses = Pauses::default();
        assert!(stop_time(&pauses, &clock) >= 6 * S - S / 10, "no pause: now");
        pauses.pause(clock.origin_ns() + 4 * S);
        let t = stop_time(&pauses, &clock);
        assert!((4 * S - S / 100..=4 * S).contains(&t), "paused at 4 s: {t}");
    }

    /// A start abandoned while its slow part is still under way (the compositor not answering) is undone from another
    /// thread: the new file it opened goes; a replacement's hidden file goes and the old recording stays as it was.
    #[test]
    fn a_start_abandoned_midway_is_undone() {
        let dir = scratch("abandoned");
        let path = dir.join("a.mp4");
        let starting = Recorder::prepare(RecordOptions::new(Source::Window { id: 1 }, path.clone())).unwrap();
        assert!(path.exists(), "the file is opened first");
        std::thread::spawn(starting.undoer()).join().unwrap();
        assert!(!path.exists(), "undone: the new file goes");
        drop(starting);
        let old = [&[0u8, 0, 0, 16][..], b"ftypisom", &[0, 0, 0, 0], b"old"].concat();
        std::fs::write(&path, &old).unwrap();
        let mut o = RecordOptions::new(Source::Window { id: 1 }, path.clone());
        o.overwrite = true;
        let starting = Recorder::prepare(o).unwrap();
        assert_eq!(hidden_in(&dir).len(), 1, "the replacement's hidden file");
        (starting.undoer())();
        assert_eq!(std::fs::read(&path).unwrap(), old, "the old recording stays");
        assert!(hidden_in(&dir).is_empty(), "{:?}", hidden_in(&dir));
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A recording stopped while paused ends at the pause: its still picture lasts until then, not until now.
    #[test]
    fn a_recording_stopped_while_paused_ends_at_the_pause() {
        const S: u64 = 1_000_000_000;
        let dir = scratch("stopped-paused");
        let path = dir.join("p.mp4");
        let file = cast_mux::open_output(&path, false).unwrap();
        let (tx, rx) = mpsc::sync_channel::<MuxMsg>(16);
        let (rv, _) = mpsc::sync_channel(1);
        let (ra, _) = mpsc::sync_channel(1);
        let open: Opener = Box::new(move |config| Writer::from_file(file, config));
        let mux = std::thread::spawn(move || {
            mux_thread(open, vec![], rx, rv, ra, Arc::new(Counters::default()), Arc::new(Mutex::new(None)), Arc::new(|_| {}), MuxExtras::default())
        });
        tx.send(MuxMsg::Start(track())).unwrap();
        tx.send(video(0, true)).unwrap();
        let clock = MediaClock::with_origin(monotonic_ns().saturating_sub(6 * S));
        let pauses = Pauses::default();
        pauses.pause(clock.origin_ns() + 2 * S);
        let no_live = Mutex::new(None);
        assert!(finish_recording(&no_live, &LiveSound::default(), &pauses, &clock, &tx, Some(mux), &AtomicBool::new(false)).is_ok());
        let end = cast_mux::inspect::inspect_file(&path).unwrap().video().map(|v| v.end_s()).unwrap_or(0.0);
        assert!((end - 2.0).abs() < 0.05, "it ends at the pause (2 s), not now (6 s): {end}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A file the system will not let grow (the size limit of the process: EFBIG, as a full disk gives ENOSPC) fails the
    /// recording at once: the failure is told with the system's reason (the terminal and the service stop on it), and
    /// what was written stays. Run in a child process of its own (the limit is the whole process's).
    #[test]
    fn a_file_that_cannot_grow_fails_the_recording_at_once() {
        if let Some(dir) = std::env::var_os("KALANGO_CAST_EFBIG_CHILD") {
            return file_that_cannot_grow(std::path::Path::new(&dir));
        }
        let dir = scratch("efbig");
        let out = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "recorder::tests::a_file_that_cannot_grow_fails_the_recording_at_once", "--nocapture", "--test-threads=1"])
            .env("KALANGO_CAST_EFBIG_CHILD", &dir)
            .output()
            .unwrap();
        let text = format!("{}{}", String::from_utf8_lossy(&out.stdout), String::from_utf8_lossy(&out.stderr));
        assert!(out.status.success(), "{text}");
        assert!(text.contains("TOLD: File too large (os error 27)"), "{text}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The child's side: a 40 KiB limit, SIGXFSZ ignored (the write fails with EFBIG instead of the process dying), then
    /// frames until the writer fails.
    fn file_that_cannot_grow(dir: &std::path::Path) {
        const LIMIT: u64 = 40 * 1024;
        // SAFETY: SIGXFSZ ignored and a file size limit for this process, which runs this test only
        unsafe {
            libc::signal(libc::SIGXFSZ, libc::SIG_IGN);
            let lim = libc::rlimit { rlim_cur: LIMIT, rlim_max: LIMIT };
            assert_eq!(libc::setrlimit(libc::RLIMIT_FSIZE, &lim), 0);
        }
        let path = dir.join("a.mp4");
        let file = cast_mux::open_output(&path, false).unwrap();
        // (the recorder's own hold on the file, as `Recorder::output`: the recording lock stays with it)
        let held = file.try_clone().unwrap();
        let (tx, rx) = mpsc::sync_channel::<MuxMsg>(1024);
        let (rv, _) = mpsc::sync_channel(1);
        let (ra, _) = mpsc::sync_channel(1);
        let told = Arc::new(Mutex::new(Vec::<String>::new()));
        let (counters, error) = (Arc::new(Counters::default()), Arc::new(Mutex::new(None)));
        let open: Opener = Box::new(move |config| Writer::from_file(file, config));
        let mux = {
            let (counters, error, told) = (counters.clone(), error.clone(), told.clone());
            std::thread::spawn(move || {
                mux_thread(open, vec![], rx, rv, ra, counters, error, Arc::new(move |e| told.lock().unwrap().push(e)), MuxExtras::default())
            })
        };
        tx.send(MuxMsg::Start(track())).unwrap();
        // 256 B frames, a keyframe (a fragment) every 2 s: two fragments fit (15 kB each), the third passes the limit
        for i in 0..600u64 {
            let frame = MuxMsg::Video {
                data: vec![if i % 60 == 0 { 0x65 } else { 0x41 }; 256],
                pts_ns: i * 33_333_333,
                key: i % 60 == 0,
                arrived_ns: monotonic_ns(),
            };
            if !told.lock().unwrap().is_empty() || tx.try_send(frame).is_err() {
                break;
            }
        }
        let until = Instant::now() + Duration::from_secs(20);
        while told.lock().unwrap().is_empty() && Instant::now() < until {
            std::thread::sleep(Duration::from_millis(5));
        }
        let told = told.lock().unwrap().clone();
        assert_eq!(told.len(), 1, "told once: {told:?}");
        assert!(counters.failed.load(Ordering::Acquire), "the capture threads see it");
        assert_eq!(lock(&error).as_deref(), Some(told[0].as_str()), "and the status says it");
        let _ = tx.send(MuxMsg::Finish);
        assert!(mux.join().unwrap().is_err(), "the writer's end is the failure");
        assert!(std::fs::metadata(&path).unwrap().len() <= LIMIT, "what was written stays");
        println!("TOLD: {}", told[0]);
        // finished in place, under the same limit, as the recorder's stop does with its hold on the file (F7): it opens,
        // its torn end kept apart
        let said = finish_after_failure(&told[0], held, &path).expect("at its name");
        assert!(said.contains(&told[0]) && said.contains(&path.display().to_string()), "{said}");
        assert!(cast_mux::recover::ends_finished(&std::fs::File::open(&path).unwrap()), "finished");
        assert!(std::fs::metadata(&path).unwrap().len() <= LIMIT);
        let i = cast_mux::inspect::inspect_file(&path).unwrap();
        assert!(i.video().is_some_and(|v| v.samples >= 60), "the first fragment's frames play: {i:?}");
        assert!(dir.join(".recuperação").is_dir(), "the torn end is kept beside it");
    }

    /// Not published: neither the sound (a still screen) nor the end puts a replacement in the old one's place; ended
    /// anyway, it is kept beside it under a name that says it never started.
    #[test]
    fn an_unpublished_replacement_never_takes_the_place() {
        for (name, with_sound) in [("unpublished-sound", true), ("unpublished-end", false)] {
            let dir = scratch(name);
            let path = dir.join("a.mp4");
            let old = [&[0u8, 0, 0, 16][..], b"ftypisom", &[0, 0, 0, 0], b"old"].concat();
            std::fs::write(&path, &old).unwrap();
            let (file, tmp) = cast_mux::open_replacement(&path).unwrap();
            let (tx, rx) = mpsc::sync_channel::<MuxMsg>(1024);
            let (rv, _) = mpsc::sync_channel(1);
            let (ra, _) = mpsc::sync_channel(1);
            let open: Opener = Box::new(move |config| Writer::from_file(file, config));
            let audio = vec![cast_mux::AudioTrack { channels: 2, pre_skip: 312, input_sample_rate: 48_000, name: "Microphone".into() }];
            let extras = MuxExtras { swap: Some((tmp.clone(), path.clone())), placeable: Some(closed_gate()), ..MuxExtras::default() };
            let mux = std::thread::spawn(move || {
                mux_thread(open, audio, rx, rv, ra, Arc::new(Counters::default()), Arc::new(Mutex::new(None)), Arc::new(|_| {}), extras)
            });
            tx.send(MuxMsg::Start(track())).unwrap();
            tx.send(video(0, true)).unwrap();
            tx.send(video(33, false)).unwrap();
            if with_sound {
                for i in 0..400u64 {
                    tx.send(MuxMsg::Audio { track: 0, data: vec![0xfc, 0xff, 0xfe], pts_ns: i * 20_000_000 }).unwrap();
                }
                std::thread::sleep(Duration::from_millis(300));
                assert_eq!(std::fs::read(&path).unwrap(), old, "the sound brought a fragment to disk: still not in place");
            }
            tx.send(MuxMsg::Finish).unwrap();
            let e = mux.join().unwrap().expect_err("never started");
            assert_eq!(std::fs::read(&path).unwrap(), old, "the old one stays");
            let kept = dir.join(format!("a · {}.mp4", tr("not started")));
            assert!(kept.exists() && e.contains(tr("The recording never started")), "{e}");
            let _ = std::fs::remove_dir_all(&dir);
        }
    }

    /// A cancelled new recording's file goes; a replacement's undo never touches the file at the name. The stop's end
    /// reaches the writer (the last picture lasts until it). A failure after the file took its name says it is there,
    /// unfinished.
    #[test]
    fn the_recorders_end_its_undo_and_its_words() {
        let dir = scratch("recorder-end");
        let new = dir.join("n.mp4");
        let f = cast_mux::open_output(&new, false).unwrap();
        undo_files(&f, &new, None);
        assert!(!new.exists(), "the new file of a cancelled start goes");
        let kept = dir.join("k.mp4");
        std::fs::write(&kept, b"the person's").unwrap();
        let other = cast_mux::open_output(&dir.join("x.mp4"), false).unwrap();
        undo_files(&other, &kept, Some(&dir.join("x.mp4")));
        assert_eq!(std::fs::read(&kept).unwrap(), b"the person's", "never the file at the name");
        // even when the new one did take the name (it is ours there): undoing a replacement never deletes the file at
        // the name (that would leave no recording at all)
        let named = dir.join("r.mp4");
        std::fs::write(&named, [&[0u8, 0, 0, 16][..], b"ftypisom", &[0, 0, 0, 0], b"old"].concat()).unwrap();
        let (rf, rtmp) = cast_mux::open_replacement(&named).unwrap();
        std::fs::rename(&rtmp, &named).unwrap();
        undo_files(&rf, &named, Some(&rtmp));
        assert!(named.exists(), "the file at the name stays");
        // the end time reaches the writer: a still frame lasts until it
        let path = dir.join("still.mp4");
        let file = cast_mux::open_output(&path, false).unwrap();
        let (tx, rx) = mpsc::sync_channel::<MuxMsg>(16);
        let (rv, _) = mpsc::sync_channel(1);
        let (ra, _) = mpsc::sync_channel(1);
        let open: Opener = Box::new(move |config| Writer::from_file(file, config));
        let mux = std::thread::spawn(move || {
            mux_thread(open, vec![], rx, rv, ra, Arc::new(Counters::default()), Arc::new(Mutex::new(None)), Arc::new(|_| {}), MuxExtras::default())
        });
        tx.send(MuxMsg::Start(track())).unwrap();
        tx.send(video(0, true)).unwrap();
        tx.send(video(33, false)).unwrap();
        assert!(finish_at(&tx, 3_000_000_000, Some(mux), &AtomicBool::new(false)).is_ok());
        let end = cast_mux::inspect::inspect_file(&path).unwrap().video().map(|v| v.end_s()).unwrap_or(0.0);
        assert!((end - 3.0).abs() < 0.01, "{end}");
        // the words of a failure after the file took its name
        let f = std::fs::File::open(&path).unwrap();
        let said = unfinished_at_its_name("Disco cheio", &f, &path).expect("it is there");
        assert!(said.contains("Disco cheio") && said.contains(&path.display().to_string()), "{said}");
        // what finishes it, wherever the file is (the app's recovery looks only in its recordings folder)
        assert!(said.contains(&format!("kalango-cast recover -- '{}'", path.display())), "{said}");
        assert!(unfinished_at_its_name("x", &f, &kept).is_none(), "another file at the name");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The command the message suggests is safe to paste whatever the file is called: a name with a quote, `$(touch x)`,
    /// spaces and a newline is one inert shell word in it, on the message's one line (the newline shown escaped), and
    /// a real bash gives back the name as it is and runs nothing.
    #[test]
    fn the_suggested_command_quotes_any_name() {
        let dir = scratch("quoted-name");
        let path = dir.join("it's $(touch x) aula\nlinha 2; touch y.mp4");
        std::fs::write(&path, b"").unwrap();
        let f = std::fs::File::open(&path).unwrap();
        let said = unfinished_at_its_name("Disco cheio", &f, &path).expect("it is there");
        let quoted = cast_core::text::shell_quote(&path.to_string_lossy());
        assert!(said.contains(&format!("kalango-cast recover -- {quoted}")), "{said}");
        assert!(!said.contains('\n'), "one line: {said:?}");
        let out = std::process::Command::new("bash").arg("-c").arg(format!("printf %s {quoted}")).current_dir(&dir).output().unwrap();
        assert_eq!(String::from_utf8(out.stdout).unwrap(), path.to_string_lossy(), "the name, as it is");
        assert!(!dir.join("x").exists() && !dir.join("y.mp4").exists(), "nothing ran");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A replacement whose writer fails before it is in place leaves no hidden file, ISO ones included.
    #[test]
    fn a_failed_replacement_leaves_no_hidden_iso_file() {
        let (path, old, iso, old_iso, _tmp, tx, mux) = iso_rig("replace-fails-iso", None, Some(3));
        tx.send(MuxMsg::Start(track())).unwrap();
        for i in 0..10u64 {
            tx.send(MuxMsg::Audio { track: 0, data: vec![0xfc, 0xff, 0xfe], pts_ns: i * 100_000_000 }).unwrap();
            tx.send(video(i * 100, i == 0)).unwrap();
        }
        tx.send(MuxMsg::Finish).unwrap();
        assert!(mux.join().unwrap().is_err());
        assert_eq!(std::fs::read(&path).unwrap(), old);
        assert_eq!(std::fs::read(&iso).unwrap(), old_iso);
        let dir = path.parent().unwrap();
        assert!(hidden_in(dir).is_empty(), "nothing hidden left: {:?}", hidden_in(dir));
        let _ = std::fs::remove_dir_all(dir);
    }

    /// Sound that came before the video track (kept waiting) is the recording's sound too.
    #[test]
    fn sound_before_the_video_track_counts() {
        let dir = scratch("early-sound");
        let path = dir.join("e.mp4");
        let file = cast_mux::open_output(&path, false).unwrap();
        let (tx, rx) = mpsc::sync_channel::<MuxMsg>(256);
        let (rv, _) = mpsc::sync_channel(1);
        let (ra, _) = mpsc::sync_channel(1);
        let open: Opener = Box::new(move |config| Writer::from_file(file, config));
        let audio = vec![cast_mux::AudioTrack { channels: 2, pre_skip: 312, input_sample_rate: 48_000, name: "Microphone".into() }];
        let mux = std::thread::spawn(move || {
            mux_thread(open, audio, rx, rv, ra, Arc::new(Counters::default()), Arc::new(Mutex::new(None)), Arc::new(|_| {}), MuxExtras::default())
        });
        for i in 0..20u64 {
            tx.send(MuxMsg::Audio { track: 0, data: vec![0xfc, 0xff, 0xfe], pts_ns: i * 20_000_000 }).unwrap();
        }
        tx.send(MuxMsg::Start(track())).unwrap();
        tx.send(MuxMsg::Finish).unwrap();
        assert_eq!(mux.join().unwrap().expect("kept").audio_packets, 20);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A marker added after the recording is in place is written at once.
    #[test]
    fn a_marker_after_the_placement_is_written() {
        use std::os::unix::fs::MetadataExt;
        let dir = scratch("marker-after");
        let path = dir.join("m.mp4");
        std::fs::write(&path, b"x").unwrap();
        let book = MarkerBook::new(path.clone(), Some(std::fs::metadata(&path).unwrap().ino()), false);
        book.placed();
        book.add(cast_core::markers::Marker { at_s: 3.0, label: "depois".into() }).unwrap();
        // (written by its own thread: on disk once it is done, as at the end of the recording)
        book.flush();
        assert_eq!(cast_core::markers::read(&path).into_iter().map(|m| m.label).collect::<Vec<_>>(), ["depois"]);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A start cancelled (or failed) before any frame: the old recording stays, and the file opened beside it goes.
    #[test]
    fn a_replacement_with_no_frame_keeps_the_old_recording() {
        let (path, old, tmp, tx, mux) = replacing_rig("none");
        tx.send(MuxMsg::Start(track())).unwrap();
        tx.send(MuxMsg::Finish).unwrap();
        assert!(mux.join().unwrap().is_err(), "nothing was recorded");
        assert_eq!(std::fs::read(&path).unwrap(), old);
        assert!(!tmp.exists(), "the replacement does not stay behind");
        let _ = std::fs::remove_dir_all(path.parent().unwrap());
    }

    /// The live's tap: the header when the video track is known (also for a live started later), every frame in its FLV
    /// form, and nothing once the live ends.
    #[test]
    fn the_live_gets_the_header_and_every_frame() {
        use crate::live::LiveIn;
        let dir = scratch("live-tap");
        let file = cast_mux::open_output(&dir.join("l.mp4"), false).unwrap();
        let (tx, rx) = mpsc::sync_channel::<MuxMsg>(256);
        let (rv, _) = mpsc::sync_channel(1);
        let (ra, _) = mpsc::sync_channel(1);
        let open: Opener = Box::new(move |config| Writer::from_file(file, config));
        let mux = std::thread::spawn(move || {
            mux_thread(open, vec![], rx, rv, ra, Arc::new(Counters::default()), Arc::new(Mutex::new(None)), Arc::new(|_| {}), MuxExtras::default())
        });
        let (live_tx, live_rx) = mpsc::sync_channel(64);
        let tap = |tx| {
            let (pool, recycle) = Pool::new(1 << 10);
            LiveTap { tx, pool, recycle, fps: 30, kbps: 6000, from_ns: 0 }
        };
        tx.send(MuxMsg::Live(Some(tap(live_tx)))).unwrap();
        tx.send(MuxMsg::Start(track())).unwrap();
        tx.send(video(0, true)).unwrap();
        tx.send(video(33, false)).unwrap();
        // a live started after the video track gets the header at once
        let (late_tx, late_rx) = mpsc::sync_channel(64);
        tx.send(MuxMsg::Live(Some(tap(late_tx)))).unwrap();
        tx.send(video(66, false)).unwrap();
        tx.send(MuxMsg::Live(None)).unwrap();
        tx.send(video(100, false)).unwrap();
        tx.send(MuxMsg::Finish).unwrap();
        assert!(mux.join().unwrap().is_ok());
        let got: Vec<LiveIn> = live_rx.try_iter().collect();
        assert!(matches!(&got[0], LiveIn::Header { width: 1920, fps: 30, .. }), "the header first");
        let frames: Vec<(u8, u64)> =
            got[1..].iter().filter_map(|m| if let LiveIn::Video { body, pts_ns, .. } = m { Some((body[0], *pts_ns)) } else { None }).collect();
        assert_eq!(frames, [(0x17, 0), (0x27, 33_000_000)], "a keyframe and a frame, in their FLV form");
        let late: Vec<LiveIn> = late_rx.try_iter().collect();
        assert!(matches!(late.first(), Some(LiveIn::Header { .. })), "the late live gets the header at once");
        assert_eq!(late.len(), 2, "the header and the one frame before the live ended");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A live with no room never holds the writer (its frames are dropped, not waited for), and its bodies come from
    /// the pool and go back to it (no allocation per frame).
    #[test]
    fn a_full_live_never_holds_the_writer_and_buffers_are_reused() {
        use crate::live::LiveIn;
        let dir = scratch("live-full");
        let file = cast_mux::open_output(&dir.join("f.mp4"), false).unwrap();
        let (tx, rx) = mpsc::sync_channel::<MuxMsg>(256);
        let (rv, _) = mpsc::sync_channel(1);
        let (ra, _) = mpsc::sync_channel(1);
        let open: Opener = Box::new(move |config| Writer::from_file(file, config));
        let mux = std::thread::spawn(move || {
            mux_thread(open, vec![], rx, rv, ra, Arc::new(Counters::default()), Arc::new(Mutex::new(None)), Arc::new(|_| {}), MuxExtras::default())
        });
        // room for the header and one frame, never drained
        let (live_tx, live_rx) = mpsc::sync_channel(2);
        let (pool, recycle) = Pool::new(1 << 10);
        recycle.try_send(Vec::with_capacity(777_777)).unwrap();
        tx.send(MuxMsg::Live(Some(LiveTap { tx: live_tx, pool, recycle, fps: 30, kbps: 6000, from_ns: 0 }))).unwrap();
        tx.send(MuxMsg::Start(track())).unwrap();
        for i in 0..60 {
            tx.send(video(i * 33, i % 30 == 0)).unwrap();
        }
        tx.send(MuxMsg::Finish).unwrap();
        let t0 = Instant::now();
        while !mux.is_finished() {
            assert!(t0.elapsed() < Duration::from_secs(20), "the writer waits for the live (a wait would never end)");
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(mux.join().unwrap().is_ok());
        let got: Vec<LiveIn> = live_rx.try_iter().collect();
        let Some(LiveIn::Video { body, .. }) = got.get(1) else { panic!("a frame") };
        assert!(body.capacity() >= 777_777, "the body came from the pool");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A recording's sound for the tests: `targets`' sources, their live tap and the writer's queue.
    fn sound_state(
        targets: &[(AudioTarget, String)],
        mutes: &MuteSwitch,
        live: Option<LiveSoundTap>,
        clock: MediaClock,
        pauses: Arc<Pauses>,
        mux: SyncSender<MuxMsg>,
    ) -> AudioState {
        let (pool, _) = Pool::new(1 << 10);
        let notify: FailNotify = Arc::new(|_| {});
        AudioState::new(targets, mutes, Arc::new(Mutex::new(live)), clock, pauses, pool, mux, Arc::default(), Arc::default(), notify).unwrap().0
    }

    /// The live's sound tap never waits either, and its 20 ms come from its pool.
    #[test]
    fn the_live_sound_never_waits_and_reuses_its_buffers() {
        use crate::live::LiveIn;
        let (mux, _rx) = mpsc::sync_channel::<MuxMsg>(1024);
        let (live_tx, live_rx) = mpsc::sync_channel(1);
        let (pcm_pool, pcm_recycle) = Pool::new(FRAME_SAMPLES * 2);
        pcm_recycle.try_send(Vec::with_capacity(55_555)).unwrap();
        let mut st = sound_state(
            &[(AudioTarget::Desktop { sink: None }, tr("Computer sound").to_string())],
            &MuteSwitch::default(),
            Some(LiveSoundTap { tx: live_tx, pool: pcm_pool, recycle: pcm_recycle }),
            MediaClock::with_origin(0),
            Arc::new(Pauses::default()),
            mux,
        );
        let pcm = vec![0.1f32; FRAME_SAMPLES * 2];
        let done = std::thread::spawn(move || {
            for k in 0..50i64 {
                AudioSink::samples(&mut st, 0, &pcm, FRAME_SAMPLES, k * 20_000_000);
            }
        });
        let t0 = Instant::now();
        while !done.is_finished() {
            assert!(t0.elapsed() < Duration::from_secs(5), "the sound waits for the live");
            std::thread::sleep(Duration::from_millis(10));
        }
        done.join().unwrap();
        let Ok(LiveIn::Pcm { pcm, .. }) = live_rx.try_recv() else { panic!("the first 20 ms") };
        assert!(pcm.capacity() >= 55_555, "from the pool");
    }

    /// A muted track keeps its time (a packet every 20 ms, in the file and on the live) but carries silence from the
    /// buffer the mute falls in, the mix with it; unmuted, the sound comes back from the buffer after, with nothing of
    /// what was muted; the other sound's mute is not its own.
    #[test]
    fn a_muted_track_goes_on_as_silence() {
        use crate::live::LiveIn;
        let (mux, mux_rx) = mpsc::sync_channel::<MuxMsg>(1024);
        let (live_tx, live_rx) = mpsc::sync_channel(64);
        let (pcm_pool, pcm_recycle) = Pool::new(FRAME_SAMPLES * 2);
        let mutes = MuteSwitch::default();
        let mut st = sound_state(
            &[(AudioTarget::Mic { source: None }, tr("Microphone").to_string())],
            &mutes,
            Some(LiveSoundTap { tx: live_tx, pool: pcm_pool, recycle: pcm_recycle }),
            MediaClock::with_origin(0),
            Arc::new(Pauses::default()),
            mux,
        );
        let (heard, heard_rx) = mpsc::channel();
        st.heard = Some(heard);
        // half frames of a steady 0.5, so a mute falls in the middle of a frame
        let half = vec![0.5f32; FRAME_SAMPLES];
        let mut k = 0i64;
        let mut feed = |st: &mut AudioState, n: i64| {
            for _ in 0..n {
                AudioSink::samples(st, 0, &half, FRAME_SAMPLES / 2, k * 10_000_000);
                k += 1;
            }
        };
        // each 20 ms on the live: the samples that carry sound, of all of them
        let loud = |rx: &mpsc::Receiver<LiveIn>| -> Vec<usize> {
            std::iter::from_fn(|| rx.try_recv().ok())
                .filter_map(|m| if let LiveIn::Pcm { pcm, .. } = m { Some(pcm.iter().filter(|s| **s != 0.0).count()) } else { None })
                .collect()
        };
        // the microphone's packets (its track: the second); the mix (the first) has one for each, the live carries it
        let packets = |rx: &mpsc::Receiver<MuxMsg>| {
            let tracks: Vec<usize> = rx.try_iter().filter_map(|m| if let MuxMsg::Audio { track, .. } = m { Some(track) } else { None }).collect();
            let own = tracks.iter().filter(|t| **t == 1).count();
            assert_eq!(tracks.len(), 2 * own, "a packet of the mix for each: {tracks:?}");
            own
        };
        let whole = FRAME_SAMPLES * 2;
        feed(&mut st, 4);
        // the computer's sound muted: not this track
        assert_eq!(mutes.set(Some(true), None), (true, false));
        feed(&mut st, 3);
        // muted 70 ms in, half a frame in: silent from there, and the file keeps its packet every 20 ms
        assert_eq!(mutes.set(None, Some(true)), (true, true));
        feed(&mut st, 10);
        // back 170 ms in: only what came after it is heard
        assert_eq!(mutes.set(Some(false), Some(false)), (false, false));
        feed(&mut st, 3);
        // the clock past 220 ms (and what it lets out, behind it): what was given goes out
        AudioSink::tick(&mut st, 220_000_000 + crate::mixdown::LATE * 1_000_000_000 / 48_000);
        let mut tracks = Vec::new();
        by_sample(&heard_rx, &mut tracks, "mute");
        assert_eq!(tracks.len(), 2, "the mix and the microphone's");
        for (t, v) in tracks.iter().enumerate() {
            assert_eq!(v.len(), 11 * FRAME_SAMPLES, "track {t}: 220 ms");
            for (p, s) in v.iter().enumerate() {
                let heard = p < 3360 || (8160..9600).contains(&p);
                assert_eq!(*s, if heard { 0.5 } else { 0.0 }, "track {t} at sample {p}");
            }
        }
        assert_eq!(
            (loud(&live_rx), packets(&mux_rx)),
            (vec![whole, whole, whole, whole / 2, 0, 0, 0, 0, whole / 2, whole, 0], 11),
            "the live carries the mix, a packet every 20 ms of each track"
        );
        // what the microphone gives is known as it comes: sound, pure silence, or (the computer's) none of it
        let sound = st.counters.mic_sound_ns.load(Ordering::Relaxed);
        assert!(sound > 0 && st.counters.mic_any_ns.load(Ordering::Relaxed) >= sound);
        std::thread::sleep(Duration::from_millis(2));
        AudioSink::samples(&mut st, 0, &vec![0.0; FRAME_SAMPLES], FRAME_SAMPLES / 2, 10_000_000_000);
        let any = st.counters.mic_any_ns.load(Ordering::Relaxed);
        assert!(any > sound && st.counters.mic_sound_ns.load(Ordering::Relaxed) == sound);
        st.tracks[0].desktop = true;
        std::thread::sleep(Duration::from_millis(2));
        AudioSink::samples(&mut st, 0, &half, FRAME_SAMPLES / 2, 10_010_000_000);
        assert_eq!(st.counters.mic_any_ns.load(Ordering::Relaxed), any, "the computer's sound is not the microphone's");
    }

    /// The switch says since when the microphone is muted and when its last mute ended (the gate reads it), each mute takes
    /// what was said off the air once, before it is answered; the computer's sound is not the microphone; one muted while
    /// its recording was still starting does so as it starts.
    #[test]
    fn a_mute_of_the_microphone_takes_what_was_said_off_the_air() {
        let m = MuteSwitch::default();
        let hushed = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let h = hushed.clone();
        m.set(None, Some(true));
        // (seen from the hush: the gate is closed already)
        let seen = m.clone();
        m.on_mic_muted(move || {
            assert!(seen.mic_muted_since().is_some());
            h.fetch_add(1, Ordering::SeqCst);
        });
        let hushed = move || hushed.load(Ordering::SeqCst);
        assert_eq!((hushed(), m.mic_back()), (1, 0), "muted before it started");
        let since = m.mic_muted_since().unwrap();
        m.set(None, Some(true));
        assert_eq!((hushed(), m.mic_muted_since()), (1, Some(since)), "asked twice, muted once");
        m.set(Some(true), Some(false));
        assert!(m.mic_muted_since().is_none() && m.mic_back() >= since);
        m.set(Some(false), None);
        assert_eq!((hushed(), m.mic_muted_since()), (1, None), "the computer's sound is not the microphone");
        m.set(None, Some(true));
        assert_eq!(hushed(), 2);
        assert!(m.mic_muted_since().unwrap() >= m.mic_back());
    }

    /// What the live has no room for goes back to its pool (no allocation per frame under congestion).
    #[test]
    fn a_refused_buffer_goes_back_to_its_pool() {
        use crate::live::LiveIn;
        let (tx, _rx) = mpsc::sync_channel::<LiveIn>(1);
        let (video_back, video_pool) = mpsc::sync_channel::<Vec<u8>>(4);
        let (sound_back, sound_pool) = mpsc::sync_channel::<Vec<f32>>(4);
        offer_live(&tx, LiveIn::Video { body: vec![1], pts_ns: 0, key: true }, Some(&video_back), Some(&sound_back));
        offer_live(&tx, LiveIn::Video { body: Vec::with_capacity(4321), pts_ns: 1, key: false }, Some(&video_back), Some(&sound_back));
        assert!(video_pool.try_recv().is_ok_and(|b| b.capacity() >= 4321), "the refused frame's buffer came back");
        offer_live(&tx, LiveIn::Pcm { track: 0, pts_ns: 0, pcm: Vec::with_capacity(777) }, Some(&video_back), Some(&sound_back));
        assert!(sound_pool.try_recv().is_ok_and(|b| b.capacity() >= 777), "and the sound's");
    }

    /// Ending the live stops the sound tap, tells the writer, and ends the connections; only once.
    #[test]
    fn ending_the_live_stops_its_taps() {
        let (rv, _) = mpsc::sync_channel(1);
        let (rp, _) = mpsc::sync_channel(1);
        let dest = crate::live::Destination { name: "Nada".into(), url: "rtmp://127.0.0.1:1/live".into(), key: "k".into() };
        let live = crate::live::Live::start(vec![dest], 1, rv, rp).unwrap();
        let (pcm_pool, pcm_recycle) = Pool::new(16);
        let sound: LiveSound = Arc::new(Mutex::new(Some(LiveSoundTap { tx: live.tap(), pool: pcm_pool, recycle: pcm_recycle })));
        let slot = Mutex::new(Some(live));
        let (mux, mux_rx) = mpsc::sync_channel::<MuxMsg>(4);
        let t0 = Instant::now();
        let end = end_live(&slot, &sound, &mux).expect("it was on");
        assert!(t0.elapsed() < Duration::from_secs(3));
        assert_eq!(end[0].state, "stopped");
        assert!(lock(&sound).is_none(), "no more sound to it");
        assert!(matches!(mux_rx.try_recv(), Ok(MuxMsg::Live(None))), "the writer stops its frames");
        assert!(end_live(&slot, &sound, &mux).is_none(), "only once");
    }

    /// Handing the live to a writer that is behind never waits: it says try again at once.
    #[test]
    fn handing_to_a_writer_that_is_behind_never_waits() {
        let (tx, _rx) = mpsc::sync_channel::<MuxMsg>(1);
        tx.send(MuxMsg::Finish).unwrap();
        let t0 = Instant::now();
        let e = std::thread::spawn(move || hand_to_writer(&tx, MuxMsg::Finish)).join().unwrap().expect_err("full");
        assert!(t0.elapsed() < Duration::from_secs(1));
        assert_eq!(e, tr("The recording is behind on the disk: try again in a moment"));
    }

    /// A cancelled start's live ends too (the platform's connection closes), and nothing is kept.
    #[test]
    fn a_cancelled_start_ends_its_live() {
        use std::io::Read as _;
        let server = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = server.local_addr().unwrap().port();
        let (rv, _) = mpsc::sync_channel(1);
        let (rp, _) = mpsc::sync_channel(1);
        let dest = crate::live::Destination { name: "Teste".into(), url: format!("rtmp://127.0.0.1:{port}/live"), key: "k".into() };
        let live = crate::live::Live::start(vec![dest], 1, rv, rp).unwrap();
        let (mut platform, _) = server.accept().expect("the live connects");
        platform.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        let (pcm_pool, pcm_recycle) = Pool::new(16);
        let sound: LiveSound = Arc::new(Mutex::new(Some(LiveSoundTap { tx: live.tap(), pool: pcm_pool, recycle: pcm_recycle })));
        let slot = Mutex::new(Some(live));
        let (mux_tx, mux_rx) = mpsc::sync_channel::<MuxMsg>(4);
        let writer = std::thread::spawn(move || {
            let mut discarded = false;
            while let Ok(m) = mux_rx.recv() {
                if matches!(m, MuxMsg::Discard) {
                    discarded = true;
                    break;
                }
            }
            if discarded {
                Err("cancelled".to_string())
            } else {
                Ok(Summary::default())
            }
        });
        undo_writer(&slot, &sound, &mux_tx, Some(writer));
        let mut b = [0u8; 4096];
        assert!((0..20).any(|_| matches!(platform.read(&mut b), Ok(0) | Err(_))), "the platform's connection was closed");
        assert!(lock(&slot).is_none() && lock(&sound).is_none());
    }

    /// Stopping the recording ends its live: the connection to the platform closes, then the file is finished at the
    /// time it stopped (a recording paused at 2 s ends there, however long ending the live took).
    #[test]
    fn stopping_the_recording_ends_its_live() {
        use std::io::Read as _;
        let server = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = server.local_addr().unwrap().port();
        let (rv, _) = mpsc::sync_channel(1);
        let (rp, _) = mpsc::sync_channel(1);
        let dest = crate::live::Destination { name: "Teste".into(), url: format!("rtmp://127.0.0.1:{port}/live"), key: "k".into() };
        let live = crate::live::Live::start(vec![dest], 1, rv, rp).unwrap();
        server.set_nonblocking(false).unwrap();
        let (mut platform, _) = server.accept().expect("the live connects");
        platform.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        let (pcm_pool, pcm_recycle) = Pool::new(16);
        let sound: LiveSound = Arc::new(Mutex::new(Some(LiveSoundTap { tx: live.tap(), pool: pcm_pool, recycle: pcm_recycle })));
        let slot = Mutex::new(Some(live));
        let (mux_tx, mux_rx) = mpsc::sync_channel::<MuxMsg>(4);
        // the writer says what came, in order
        let (said_tx, said_rx) = mpsc::channel();
        let writer = std::thread::spawn(move || {
            while let Ok(m) = mux_rx.recv() {
                match m {
                    MuxMsg::Live(None) => said_tx.send("live ended".to_string()).unwrap(),
                    MuxMsg::EndAt(ns) => said_tx.send(format!("end at {:.1} s", ns as f64 / 1e9)).unwrap(),
                    MuxMsg::Finish => {
                        said_tx.send("finish".to_string()).unwrap();
                        break;
                    }
                    _ => {}
                }
            }
            Ok(Summary::default())
        });
        let t0 = Instant::now();
        let clock = MediaClock::with_origin(monotonic_ns().saturating_sub(6_000_000_000));
        let pauses = Pauses::default();
        pauses.pause(clock.origin_ns() + 2_000_000_000);
        assert!(finish_recording(&slot, &sound, &pauses, &clock, &mux_tx, Some(writer), &AtomicBool::new(false)).is_ok());
        assert_eq!(said_rx.try_iter().collect::<Vec<_>>(), ["live ended", "end at 2.0 s", "finish"], "the live ended, then the file at the pause");
        assert!(t0.elapsed() < Duration::from_secs(4), "bounded");
        let mut b = [0u8; 4096];
        let closed = (0..20).any(|_| matches!(platform.read(&mut b), Ok(0) | Err(_)));
        assert!(closed, "the platform's connection was closed");
        assert!(lock(&slot).is_none() && lock(&sound).is_none());
    }

    /// The sound of a pause is left out like its frames: nothing of it on any track, and the media time goes on with no
    /// gap; every track from the recording's start (silence before the sound) to the same end.
    #[test]
    fn a_pause_leaves_the_sound_out_too() {
        const S: u64 = 1_000_000_000;
        let (mux, rx) = mpsc::sync_channel::<MuxMsg>(1024);
        let pauses = Arc::new(Pauses::default());
        let mut st = sound_state(
            &[(AudioTarget::Desktop { sink: None }, tr("Computer sound").to_string())],
            &MuteSwitch::default(),
            None,
            MediaClock::with_origin(S),
            pauses.clone(),
            mux,
        );
        let (heard, heard_rx) = mpsc::channel();
        st.heard = Some(heard);
        let pcm = vec![0.1f32; FRAME_SAMPLES * 2];
        // 1 s of sound (50 × 20 ms) from 1 s of media; a pause of 3 s; 1 s more
        let mut push = |from_ns: u64| {
            for k in 0..50u64 {
                AudioSink::samples(&mut st, 0, &pcm, FRAME_SAMPLES, (from_ns + k * 20_000_000) as i64);
            }
        };
        push(2 * S);
        pauses.pause(3 * S);
        push(3 * S + S / 2);
        pauses.resume(6 * S);
        push(6 * S);
        drop(st);
        let all: Vec<(usize, u64)> =
            rx.try_iter().filter_map(|m| if let MuxMsg::Audio { track, pts_ns, .. } = m { Some((track, pts_ns)) } else { None }).collect();
        let pts: Vec<u64> = all.iter().filter(|(t, _)| *t == 1).map(|(_, p)| *p).collect();
        assert_eq!(pts.len(), 150, "1 s of silence, 2 s of sound: the 50 packets of the pause are left out");
        assert!(pts[0] == 0 && pts.windows(2).all(|w| w[1] - w[0] == 20_000_000), "no gap in the media time: {:?}", &pts[95..105]);
        // the mix too, the same 20 ms
        let mix: Vec<u64> = all.iter().filter(|(t, _)| *t == MIX_TRACK).map(|(_, p)| *p).collect();
        assert_eq!(mix, pts, "the mix");
        let mut tracks = Vec::new();
        by_sample(&heard_rx, &mut tracks, "pause");
        for v in &tracks {
            assert_eq!(v.len(), 3 * 48_000);
            assert!(v[..48_000].iter().all(|s| *s == 0.0) && v[48_000..].iter().all(|s| *s == 0.1), "silence, then the sound");
        }
    }

    #[test]
    fn a_full_queue_drops_instead_of_blocking_the_capture_callback() {
        let (tx, rx) = mpsc::sync_channel::<MuxMsg>(2);
        let tx2 = tx.clone();
        // on its own thread: an offer that blocked would hang here, and the test says so instead
        let h = std::thread::spawn(move || (0..100).filter(|i| offer(&tx2, video(*i, false))).count());
        let accepted = wait_for("the offers to return without waiting", || h.is_finished().then(|| h.is_finished()));
        assert!(accepted);
        assert_eq!(h.join().unwrap(), 2, "only the queue's capacity is taken");
        drop(rx);
        assert!(!offer(&tx, video(0, true)), "a writer that is gone is a drop too");
    }

    struct Rig {
        tx: SyncSender<MuxMsg>,
        mux: JoinHandle<Result<Summary, String>>,
        counters: Arc<Counters>,
        error: Arc<Mutex<Option<String>>>,
        /// The memfd the writer writes to (to seal it: a disk that stops accepting data).
        file: Arc<Mutex<Option<std::fs::File>>>,
        opened: Receiver<()>,
        notified: Arc<Mutex<Vec<String>>>,
        /// While set, the writer's syncs wait (a disk that does not finish them).
        stuck: Arc<Mutex<Option<Arc<std::sync::atomic::AtomicBool>>>>,
        /// At each notice: whether the writer had already been given up (its publisher dropped).
        given_up_when_told: Arc<Mutex<Vec<bool>>>,
    }

    fn rig(open_dev_full: bool) -> Rig {
        let (tx, rx) = mpsc::sync_channel::<MuxMsg>(2);
        let (rv, _) = mpsc::sync_channel(1);
        let (ra, _) = mpsc::sync_channel(1);
        let counters = Arc::new(Counters::default());
        let error = Arc::new(Mutex::new(None));
        let file = Arc::new(Mutex::new(None));
        let (otx, opened) = mpsc::channel();
        let slot = file.clone();
        let stuck = Arc::new(Mutex::new(None));
        let stuck_slot = stuck.clone();
        let watch: Arc<Mutex<Option<cast_mux::PublisherWatch>>> = Arc::new(Mutex::new(None));
        let watch_slot = watch.clone();
        let open: Opener = Box::new(move |config| {
            let f = if open_dev_full {
                std::fs::OpenOptions::new().write(true).open("/dev/full")?
            } else {
                // SAFETY: memfd_create with a static NUL-terminated name; the fd is owned by the File made from it.
                let fd = unsafe { libc::memfd_create(c"cast-test".as_ptr(), libc::MFD_ALLOW_SEALING) };
                assert!(fd >= 0);
                // SAFETY: fd is a fresh valid descriptor nothing else owns.
                unsafe { std::fs::File::from_raw_fd(fd) }
            };
            *slot.lock().unwrap() = Some(f.try_clone()?);
            let w = Writer::from_file(f, config);
            if let Ok(w) = &w {
                *stuck_slot.lock().unwrap() = Some(w.stuck_disk());
                *watch_slot.lock().unwrap() = w.publisher_watch();
            }
            let _ = otx.send(());
            w
        });
        let (c2, e2) = (counters.clone(), error.clone());
        let notified = Arc::new(Mutex::new(Vec::new()));
        let log = notified.clone();
        let given_up_when_told = Arc::new(Mutex::new(Vec::new()));
        let given_up = given_up_when_told.clone();
        let notify: FailNotify = Arc::new(move |e| {
            given_up.lock().unwrap().push(watch.lock().unwrap().as_ref().is_some_and(cast_mux::PublisherWatch::given_up));
            log.lock().unwrap().push(e)
        });
        let mux = std::thread::spawn(move || mux_thread(open, vec![], rx, rv, ra, c2, e2, notify, MuxExtras::default()));
        Rig { tx, mux, counters, error, file, opened, notified, stuck, given_up_when_told }
    }

    fn wait_for<T>(what: &str, mut f: impl FnMut() -> Option<T>) -> T {
        let end = Instant::now() + Duration::from_secs(10);
        loop {
            if let Some(v) = f() {
                return v;
            }
            assert!(Instant::now() < end, "timed out waiting for {what}");
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    /// Floods the queue from another thread; fails the test if the writer thread stops draining.
    fn flood_must_not_block(tx: SyncSender<MuxMsg>) {
        let h = std::thread::spawn(move || {
            for i in 0..200 {
                tx.send(video(10_000 + i, false)).unwrap();
                tx.send(MuxMsg::Audio { track: 0, data: vec![1; 8], pts_ns: i * 20_000_000 }).unwrap();
            }
        });
        wait_for("the writer to keep draining after a failure", || h.is_finished().then_some(()));
        h.join().unwrap();
    }

    #[test]
    fn audio_that_waits_too_long_for_the_video_track_is_counted_as_dropped() {
        let r = rig(false);
        for i in 0..(EARLY_AUDIO_MAX as u64 + 50) {
            r.tx.send(MuxMsg::Audio { track: 0, data: vec![1; 8], pts_ns: i * 20_000_000 }).unwrap();
        }
        r.tx.send(MuxMsg::Finish).unwrap();
        assert!(r.mux.join().unwrap().is_err(), "no video frame arrived");
        assert_eq!(r.counters.audio_dropped.load(Ordering::Relaxed), 50);
    }

    /// A write error while the disk still has the writer's earlier syncs (a disk that does not finish them): the
    /// person is told at once, nothing on the way waits for the disk, and the queue keeps draining (round 32: told 4 s
    /// after the error with a slow disk, never with a stuck one; this test was flaky with the notice after the drop).
    #[test]
    fn a_write_error_midway_is_reported_and_the_queue_keeps_draining() {
        let r = rig(false);
        r.tx.send(MuxMsg::Start(track())).unwrap();
        r.opened.recv_timeout(Duration::from_secs(5)).unwrap();
        let stuck = r.stuck.lock().unwrap().clone().unwrap();
        let len = || r.file.lock().unwrap().as_ref().unwrap().metadata().unwrap().len();
        let header = len();
        // a first fragment (a keyframe 2.1 s on closes it) goes to the publisher, whose disk does not finish it
        stuck.store(true, Ordering::Release);
        r.tx.send(video(0, true)).unwrap();
        r.tx.send(video(2_100, true)).unwrap();
        wait_for("the first fragment written", || (len() > header).then_some(()));
        // the disk stops accepting data (a sealed memfd refuses writes, like a full disk)
        {
            let f = r.file.lock().unwrap();
            let seals = libc::F_SEAL_WRITE | libc::F_SEAL_GROW | libc::F_SEAL_SHRINK | libc::F_SEAL_SEAL;
            // SAFETY: F_ADD_SEALS on a memfd we own, with a plain int argument.
            assert_eq!(unsafe { libc::fcntl(std::os::fd::AsRawFd::as_raw_fd(f.as_ref().unwrap()), libc::F_ADD_SEALS, seals) }, 0);
        }
        // the next keyframe closes the second fragment, which cannot be written
        r.tx.send(video(4_200, true)).unwrap();
        let why = wait_for("the error", || r.error.lock().unwrap().clone());
        assert!(!why.is_empty());
        // the failure is announced the moment it happens, with no stop in sight and the disk still stuck
        let told = wait_for("the notice", || r.notified.lock().unwrap().first().cloned());
        assert_eq!(told, why);
        assert!(stuck.load(Ordering::Acquire), "told while the disk still had the first fragment");
        assert_eq!(r.notified.lock().unwrap().len(), 1, "told once");
        assert_eq!(*r.given_up_when_told.lock().unwrap(), [false], "told before anything of the writer went");
        assert!(r.counters.failed.load(Ordering::Acquire), "capture is told to stop");
        flood_must_not_block(r.tx.clone());
        r.tx.send(MuxMsg::Finish).unwrap();
        let res = r.mux.join().unwrap();
        assert_eq!(res.unwrap_err(), why, "stop() reports the same error");
        // the disk comes back: the publisher given up ends on its own
        stuck.store(false, Ordering::Release);
    }

    #[test]
    fn a_disk_that_refuses_the_file_header_fails_the_recording_visibly() {
        let r = rig(true);
        r.tx.send(MuxMsg::Start(track())).unwrap();
        let why = wait_for("the error", || r.error.lock().unwrap().clone());
        assert!(why.to_lowercase().contains("space"), "{why}");
        flood_must_not_block(r.tx.clone());
        r.tx.send(MuxMsg::Finish).unwrap();
        assert!(r.mux.join().unwrap().is_err());
    }
}
