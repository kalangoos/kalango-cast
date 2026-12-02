//! The app's view-model: a pure state machine (no GTK, no sockets) that the window renders and the workers feed.
//!
//! The recording's phases are `Idle → Starting → AwaitingConsent → Starting → Recording → Stopping → Idle`, with
//! `Error` reachable from any of them. [`Model::update`] takes a [`Msg`] (what the person or the daemon did) and
//! returns the [`Effect`]s the shell must run (socket calls); it never does I/O itself, so it is tested alone.

use std::time::{Duration, Instant};

use cast_core::i18n::n_;
use cast_core::{tr, trf, Source};
use serde_json::{json, Value};

/// The JSON-RPC error code of `record.start` when the person has not approved yet (`cast_engine::rpc`).
pub const CONSENT_REQUIRED: i64 = -32001;

/// What a recording is doing right now.
#[derive(Clone, Debug, PartialEq)]
pub enum Phase {
    Idle,
    /// `record.start` was sent (or is being re-sent after an approval).
    Starting,
    /// The daemon answered `consent_required`: nothing records until the person decides.
    AwaitingConsent,
    Recording,
    Stopping,
    Error(String),
}

/// A request the daemon holds for the person's approval, as it described it (escaped by the engine).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ConsentRequest {
    /// The request's public name: the daemon tells the client that made it the same id in its `consent_required`
    /// error, which is how a request is known to be ours.
    pub request_id: String,
    pub what: String,
    pub token: String,
    pub received: Instant,
    pub ttl: Duration,
}

impl ConsentRequest {
    pub fn expired(&self, now: Instant) -> bool {
        now.saturating_duration_since(self.received) >= self.ttl
    }

    pub fn seconds_left(&self, now: Instant) -> u64 {
        self.ttl.saturating_sub(now.saturating_duration_since(self.received)).as_secs()
    }
}

/// Whether the service is there.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum DaemonState {
    Connecting,
    Ready,
    Unavailable(String),
}

/// Whether the session can be captured (`sources.list` worked).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CaptureState {
    Unknown,
    Available,
    Unavailable(String),
}

#[derive(Clone, Debug, PartialEq)]
pub struct MonitorInfo {
    pub connector: String,
    pub name: String,
    pub width: i64,
    pub height: i64,
    pub refresh_hz: f64,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WindowInfo {
    pub id: u64,
    pub title: String,
    pub app_id: String,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct SourceList {
    pub monitors: Vec<MonitorInfo>,
    pub windows: Vec<WindowInfo>,
    /// The cameras PipeWire offers (a scene's layers; listing them opens none).
    pub cameras: Vec<CameraInfo>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CameraInfo {
    /// PipeWire's node name (what the engine captures by).
    pub node: String,
    pub name: String,
    pub width: i64,
    pub height: i64,
    /// A program's camera (a virtual one, not a device's): the person is told so.
    pub program: bool,
}

impl CameraInfo {
    /// What the person reads for it in a list ("Câmera X", "Câmera X (de um programa)").
    pub fn label(&self) -> String {
        let name = cast_core::text::escape_unsafe(&self.name);
        if self.program {
            trf("Camera {name} (from a program)", &[("name", name)])
        } else {
            trf("Camera {name}", &[("name", name)])
        }
    }
}

impl SourceList {
    /// Reads `sources.list`'s answer.
    pub fn from_json(v: &Value) -> SourceList {
        let monitors = v["monitors"]
            .as_array()
            .map(|a| {
                a.iter()
                    .filter_map(|m| {
                        Some(MonitorInfo {
                            connector: m["connector"].as_str()?.to_string(),
                            name: m["name"].as_str().unwrap_or("").to_string(),
                            width: m["width"].as_i64().unwrap_or(0),
                            height: m["height"].as_i64().unwrap_or(0),
                            refresh_hz: m["refresh_hz"].as_f64().unwrap_or(0.0),
                        })
                    })
                    .collect()
            })
            .unwrap_or_default();
        let windows = v["windows"]
            .as_array()
            .map(|a| {
                a.iter()
                    .filter_map(|w| {
                        Some(WindowInfo {
                            id: w["id"].as_u64()?,
                            title: w["title"].as_str().unwrap_or("").to_string(),
                            app_id: w["app_id"].as_str().unwrap_or("").to_string(),
                        })
                    })
                    .collect()
            })
            .unwrap_or_default();
        let cameras = v["cameras"]
            .as_array()
            .map(|a| {
                a.iter()
                    .filter_map(|c| {
                        let node = c["node"].as_str()?.to_string();
                        Some(CameraInfo {
                            name: c["name"].as_str().filter(|n| !n.is_empty()).unwrap_or(&node).to_string(),
                            node,
                            width: c["width"].as_i64().unwrap_or(0),
                            height: c["height"].as_i64().unwrap_or(0),
                            program: c["program"].as_bool().unwrap_or(false),
                        })
                    })
                    .collect()
            })
            .unwrap_or_default();
        SourceList { monitors, windows, cameras }
    }

    pub fn is_empty(&self) -> bool {
        self.monitors.is_empty() && self.windows.is_empty()
    }
}

/// A scene profile: it only sets the engine's configuration, nothing else.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Profile {
    Gamer,
    Work,
    Podcast,
}

impl Profile {
    pub const ALL: [Profile; 3] = [Profile::Gamer, Profile::Work, Profile::Podcast];

    /// The English source string (translate with `tr` when shown).
    pub fn title(self) -> &'static str {
        match self {
            Profile::Gamer => n_("Gamer"),
            Profile::Work => n_("Work"),
            Profile::Podcast => n_("Podcast"),
        }
    }

    pub fn blurb(self) -> &'static str {
        match self {
            Profile::Gamer => n_("Smooth motion for games: 60 fps, high bitrate, computer sound and voice chat."),
            Profile::Work => n_("Lessons and presentations: 30 fps, lighter file, computer sound and microphone."),
            Profile::Podcast => n_("Voice first: 30 fps, small file, microphone only."),
        }
    }

    pub fn preset(self) -> Preset {
        match self {
            // the replay buffer (2 min in memory, ~270 MB at 15 Mbit/s) comes on for games, the profile with clips
            Profile::Gamer => Preset { fps: 60, bitrate_kbps: 15_000, desktop_audio: true, mic: true, cursor: true, iso_audio: false, replay: true },
            Profile::Work => Preset { fps: 30, bitrate_kbps: 6_000, desktop_audio: true, mic: true, cursor: true, iso_audio: false, replay: false },
            Profile::Podcast => {
                Preset { fps: 30, bitrate_kbps: 3_000, desktop_audio: false, mic: true, cursor: true, iso_audio: false, replay: false }
            }
        }
    }
}

/// The engine settings a profile sets.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Preset {
    pub fps: u32,
    pub bitrate_kbps: u32,
    pub desktop_audio: bool,
    pub mic: bool,
    /// Whether the pointer is drawn into the picture (the Add source dialog's "Capture the cursor").
    pub cursor: bool,
    /// Each sound also in a file of its own (the Audio page's "Own ISO track").
    pub iso_audio: bool,
    /// The last 2 minutes kept in memory to save as a clip (Performance › Energy and lightness).
    pub replay: bool,
}

/// What the person chose to record: becomes `record.start`'s parameters.
#[derive(Clone, Debug, PartialEq)]
pub struct StartConfig {
    pub source: Source,
    pub path: String,
    pub preset: Preset,
    /// A scene recording: `scene` and `collection` as the engine takes them (`source` alone when none).
    pub scene: Option<Value>,
}

impl StartConfig {
    pub fn to_params(&self) -> Value {
        let mut v = json!({
            "source": serde_json::to_value(&self.source).unwrap_or(Value::Null),
            "path": self.path,
            "codec": "h264",
            "fps": self.preset.fps,
            "bitrate_kbps": self.preset.bitrate_kbps,
            "desktop_audio": self.preset.desktop_audio,
            "mic": self.preset.mic,
            "cursor": self.preset.cursor,
            // the last 2 minutes stay in memory to save as a clip (record.replay)
            "replay_s": if self.preset.replay { REPLAY_S } else { 0 },
            "iso_audio": self.preset.iso_audio,
        });
        if let Some(sc) = &self.scene {
            v["scene"] = sc["scene"].clone();
            v["collection"] = sc["collection"].clone();
            // the formats recorded at once (16:9, and 9:16 or 1:1 when the collection makes them)
            if let Some(f) = sc.get("formats") {
                v["formats"] = f.clone();
            }
        }
        v
    }
}

/// Seconds the replay buffer keeps.
pub const REPLAY_S: u32 = 120;

/// What `record.status` says, the fields the window shows.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Stats {
    pub fps: f64,
    pub dropped: u64,
    pub encoder: String,
    pub codec: String,
    pub zero_copy: bool,
    pub width: u64,
    pub height: u64,
    pub bitrate_kbps: f64,
    pub cpu_percent: f64,
    pub gpu_percent: Option<u64>,
    pub duration_s: f64,
    pub path: String,
    /// The moments marked: (media seconds, label).
    pub markers: Vec<(f64, String)>,
    /// Paused: nothing is added to the file until it resumes.
    pub paused: bool,
    /// Each file written: the main one, then each other format's (9:16, 1:1).
    pub outputs: Vec<OutputStat>,
}

/// One file of a recording, as `record.status` tells it.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct OutputStat {
    /// "16:9", "9:16", "1:1".
    pub format: String,
    pub path: String,
    pub width: u64,
    pub height: u64,
    pub encoder: String,
    pub recording: bool,
    pub frames: u64,
    pub dropped: u64,
    pub bitrate_kbps: f64,
    /// Why it is not, or no longer, recorded; something to say that does not stop it.
    pub error: Option<String>,
    pub warning: Option<String>,
}

impl OutputStat {
    fn from_json(v: &Value) -> OutputStat {
        let text = |k: &str| v[k].as_str().map(cast_core::text::escape_unsafe);
        OutputStat {
            format: text("format").unwrap_or_default(),
            path: v["path"].as_str().unwrap_or("").to_string(),
            width: v["width"].as_u64().unwrap_or(0),
            height: v["height"].as_u64().unwrap_or(0),
            encoder: text("encoder").unwrap_or_default(),
            recording: v["recording"].as_bool().unwrap_or(false),
            frames: v["frames"].as_u64().unwrap_or(0),
            dropped: v["dropped"].as_u64().unwrap_or(0),
            bitrate_kbps: v["bitrate_kbps"].as_f64().unwrap_or(0.0),
            error: text("error"),
            warning: text("warning"),
        }
    }
}

impl Stats {
    pub fn from_json(v: &Value) -> Stats {
        Stats {
            fps: v["fps"].as_f64().unwrap_or(0.0),
            dropped: v["dropped"].as_u64().unwrap_or(0),
            encoder: v["encoder"].as_str().unwrap_or("").to_string(),
            codec: v["codec"].as_str().unwrap_or("").to_string(),
            zero_copy: v["zero_copy"].as_bool().unwrap_or(false),
            width: v["width"].as_u64().unwrap_or(0),
            height: v["height"].as_u64().unwrap_or(0),
            bitrate_kbps: v["bitrate_kbps"].as_f64().unwrap_or(0.0),
            cpu_percent: v["cpu_percent"].as_f64().unwrap_or(0.0),
            gpu_percent: v["gpu_percent"].as_u64(),
            duration_s: v["duration_s"].as_f64().unwrap_or(0.0),
            path: v["path"].as_str().unwrap_or("").to_string(),
            markers: v["markers"]
                .as_array()
                .map(|a| a.iter().filter_map(|m| Some((m["at_s"].as_f64()?, cast_core::text::escape_unsafe(m["label"].as_str()?)))).collect())
                .unwrap_or_default(),
            paused: v["paused"].as_bool().unwrap_or(false),
            outputs: v["outputs"].as_array().map(|a| a.iter().map(OutputStat::from_json).collect()).unwrap_or_default(),
        }
    }
}

/// The preview area's text.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Preview {
    pub title: String,
    pub body: String,
}

/// Everything that can happen to the model.
#[derive(Clone, Debug)]
pub enum Msg {
    DaemonReady,
    DaemonUnavailable(String),
    Sources(Result<SourceList, String>),
    SelectProfile(Profile),
    StartClicked,
    /// `record.start` was accepted: the recording runs.
    Started {
        at: Instant,
        status: Value,
    },
    /// `record.start` was refused or failed (`code` is the JSON-RPC error code).
    StartFailed {
        code: i64,
        message: String,
        request_id: Option<String>,
    },
    /// The daemon's answer to a scene switch.
    SceneSwitched(Result<(), String>),
    /// The daemon's answer to "Relink" (capture again the sources the recording lost that are back): what became of
    /// each.
    Relinked(Result<Value, String>),
    /// The person asked to see the source before recording.
    PreviewClicked,
    /// The source or the cursor changed while the preview shows: it is asked for again (a new approval).
    PreviewSourceChanged,
    /// The daemon shows the preview (or a recording shows its own picture: `recording`).
    PreviewStarted {
        recording: bool,
    },
    PreviewFailed {
        code: i64,
        message: String,
        request_id: Option<String>,
    },

    /// The daemon pushed a consent request to us, its registered handler.
    ConsentRequested(ConsentRequest),
    /// The daemon replaced a held request with a different one before it was answered.
    ConsentSuperseded {
        request_id: String,
    },
    /// We could not register as the consent handler (the code then goes to the daemon's terminal).
    HandlerUnavailable(String),
    /// We are the registered consent handler.
    HandlerRegistered,
    Allow,
    Deny,
    Approved,
    ApproveFailed(String),
    Tick(Instant),
    StopClicked,
    Stopped {
        /// What went wrong at the end, if anything (from the stop's status).
        problem: Option<String>,
        path: String,
        duration_s: f64,
    },
    StopFailed(String),
    Status(Value),
    /// The daemon said the recording failed.
    RecordingFailed {
        path: String,
        error: String,
    },
    /// The daemon said a source of the scene recording was lost (the recording goes on without it): the engine's
    /// source and what the person reads for it.
    SourceLost {
        source: Value,
        what: String,
    },
    DismissError,
}

/// What the shell must do after an update.
#[derive(Clone, Debug, PartialEq)]
pub enum Effect {
    StartRecording,
    StartPreview,
    Approve(String),
    Deny(String),
    StopRecording,
}

#[derive(Clone, Debug)]
pub struct Model {
    pub phase: Phase,
    pub daemon: DaemonState,
    pub capture: CaptureState,
    pub sources: SourceList,
    pub profile: Profile,
    /// The requests the daemon holds for the person, oldest first: ours (see `own_request`) and other programs'
    /// (an agent, a script). The daemon hands us every code because we are its consent handler, so the person must
    /// be able to answer them all here (nobody else can).
    pub requests: Vec<ConsentRequest>,
    /// The id the daemon gave our own `record.start` when it held it for consent.
    pub own_request: Option<String>,
    /// The request the person allowed, until the daemon confirms.
    pub approving: Option<ConsentRequest>,
    /// When we started waiting for an answer to our own request (the first tick that saw it).
    pub awaiting_since: Option<Instant>,
    /// Set when we are not the daemon's consent handler: the approval is on the daemon's terminal.
    pub handler_problem: Option<String>,
    pub stats: Stats,
    pub started_at: Option<Instant>,
    /// A one-line result of the last action (saved file, denied, expired...), shown until the next start.
    pub notice: Option<String>,
    /// Said when the recording starts (the scenes left out of it, and why), with the sound's error if any.
    pub start_note: Option<String>,
    /// The preview before a recording.
    pub preview: PreviewPhase,
    /// What the preview shows changed while it was being asked for: asked again once it answers.
    pub preview_again: bool,
    /// The id the daemon gave our own `preview.start` when it held it for consent.
    pub own_preview_request: Option<String>,
    /// The requests that came while our own `preview.start` was on its way: one of them may be ours, and only its
    /// reply says which. They are not shown until it comes, so ours is never shown as another program's (and another
    /// program's is still shown as such once the reply says it is not ours).
    pub held: Vec<String>,
    /// When we started waiting for an answer to the preview's request.
    pub preview_since: Option<Instant>,
    /// The sources of the scene recording that were lost and not captured again (the recording goes on without them):
    /// the engine's source and what the person reads for it. Emptied as the engine's list empties.
    pub lost: Vec<(Value, String)>,
    /// Why some of them cannot come back by themselves (a camera plugged again is a new device: it needs a new
    /// approval), as the engine says it, by source.
    pub lost_why: Vec<(Value, String)>,
    /// What the last "Relink" found (said under the lost sources until the list changes).
    pub relink_said: Option<String>,
    /// The notice when it says something went well ("Saved…", a source back): shown as done, not as a warning (any
    /// other notice put in its place is not this text any more).
    pub done_text: Option<String>,
}

/// The preview before a recording: `Off → Asking → AwaitingConsent → Asking → On`; a recording ends it (it shows
/// its own picture), and so does the daemon when nobody looks at it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PreviewPhase {
    Off,
    Asking,
    AwaitingConsent,
    On,
}

impl Default for Model {
    fn default() -> Self {
        Model {
            phase: Phase::Idle,
            daemon: DaemonState::Connecting,
            capture: CaptureState::Unknown,
            sources: SourceList::default(),
            profile: Profile::Work,
            requests: Vec::new(),
            own_request: None,
            approving: None,
            awaiting_since: None,
            handler_problem: None,
            stats: Stats::default(),
            started_at: None,
            notice: None,
            start_note: None,
            preview: PreviewPhase::Off,
            preview_again: false,
            own_preview_request: None,
            held: Vec::new(),
            preview_since: None,
            lost: Vec::new(),
            lost_why: Vec::new(),
            relink_said: None,
            done_text: None,
        }
    }
}

/// What the Studio says of sources the recording had lost that are back in it.
fn back_text(names: &[String]) -> String {
    sentence(match names {
        [one] => trf("{source} is back in the recording", &[("source", one.clone())]),
        _ => trf("{sources} are back in the recording", &[("sources", names.join(", "))]),
    })
}

/// `s` with its first letter a capital (the daemon's name of a source, said mid-sentence, starts this one).
fn sentence(s: String) -> String {
    let mut c = s.chars();
    match c.next() {
        Some(first) => first.to_uppercase().chain(c).collect(),
        None => s,
    }
}

/// `01:02:03` from seconds (hours shown once there is one).
pub fn format_timer(seconds: u64) -> String {
    let (h, m, s) = (seconds / 3600, seconds / 60 % 60, seconds % 60);
    if h > 0 {
        format!("{h:02}:{m:02}:{s:02}")
    } else {
        format!("{m:02}:{s:02}")
    }
}

impl Model {
    pub fn is_recording(&self) -> bool {
        self.phase == Phase::Recording
    }

    /// The person can change what is recorded only while nothing is starting or running.
    pub fn can_configure(&self) -> bool {
        matches!(self.phase, Phase::Idle | Phase::Error(_))
    }

    /// The Record button can be pressed (the daemon is up and capture works).
    pub fn can_start(&self) -> bool {
        self.can_configure() && self.daemon == DaemonState::Ready && self.capture == CaptureState::Available
    }

    /// The recording's elapsed time as the indicator shows it.
    pub fn elapsed_seconds(&self, now: Instant) -> u64 {
        match (&self.phase, self.started_at) {
            // the engine's media time leaves the pauses out; until its first status, the time since the start
            (Phase::Recording | Phase::Stopping, Some(_)) if self.stats.duration_s > 0.0 => self.stats.duration_s as u64,
            (Phase::Recording | Phase::Stopping, Some(t)) => now.saturating_duration_since(t).as_secs(),
            _ => 0,
        }
    }

    /// The request the dialog shows, and whether it is our own start (true) or another program's (false). Ours only
    /// when its id is the one the daemon gave our `record.start`; everything else is labelled as another program's,
    /// with the daemon's exact lines. Nothing is shown while our own start is in flight (its id is not known yet), or
    /// while recording.
    pub fn consent_dialog(&self) -> Option<(&ConsentRequest, bool)> {
        if matches!(self.phase, Phase::Starting | Phase::Recording | Phase::Stopping) {
            return None;
        }
        let own = self.own_request.as_deref().filter(|_| self.phase == Phase::AwaitingConsent).or_else(|| {
            // our own preview's request is ours too
            self.own_preview_request.as_deref().filter(|_| self.preview == PreviewPhase::AwaitingConsent)
        });
        own.and_then(|id| self.requests.iter().find(|r| r.request_id == id))
            .map(|r| (r, true))
            .or_else(|| self.requests.iter().find(|r| !self.held.contains(&r.request_id)).map(|r| (r, false)))
    }

    /// What the Studio says of the sources the recording lost, while it records (None: none lost).
    pub fn lost_text(&self) -> Option<String> {
        if self.phase != Phase::Recording || self.lost.is_empty() {
            return None;
        }
        let names: Vec<&str> = self.lost.iter().map(|(_, n)| n.as_str()).collect();
        let mut text = sentence(match names.as_slice() {
            [one] => trf("{source} was lost: the recording goes on without it", &[("source", one.to_string())]),
            _ => trf("{sources} were lost: the recording goes on without them", &[("sources", names.join(", "))]),
        });
        // what happens next: back by itself when it is there again (the same monitor, the same window), unless it came
        // back as another device than the one approved
        let by_itself = self.lost.iter().filter(|(s, _)| !self.lost_why.iter().any(|(w, _)| w == s)).count();
        if by_itself > 0 {
            text.push_str(". ");
            text.push_str(if by_itself == 1 && names.len() == 1 {
                tr("It comes back into the recording by itself as soon as it is there again (Relink tries now)")
            } else {
                tr("Each comes back into the recording by itself as soon as it is there again (Relink tries now)")
            });
        }
        for (_, why) in &self.lost_why {
            text.push_str(". ");
            text.push_str(why);
        }
        if let Some(said) = &self.relink_said {
            text.push_str(". ");
            text.push_str(said);
        }
        text.push('.');
        Some(text)
    }

    /// Whether the notice shown says something went well (a check, not a warning).
    pub fn notice_is_done(&self) -> bool {
        self.notice.is_some() && self.notice == self.done_text
    }

    /// Says `text`, something that went well.
    fn done(&mut self, text: String) {
        self.done_text = Some(text.clone());
        self.notice = Some(text);
    }

    /// Whether a lost source may come back by itself or by "Relink" (one that needs a new approval does not).
    pub fn can_relink(&self) -> bool {
        self.phase == Phase::Recording && self.lost.iter().any(|(s, _)| !self.lost_why.iter().any(|(w, _)| w == s))
    }

    /// What the person reads for an engine's source the recording lost (when the daemon's own words did not come).
    fn lost_name(&self, source: &Value) -> String {
        let s = |k: &str| source[k].as_str().unwrap_or("").to_string();
        let name = match source["kind"].as_str() {
            Some("monitor") | Some("area") => trf("Screen {name}", &[("name", s("connector"))]),
            Some("window") => {
                let id = source["id"].as_u64().unwrap_or(0);
                match self.sources.windows.iter().find(|w| w.id == id) {
                    Some(w) if !w.title.is_empty() => format!("{} · {}", w.app_id, w.title),
                    Some(w) => w.app_id.clone(),
                    None => trf("Window {id}", &[("id", id.to_string())]),
                }
            }
            Some("camera") => {
                let node = s("node");
                match self.sources.cameras.iter().find(|c| c.node == node) {
                    Some(c) => return c.label(),
                    None => trf("Camera {name}", &[("name", node)]),
                }
            }
            _ => tr("A source").to_string(),
        };
        cast_core::text::escape_unsafe(&name)
    }

    fn drop_request(&mut self, id: &str) {
        self.requests.retain(|r| r.request_id != id);
    }

    /// The person can ask for the preview: nothing records or starts, and the daemon can capture.
    pub fn can_preview(&self) -> bool {
        self.can_start() && self.preview == PreviewPhase::Off
    }

    fn preview_off(&mut self) {
        self.preview = PreviewPhase::Off;
        self.preview_again = false;
        self.own_preview_request = None;
        self.held.clear();
        self.preview_since = None;
    }

    /// Whether `id` is the request of our own preview, still waiting.
    fn is_own_preview(&self, id: &str) -> bool {
        self.preview == PreviewPhase::AwaitingConsent && self.own_preview_request.as_deref() == Some(id)
    }

    /// What the preview area says. There is no live picture yet (the engine records but does not stream frames to
    /// the window), so this is always text, and it says why capture works or does not.
    pub fn preview(&self) -> Preview {
        let (title, body) = match (&self.daemon, &self.capture, &self.phase) {
            (_, _, Phase::AwaitingConsent) => (tr("Waiting for your permission"), tr("Nothing is recorded until you allow it.").to_string()),
            (_, _, Phase::Recording | Phase::Stopping) => {
                let size = if self.stats.width > 0 { format!("{}×{}", self.stats.width, self.stats.height) } else { String::from("…") };
                (
                    tr("Recording"),
                    trf(
                        "{size} · {encoder}",
                        &[("size", size), ("encoder", if self.stats.encoder.is_empty() { "…".to_string() } else { self.stats.encoder.clone() })],
                    ),
                )
            }
            (DaemonState::Connecting, _, _) => (tr("Starting the recording service…"), String::new()),
            (DaemonState::Unavailable(why), _, _) => (tr("The recording service is not available"), why.clone()),
            (_, CaptureState::Unknown, _) => (tr("Checking whether this session can be captured…"), String::new()),
            (_, CaptureState::Unavailable(why), _) => (
                tr("Capture is not available in this session"),
                trf(
                    "{why}\n\nKalango Cast captures through the compositor's screen-cast, so it needs a KalangoOS (niri) session.",
                    &[("why", why.clone())],
                ),
            ),
            (_, CaptureState::Available, _) if self.sources.is_empty() => {
                (tr("No screen or window was found to record"), tr("Nothing is offered by the compositor right now.").to_string())
            }
            (_, CaptureState::Available, _) => {
                (tr("Capture is available"), tr("Pick a source and see it before recording, or press Record.").to_string())
            }
        };
        Preview { title: title.to_string(), body }
    }

    pub fn update(&mut self, msg: Msg) -> Vec<Effect> {
        match msg {
            Msg::DaemonReady => self.daemon = DaemonState::Ready,
            Msg::DaemonUnavailable(why) => {
                self.daemon = DaemonState::Unavailable(why.clone());
                // the daemon's preview went with it
                self.preview_off();
                if matches!(self.phase, Phase::Recording | Phase::Starting | Phase::AwaitingConsent | Phase::Stopping) {
                    self.fail(trf("The recording service stopped answering: {why}", &[("why", why)]));
                }
            }
            Msg::Sources(Ok(list)) => {
                // the service answered: it is there
                self.daemon = DaemonState::Ready;
                self.capture = CaptureState::Available;
                self.sources = list;
            }
            Msg::Sources(Err(why)) => {
                self.capture = CaptureState::Unavailable(why);
                self.sources = SourceList::default();
            }
            Msg::SelectProfile(p) => {
                if self.can_configure() {
                    self.profile = p;
                }
            }
            Msg::SceneSwitched(Err(why)) => self.notice = Some(why),
            Msg::Relinked(Err(why)) => self.relink_said = Some(why),
            Msg::Relinked(Ok(v)) => {
                let list = v["relinked"].as_array().cloned().unwrap_or_default();
                let name = |src: &Value| self.lost.iter().find(|(s, _)| s == src).map(|(_, n)| n.clone()).unwrap_or_else(|| self.lost_name(src));
                let back: Vec<String> = list.iter().filter(|r| r["back"].as_bool() == Some(true)).map(|r| name(&r["source"])).collect();
                let missing: Vec<String> = list
                    .iter()
                    .filter(|r| r["back"].as_bool() != Some(true) && r["needs_approval"].as_bool() != Some(true))
                    .map(|r| name(&r["source"]))
                    .collect();
                let mut said = Vec::new();
                if !back.is_empty() {
                    said.push(back_text(&back));
                }
                if !missing.is_empty() {
                    said.push(sentence(match missing.as_slice() {
                        [one] => trf("{source} is not there yet", &[("source", one.clone())]),
                        _ => trf("{sources} are not there yet", &[("sources", missing.join(", "))]),
                    }));
                }
                self.relink_said = (!said.is_empty()).then(|| said.join(". "));
            }
            Msg::SceneSwitched(Ok(())) => {}
            Msg::PreviewClicked => {
                if self.can_preview() {
                    self.preview = PreviewPhase::Asking;
                    self.own_preview_request = None;
                    self.notice = None;
                    return vec![Effect::StartPreview];
                }
            }
            Msg::PreviewSourceChanged => {
                if self.preview == PreviewPhase::On && self.can_start() {
                    self.preview = PreviewPhase::Asking;
                    return vec![Effect::StartPreview];
                }
                // a change while it is asked for (a layer dragged on): the newest is asked for when it answers
                if self.preview == PreviewPhase::Asking {
                    self.preview_again = true;
                }
            }
            Msg::PreviewStarted { recording } => {
                // the reply: what came meanwhile and is not ours (it needed no approval) is another program's
                self.held.clear();
                if self.preview == PreviewPhase::Asking {
                    if recording {
                        self.preview_off();
                    } else if std::mem::take(&mut self.preview_again) && self.can_start() {
                        return vec![Effect::StartPreview];
                    } else {
                        self.preview = PreviewPhase::On;
                    }
                }
            }
            Msg::PreviewFailed { code, message, request_id } => {
                // the reply: ours is the one it names, if any; what else came meanwhile is another program's
                self.held.clear();
                if self.preview == PreviewPhase::Asking {
                    if code == CONSENT_REQUIRED {
                        self.preview = PreviewPhase::AwaitingConsent;
                        self.own_preview_request = request_id;
                        self.preview_since = None;
                    } else {
                        self.preview_off();
                        self.notice = Some(message);
                    }
                }
            }
            Msg::StartClicked => {
                if self.can_start() {
                    self.phase = Phase::Starting;
                    self.notice = None;
                    self.own_request = None;
                    return vec![Effect::StartRecording];
                }
            }
            Msg::Started { at, status } => {
                if self.phase == Phase::Starting {
                    self.phase = Phase::Recording;
                    // the daemon ended the preview: the recording shows its own picture
                    self.preview_off();
                    self.started_at = Some(at);
                    self.own_request = None;
                    self.lost.clear();
                    self.lost_why.clear();
                    self.relink_said = None;
                    self.stats = Stats::from_json(&status);
                    // the sound was asked for and could not start: say so while the video records
                    let notes: Vec<String> = status["audio_error"].as_str().map(str::to_string).into_iter().chain(self.start_note.take()).collect();
                    self.notice = (!notes.is_empty()).then(|| notes.join(". "));
                }
            }
            Msg::StartFailed { code, message, request_id } => {
                if self.phase == Phase::Starting {
                    if code == CONSENT_REQUIRED {
                        self.phase = Phase::AwaitingConsent;
                        self.own_request = request_id;
                        self.awaiting_since = None;
                    } else {
                        self.fail(message);
                    }
                }
            }
            Msg::ConsentRequested(req) => {
                // a recording is running: the daemon refuses a second one before it asks anyone
                if !matches!(self.phase, Phase::Recording | Phase::Stopping) {
                    self.drop_request(&req.request_id);
                    // our preview is being asked for: this may be its request (its reply says)
                    if self.preview == PreviewPhase::Asking && !self.held.contains(&req.request_id) {
                        self.held.push(req.request_id.clone());
                    }
                    self.requests.push(req);
                }
            }
            Msg::ConsentSuperseded { request_id } => {
                if self.is_own_preview(&request_id) {
                    self.preview_off();
                    self.notice = Some(tr("The preview's request was replaced by a different one: ask for the preview again.").to_string());
                }
                self.drop_request(&request_id);
                if self.phase == Phase::AwaitingConsent && self.own_request.as_deref() == Some(request_id.as_str()) {
                    self.phase = Phase::Idle;
                    self.own_request = None;
                    self.notice =
                        Some(tr("Your request was replaced by a different one before you answered: press Record to ask again.").to_string());
                }
            }
            Msg::HandlerUnavailable(why) => self.handler_problem = Some(why),
            Msg::HandlerRegistered => self.handler_problem = None,
            Msg::Allow => {
                if let Some((req, _)) = self.consent_dialog() {
                    let req = req.clone();
                    let token = req.token.clone();
                    // our own start: the same record.start is re-sent when the daemon confirms the approval
                    self.approving = Some(req);
                    return vec![Effect::Approve(token)];
                }
            }
            Msg::Approved => {
                if let Some(req) = self.approving.take() {
                    self.drop_request(&req.request_id);
                    // our preview: the same preview.start is sent again now that the daemon holds the approval
                    if self.is_own_preview(&req.request_id) {
                        self.preview = PreviewPhase::Asking;
                        self.own_preview_request = None;
                        self.preview_since = None;
                        return vec![Effect::StartPreview];
                    }
                    if self.phase == Phase::AwaitingConsent && self.own_request.as_deref() == Some(req.request_id.as_str()) {
                        self.phase = Phase::Starting;
                        self.own_request = None;
                        return vec![Effect::StartRecording];
                    }
                    // the other program's request is approved; it starts it, not us
                    self.done(tr("Allowed: the program that asked can start recording now.").to_string());
                }
            }
            Msg::ApproveFailed(why) => {
                if let Some(req) = self.approving.take() {
                    self.drop_request(&req.request_id);
                    if self.is_own_preview(&req.request_id) {
                        self.preview_off();
                        self.notice = Some(why);
                        return Vec::new();
                    }
                    if self.phase == Phase::AwaitingConsent && self.own_request.as_deref() == Some(req.request_id.as_str()) {
                        self.fail(why);
                    } else {
                        self.notice = Some(why);
                    }
                }
            }
            Msg::Deny => {
                if let Some((req, own)) = self.consent_dialog() {
                    let req = req.clone();
                    self.drop_request(&req.request_id);
                    if self.is_own_preview(&req.request_id) {
                        self.preview_off();
                        self.notice = Some(tr("You did not allow the preview: nothing is shown.").to_string());
                        return vec![Effect::Deny(req.token)];
                    }
                    if own {
                        self.phase = Phase::Idle;
                        self.own_request = None;
                    }
                    self.notice = Some(tr("You did not allow the recording: nothing was recorded.").to_string());
                    return vec![Effect::Deny(req.token)];
                }
            }
            Msg::Tick(now) => {
                self.requests.retain(|r| !r.expired(now));
                // our preview's request expired or was answered elsewhere (the daemon's push may lag its reply a moment)
                if self.preview == PreviewPhase::AwaitingConsent {
                    let since = *self.preview_since.get_or_insert(now);
                    let waited = now.saturating_duration_since(since);
                    let gone = match &self.own_preview_request {
                        Some(id) => waited >= Duration::from_secs(5) && !self.requests.iter().any(|r| &r.request_id == id),
                        None => waited >= Duration::from_secs(130),
                    };
                    if gone {
                        self.preview_off();
                        self.notice = Some(tr("The preview's request expired without an answer.").to_string());
                    }
                }
                if self.phase == Phase::AwaitingConsent {
                    let since = *self.awaiting_since.get_or_insert(now);
                    let waited = now.saturating_duration_since(since);
                    let gone = match &self.own_request {
                        // our request was held and has now expired or been answered elsewhere (it may still be
                        // on its way for a moment after the reply)
                        Some(id) => waited >= Duration::from_secs(5) && !self.requests.iter().any(|r| &r.request_id == id),
                        // we never learned which request is ours: give up when it would have expired anyway
                        None => waited >= Duration::from_secs(130),
                    };
                    if gone {
                        self.phase = Phase::Idle;
                        self.own_request = None;
                        self.awaiting_since = None;
                        self.notice = Some(tr("The request expired without an answer: nothing was recorded.").to_string());
                    }
                }
            }
            Msg::StopClicked => {
                if self.phase == Phase::Recording {
                    self.phase = Phase::Stopping;
                    return vec![Effect::StopRecording];
                }
            }
            Msg::Stopped { path, duration_s, problem } => {
                if matches!(self.phase, Phase::Stopping | Phase::Recording) {
                    self.phase = Phase::Idle;
                    self.started_at = None;
                    // a problem the engine had at the end (the new recording could not take the old one's place) is what
                    // is said, never a plain "Saved" of a file that is still the old recording
                    match problem {
                        Some(p) => self.notice = Some(cast_core::text::escape_unsafe(&p)),
                        None => self.done(trf("Saved {path} ({time})", &[("path", path), ("time", format_timer(duration_s as u64))])),
                    }
                }
            }
            Msg::StopFailed(why) => {
                if self.phase == Phase::Stopping {
                    self.fail(why);
                }
            }
            Msg::Status(v) => {
                // something to say that does not stop the recording (the new one could not take the old one's place)
                if self.phase == Phase::Recording {
                    if let Some(w) = v["warning"].as_str() {
                        self.notice = Some(cast_core::text::escape_unsafe(w));
                    }
                }
                if self.phase == Phase::Recording {
                    if let Some(err) = v["error"].as_str() {
                        self.fail(err.to_string());
                    } else if v["recording"].as_bool() == Some(false) {
                        self.phase = Phase::Idle;
                        self.started_at = None;
                        self.notice = Some(tr("The recording ended outside this app.").to_string());
                    } else {
                        self.stats = Stats::from_json(&v);
                        // the engine's list of lost sources: what it no longer lists was captured again (said)
                        if let Some(list) = v["lost_sources"].as_array() {
                            let back: Vec<String> =
                                self.lost.iter().filter(|(s, _)| !list.iter().any(|l| l["source"] == *s)).map(|(_, n)| n.clone()).collect();
                            if !back.is_empty() {
                                self.done(back_text(&back));
                                self.relink_said = None;
                            }
                            self.lost.retain(|(s, _)| list.iter().any(|l| l["source"] == *s));
                            for l in list {
                                if !self.lost.iter().any(|(s, _)| *s == l["source"]) {
                                    let name = self.lost_name(&l["source"]);
                                    self.lost.push((l["source"].clone(), name));
                                }
                            }
                            self.lost_why = list
                                .iter()
                                .filter(|l| l["needs_approval"].as_bool() == Some(true))
                                .map(|l| (l["source"].clone(), cast_core::text::escape_unsafe(l["error"].as_str().unwrap_or("").trim())))
                                .collect();
                        }
                    }
                }
            }
            Msg::SourceLost { source, what } => {
                if self.phase == Phase::Recording {
                    let what = cast_core::text::escape_unsafe(what.trim());
                    let name = if what.is_empty() { self.lost_name(&source) } else { what };
                    self.lost.retain(|(s, _)| *s != source);
                    self.lost.push((source, name));
                }
            }
            Msg::RecordingFailed { path, error } => {
                // also once the status said it failed: the event brings the final word (where what was recorded is)
                if matches!(self.phase, Phase::Recording | Phase::Stopping | Phase::Starting | Phase::Error(_)) {
                    self.fail(trf("Recording failed ({path}): {error}", &[("path", path), ("error", error)]));
                }
            }
            Msg::DismissError => {
                if matches!(self.phase, Phase::Error(_)) {
                    self.phase = Phase::Idle;
                }
            }
        }
        Vec::new()
    }

    fn fail(&mut self, why: String) {
        self.phase = Phase::Error(why);
        self.started_at = None;
        self.own_request = None;
        self.approving = None;
    }
}

/// The most of the service's approval text the dialog will lay out (the service cuts every field itself; this is the
/// window not trusting that, for a daemon that is not ours).
pub const MAX_WHAT_CHARS: usize = 4000;

/// `what`, cut to [`MAX_WHAT_CHARS`] with a mark when it was cut.
pub fn clip_what(what: &str) -> String {
    if what.chars().nth(MAX_WHAT_CHARS).is_none() {
        return what.to_string();
    }
    let mut out: String = what.chars().take(MAX_WHAT_CHARS).collect();
    out.push('…');
    out
}

/// The two lines of a window's row in the source list: the compositor's words, shown without anything that could
/// hide or reorder text.
pub fn window_row(win: &WindowInfo) -> (String, String) {
    let (title, app) = (cast_core::text::escape_unsafe(&win.title), cast_core::text::escape_unsafe(&win.app_id));
    let title = if title.is_empty() { tr("(untitled window)").to_string() } else { title };
    let sub = if app.is_empty() { tr("Window").to_string() } else { trf("Window · {app}", &[("app", app)]) };
    (title, sub)
}

/// The message for the engine's reply to `record.stop`.
pub fn stopped(v: &serde_json::Value) -> Msg {
    Msg::Stopped {
        path: v["path"].as_str().unwrap_or("").to_string(),
        duration_s: v["duration_s"].as_f64().unwrap_or(0.0),
        problem: v["status"]["error"].as_str().or(v["status"]["warning"].as_str()).map(str::to_string),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ready() -> Model {
        let mut m = Model::default();
        m.update(Msg::DaemonReady);
        m.update(Msg::Sources(Ok(SourceList::default())));
        m
    }

    fn req(id: &str, token: &str, now: Instant) -> ConsentRequest {
        ConsentRequest {
            request_id: id.into(),
            what: format!("source: x\nfile: {id:?}"),
            token: token.into(),
            received: now,
            ttl: Duration::from_secs(120),
        }
    }

    fn consent_failed(id: Option<&str>) -> Msg {
        Msg::StartFailed { code: CONSENT_REQUIRED, message: "consent_required".into(), request_id: id.map(str::to_string) }
    }

    fn preview_held(id: &str) -> Msg {
        Msg::PreviewFailed { code: CONSENT_REQUIRED, message: "consent_required".into(), request_id: Some(id.into()) }
    }

    #[test]
    fn the_preview_asks_the_person_then_shows() {
        let t0 = Instant::now();
        let mut m = ready();
        assert!(m.can_preview());
        assert_eq!(m.update(Msg::PreviewClicked), vec![Effect::StartPreview]);
        assert_eq!(m.preview, PreviewPhase::Asking);
        assert!(m.update(Msg::PreviewClicked).is_empty(), "one ask at a time");
        m.update(Msg::ConsentRequested(req("prev", "t0k", t0)));
        m.update(preview_held("prev"));
        assert_eq!(m.preview, PreviewPhase::AwaitingConsent);
        let (r, own) = m.consent_dialog().unwrap();
        assert!(own, "our preview's request is ours");
        assert_eq!(r.token, "t0k");
        assert_eq!(m.update(Msg::Allow), vec![Effect::Approve("t0k".into())]);
        assert_eq!(m.update(Msg::Approved), vec![Effect::StartPreview], "asked again once approved");
        assert_eq!(m.preview, PreviewPhase::Asking);
        assert!(m.consent_dialog().is_none());
        m.update(Msg::PreviewStarted { recording: false });
        assert_eq!(m.preview, PreviewPhase::On);
        assert!(m.can_start(), "recording stays possible");
        // another source: asked for again
        assert_eq!(m.update(Msg::PreviewSourceChanged), vec![Effect::StartPreview]);
        // changed again while asked for: asked once more when it answers, then on
        assert!(m.update(Msg::PreviewSourceChanged).is_empty());
        assert_eq!(m.update(Msg::PreviewStarted { recording: false }), vec![Effect::StartPreview]);
        assert_eq!(m.preview, PreviewPhase::Asking);
        assert!(m.update(Msg::PreviewStarted { recording: false }).is_empty());
        assert_eq!(m.preview, PreviewPhase::On);
        assert_eq!(m.update(Msg::PreviewSourceChanged), vec![Effect::StartPreview]);
        m.update(Msg::PreviewStarted { recording: false });
        // the recording ends it
        assert_eq!(m.update(Msg::StartClicked), vec![Effect::StartRecording]);
        m.update(Msg::Started { at: t0, status: json!({}) });
        assert_eq!(m.preview, PreviewPhase::Off);
        assert!(m.update(Msg::PreviewClicked).is_empty(), "not while recording");
        assert!(m.update(Msg::PreviewSourceChanged).is_empty());
    }

    #[test]
    fn the_apps_own_preview_is_never_shown_as_another_programs_request() {
        let t0 = Instant::now();
        let mut m = ready();
        // the daemon pushes the request before it answers preview.start: held, not shown as another program's
        m.update(Msg::PreviewClicked);
        m.update(Msg::ConsentRequested(req("prev", "t0k", t0)));
        assert!(m.consent_dialog().is_none(), "not known yet whose it is: not shown");
        m.update(preview_held("prev"));
        let (r, own) = m.consent_dialog().unwrap();
        assert_eq!((r.request_id.as_str(), own), ("prev", true), "the reply says it is ours");
        m.update(Msg::Deny);
        // another program asks while our preview is on its way (it needs no approval): shown as another program's
        // once our reply comes
        m.update(Msg::PreviewClicked);
        m.update(Msg::ConsentRequested(req("agent", "a9", t0)));
        assert!(m.consent_dialog().is_none());
        m.update(Msg::PreviewStarted { recording: false });
        let (r, own) = m.consent_dialog().unwrap();
        assert_eq!((r.request_id.as_str(), own), ("agent", false));
        // another program's request shown before we ask stays shown (as another program's) while we ask
        assert_eq!(m.update(Msg::PreviewSourceChanged), vec![Effect::StartPreview]);
        let (r, own) = m.consent_dialog().unwrap();
        assert_eq!((r.request_id.as_str(), own), ("agent", false));
        // both: ours held then named by the reply; the other one still another program's
        m.update(Msg::ConsentRequested(req("prev2", "p2", t0)));
        m.update(preview_held("prev2"));
        let (r, own) = m.consent_dialog().unwrap();
        assert_eq!((r.request_id.as_str(), own), ("prev2", true), "ours first");
        assert_eq!(m.update(Msg::Deny), vec![Effect::Deny("p2".into())]);
        let (r, own) = m.consent_dialog().unwrap();
        assert_eq!((r.request_id.as_str(), own), ("agent", false), "then the other program's, as such");
        // the reply came first and the request after it: ours
        m.update(Msg::PreviewClicked);
        m.update(preview_held("prev3"));
        m.update(Msg::ConsentRequested(req("prev3", "p3", t0)));
        assert_eq!(m.consent_dialog().map(|(r, own)| (r.request_id.clone(), own)), Some(("prev3".into(), true)));
    }

    #[test]
    fn a_preview_the_person_refuses_or_that_fails_goes_off() {
        let t0 = Instant::now();
        let mut m = ready();
        m.update(Msg::PreviewClicked);
        m.update(Msg::ConsentRequested(req("prev", "t0k", t0)));
        m.update(preview_held("prev"));
        assert_eq!(m.update(Msg::Deny), vec![Effect::Deny("t0k".into())]);
        assert_eq!(m.preview, PreviewPhase::Off);
        assert!(m.notice.as_deref().is_some_and(|n| n.contains(tr("You did not allow the preview: nothing is shown."))));
        assert_eq!(m.phase, Phase::Idle, "the recording's phase is untouched");
        // the compositor fails
        m.update(Msg::PreviewClicked);
        m.update(Msg::PreviewFailed { code: -32000, message: "no screencast".into(), request_id: None });
        assert_eq!(m.preview, PreviewPhase::Off);
        assert_eq!(m.notice.as_deref(), Some("no screencast"));
        // the request expires unanswered
        m.update(Msg::PreviewClicked);
        m.update(preview_held("late"));
        m.update(Msg::Tick(t0));
        m.update(Msg::Tick(t0 + Duration::from_secs(6)));
        assert_eq!(m.preview, PreviewPhase::Off, "its request never came or is gone");
        // shown, then the daemon is gone (its preview with it)
        m.update(Msg::PreviewClicked);
        m.update(Msg::PreviewStarted { recording: false });
        m.update(Msg::DaemonUnavailable("gone".into()));
        assert_eq!(m.preview, PreviewPhase::Off);
        m.update(Msg::DaemonReady);
        assert!(m.can_preview());
        // a recording that runs feeds the picture: nothing to show
        m.update(Msg::PreviewClicked);
        m.update(Msg::PreviewStarted { recording: true });
        assert_eq!(m.preview, PreviewPhase::Off);
    }

    #[test]
    fn approving_another_programs_request_does_not_touch_the_preview() {
        let t0 = Instant::now();
        let mut m = ready();
        m.update(Msg::PreviewClicked);
        m.update(Msg::ConsentRequested(req("other", "o", t0)));
        m.update(Msg::ConsentRequested(req("prev", "p", t0)));
        m.update(preview_held("prev"));
        // ours is shown first
        assert_eq!(m.consent_dialog().map(|(r, own)| (r.request_id.clone(), own)), Some(("prev".to_string(), true)));
        // another program's request replaces ours at the daemon: ours is off, said so
        m.update(Msg::ConsentSuperseded { request_id: "prev".into() });
        assert_eq!(m.preview, PreviewPhase::Off);
        assert_eq!(m.consent_dialog().map(|(r, own)| (r.request_id.clone(), own)), Some(("other".to_string(), false)));
        m.update(Msg::Allow);
        assert!(m.update(Msg::Approved).is_empty(), "approving the other program's request starts nothing of ours");
        assert_eq!(m.preview, PreviewPhase::Off);
    }

    #[test]
    fn idle_to_consent_to_recording_to_stopping_to_idle() {
        let t0 = Instant::now();
        let mut m = ready();
        assert_eq!(m.update(Msg::StartClicked), vec![Effect::StartRecording]);
        assert_eq!(m.phase, Phase::Starting);
        // the daemon's push can come before the reply...
        m.update(Msg::ConsentRequested(req("mine", "t0k3n", t0)));
        assert!(m.consent_dialog().is_none(), "nothing is shown until our own start's reply says which request is ours");
        m.update(consent_failed(Some("mine")));
        assert_eq!(m.phase, Phase::AwaitingConsent);
        let (r, own) = m.consent_dialog().unwrap();
        assert!(own, "the id matches the one the daemon gave our record.start");
        assert_eq!(r.token, "t0k3n");
        assert!(!m.can_start(), "no second start while waiting");
        assert_eq!(m.update(Msg::Allow), vec![Effect::Approve("t0k3n".into())]);
        assert_eq!(m.update(Msg::Approved), vec![Effect::StartRecording]);
        assert_eq!(m.phase, Phase::Starting);
        assert!(m.consent_dialog().is_none());
        m.update(Msg::Started { at: t0, status: json!({"fps": 59.9, "encoder": "nvenc", "dropped": 2, "width": 1920, "height": 1080}) });
        assert!(m.is_recording());
        assert_eq!(m.stats.encoder, "nvenc");
        assert_eq!(m.elapsed_seconds(t0 + Duration::from_secs(75)), 75);
        assert!(!m.can_configure(), "the profile is locked while recording");
        m.update(Msg::SelectProfile(Profile::Gamer));
        assert_eq!(m.profile, Profile::Work);
        assert_eq!(m.update(Msg::StopClicked), vec![Effect::StopRecording]);
        assert_eq!(m.phase, Phase::Stopping);
        m.update(Msg::Stopped { path: "/home/a/Videos/x.mp4".into(), duration_s: 75.4, problem: None });
        assert_eq!(m.phase, Phase::Idle);
        assert_eq!(m.elapsed_seconds(t0 + Duration::from_secs(99)), 0);
        assert!(m.notice.as_deref().unwrap().contains("x.mp4"));
    }

    /// A warning while recording (the new recording could not take the old one's place) is said, and the recording goes
    /// on (it is not a failure: the stop is still there).
    #[test]
    fn a_warning_does_not_end_the_recording() {
        let mut m = Model { phase: Phase::Recording, ..Model::default() };
        m.update(Msg::Status(serde_json::json!({"recording": true, "warning": "A gravação está em /v/.a.mp4.nova-1.mp4"})));
        assert_eq!(m.phase, Phase::Recording);
        assert!(m.notice.as_deref().is_some_and(|n| n.contains(".nova-1.mp4")));
    }

    /// The stop's reply: a warning in its status (the new recording could not take the old one's place) is the problem
    /// said, like an error.
    #[test]
    fn the_stop_reply_carries_its_warning() {
        let v = serde_json::json!({"path": "/v/a.mp4", "duration_s": 3.0, "status": {"warning": "A gravação está em /v/.a.mp4.nova-1.mp4"}});
        assert!(matches!(stopped(&v), Msg::Stopped { problem: Some(ref p), .. } if p.contains(".nova-1.mp4")));
        let v = serde_json::json!({"path": "/v/a.mp4", "duration_s": 3.0, "status": {}});
        assert!(matches!(stopped(&v), Msg::Stopped { problem: None, .. }));
    }

    /// The final word of a failure (where what was recorded is) replaces the first one, also when the app already
    /// shows the failure.
    #[test]
    fn the_final_word_of_a_failure_is_shown() {
        let mut m = Model { phase: Phase::Error("Disco cheio".into()), ..Model::default() };
        m.update(Msg::RecordingFailed { path: "/v/a.mp4".into(), error: "Disco cheio: ficou em /v/a · incompleta.mp4".into() });
        assert!(matches!(m.phase, Phase::Error(ref e) if e.contains("incompleta")));
    }

    /// A problem at the end (the new recording could not take the old one's place) is what is said, not "Saved".
    #[test]
    fn a_problem_at_the_end_is_said_not_saved() {
        let mut m = Model { phase: Phase::Stopping, ..Model::default() };
        m.update(Msg::Stopped {
            path: "/home/a/Videos/a.mp4".into(),
            duration_s: 10.0,
            problem: Some("A gravação está em /home/a/Videos/.a.mp4.nova-1.mp4".into()),
        });
        let n = m.notice.clone().unwrap_or_default();
        assert!(n.contains(".nova-1.mp4"), "{n}");
        assert!(!n.contains(&trf("Saved {path} ({time})", &[("path", "/home/a/Videos/a.mp4".into()), ("time", "0:10".into())])));
    }

    #[test]
    fn the_push_after_the_reply_is_still_ours_by_id() {
        let t0 = Instant::now();
        let mut m = ready();
        m.update(Msg::StartClicked);
        m.update(consent_failed(Some("mine")));
        assert!(m.consent_dialog().is_none(), "waiting for the description");
        m.update(Msg::ConsentRequested(req("mine", "a", t0)));
        assert!(m.consent_dialog().unwrap().1);
    }

    #[test]
    fn another_programs_request_arriving_during_our_start_is_labelled_external() {
        let t0 = Instant::now();
        let mut m = ready();
        m.update(Msg::StartClicked);
        // someone else's request is pushed while our start is in flight, and it is not the one our reply names
        m.update(Msg::ConsentRequested(req("theirs", "x", t0)));
        m.update(consent_failed(Some("mine")));
        let (r, own) = m.consent_dialog().unwrap();
        assert_eq!(r.request_id, "theirs");
        assert!(!own, "never shown as ours: the person must not approve it believing the app asked");
        // approving it does not start our recording
        assert_eq!(m.update(Msg::Allow), vec![Effect::Approve("x".into())]);
        assert!(m.update(Msg::Approved).is_empty());
        assert_eq!(m.phase, Phase::AwaitingConsent, "ours is still waiting");
        assert!(m.notice.is_some());
        // ours arrives and is ours
        m.update(Msg::ConsentRequested(req("mine", "m", t0)));
        assert!(m.consent_dialog().unwrap().1);
        // with the two held, ours is shown first
        m.update(Msg::ConsentRequested(req("theirs2", "y", t0)));
        assert_eq!(m.consent_dialog().unwrap().0.request_id, "mine");
    }

    #[test]
    fn a_reply_without_an_id_never_makes_a_request_ours() {
        let t0 = Instant::now();
        let mut m = ready();
        m.update(Msg::StartClicked);
        m.update(Msg::ConsentRequested(req("r", "t", t0)));
        m.update(consent_failed(None));
        assert!(!m.consent_dialog().unwrap().1);
    }

    #[test]
    fn another_programs_request_is_answered_here_without_starting_our_own_recording() {
        let t0 = Instant::now();
        let mut m = ready();
        m.update(Msg::ConsentRequested(req("agent", "t0k3n", t0)));
        let (r, own) = m.consent_dialog().expect("the dialog is up");
        assert!(!own);
        assert_eq!(r.token, "t0k3n");
        assert_eq!(m.update(Msg::Allow), vec![Effect::Approve("t0k3n".into())]);
        assert!(m.update(Msg::Approved).is_empty(), "approving another program's request does not start our recording");
        assert_eq!(m.phase, Phase::Idle);
        assert!(m.consent_dialog().is_none());
        assert!(m.notice.is_some());
        m.update(Msg::ConsentRequested(req("agent2", "t2", t0)));
        assert_eq!(m.update(Msg::Deny), vec![Effect::Deny("t2".into())]);
        assert!(m.consent_dialog().is_none());
        m.update(Msg::ConsentRequested(req("agent3", "t3", t0)));
        m.update(Msg::Tick(t0 + Duration::from_secs(121)));
        assert!(m.consent_dialog().is_none(), "an unanswered one goes away");
        let mut r = ready();
        r.update(Msg::StartClicked);
        r.update(Msg::Started { at: t0, status: json!({}) });
        r.update(Msg::ConsentRequested(req("late", "t", t0)));
        assert!(r.consent_dialog().is_none(), "while recording nothing is shown");
    }

    #[test]
    fn a_replaced_request_disappears_and_ours_going_away_is_said() {
        let t0 = Instant::now();
        let mut m = ready();
        m.update(Msg::ConsentRequested(req("a", "ta", t0)));
        m.update(Msg::ConsentSuperseded { request_id: "a".into() });
        assert!(m.consent_dialog().is_none());
        m.update(Msg::ConsentRequested(req("b", "tb", t0)));
        assert_eq!(m.consent_dialog().unwrap().0.token, "tb");
        // ours is replaced by another program's request while we wait
        let mut m = ready();
        m.update(Msg::StartClicked);
        m.update(Msg::ConsentRequested(req("mine", "tm", t0)));
        m.update(consent_failed(Some("mine")));
        assert!(m.consent_dialog().unwrap().1);
        m.update(Msg::ConsentSuperseded { request_id: "mine".into() });
        m.update(Msg::ConsentRequested(req("theirs", "tt", t0)));
        assert_eq!(m.phase, Phase::Idle, "our start is over: it must be asked again");
        assert!(m.notice.is_some());
        let (r, own) = m.consent_dialog().unwrap();
        assert_eq!(r.request_id, "theirs");
        assert!(!own, "the replacement is shown as another program's");
        assert!(m.can_start());
    }

    #[test]
    fn denying_records_nothing_and_tells_the_daemon() {
        let t0 = Instant::now();
        let mut m = ready();
        m.update(Msg::StartClicked);
        m.update(Msg::ConsentRequested(req("mine", "t0k3n", t0)));
        m.update(consent_failed(Some("mine")));
        assert_eq!(m.update(Msg::Deny), vec![Effect::Deny("t0k3n".into())]);
        assert_eq!(m.phase, Phase::Idle);
        assert!(m.notice.is_some());
        assert!(m.can_start());
        assert!(m.update(Msg::Allow).is_empty());
        assert!(m.update(Msg::Deny).is_empty());
    }

    #[test]
    fn our_unanswered_request_expires_back_to_idle() {
        let t0 = Instant::now();
        let mut m = ready();
        m.update(Msg::StartClicked);
        m.update(Msg::ConsentRequested(req("mine", "t", t0)));
        m.update(consent_failed(Some("mine")));
        m.update(Msg::Tick(t0 + Duration::from_secs(1)));
        m.update(Msg::Tick(t0 + Duration::from_secs(60)));
        assert_eq!(m.phase, Phase::AwaitingConsent);
        assert_eq!(m.consent_dialog().unwrap().0.seconds_left(t0 + Duration::from_secs(60)), 60);
        m.update(Msg::Tick(t0 + Duration::from_secs(121)));
        assert_eq!(m.phase, Phase::Idle);
        assert!(m.requests.is_empty());
        // and one that never got a description (no handler) does not lock the button forever
        let mut m = ready();
        m.update(Msg::StartClicked);
        m.update(consent_failed(None));
        m.update(Msg::Tick(t0));
        m.update(Msg::Tick(t0 + Duration::from_secs(131)));
        assert_eq!(m.phase, Phase::Idle);
    }

    #[test]
    fn a_lost_source_is_said_while_it_is_lost_and_no_longer_once_the_engine_lists_none() {
        let t0 = Instant::now();
        let mut m = ready();
        m.sources.windows = vec![WindowInfo { id: 7, title: "Doc".into(), app_id: "org.example.Editor".into() }];
        m.sources.cameras = vec![CameraInfo { node: "obs-cam".into(), name: "OBS".into(), width: 1280, height: 720, program: true }];
        // not recording: nothing to say
        m.update(Msg::SourceLost { source: json!({"kind": "window", "id": 7}), what: "janela 7".into() });
        assert_eq!(m.lost_text(), None);
        m.update(Msg::StartClicked);
        m.update(Msg::Started { at: t0, status: json!({}) });
        // the daemon's event names it (its words, made safe)
        m.update(Msg::SourceLost { source: json!({"kind": "window", "id": 7}), what: "janela 7 (\"org.example.Editor\": \"Doc\")".into() });
        // what happens next is said too: it comes back by itself (Relink tries now)
        let by_itself = |base: String, several: bool| {
            let next = if several {
                tr("Each comes back into the recording by itself as soon as it is there again (Relink tries now)")
            } else {
                tr("It comes back into the recording by itself as soon as it is there again (Relink tries now)")
            };
            format!("{base}. {next}.")
        };
        let one = m.lost_text().expect("said");
        assert_eq!(
            one,
            by_itself(
                sentence(trf(
                    "{source} was lost: the recording goes on without it",
                    &[("source", "janela 7 (\"org.example.Editor\": \"Doc\")".into())]
                )),
                false
            )
        );
        assert!(m.can_relink());
        assert!(one.starts_with("Janela 7"), "a sentence starts with a capital: {one}");
        // the status lists it and one the app did not hear of (named from the sources it knows)
        let both = json!({"recording": true, "lost_sources": [
            {"source": {"kind": "window", "id": 7}, "error": "gone"},
            {"source": {"kind": "camera", "node": "obs-cam"}, "error": "gone"}
        ]});
        m.update(Msg::Status(both));
        assert_eq!(m.lost.len(), 2, "each once");
        let two = m.lost_text().unwrap();
        assert!(two.contains("Janela 7") && two.contains(&trf("Camera {name} (from a program)", &[("name", "OBS".into())])), "{two}");
        assert_eq!(
            two,
            by_itself(
                sentence(trf(
                    "{sources} were lost: the recording goes on without them",
                    &[("sources", m.lost.iter().map(|(_, n)| n.clone()).collect::<Vec<_>>().join(", "))]
                )),
                true
            )
        );
        // "Relink": what it found is said under them
        m.update(Msg::Relinked(Ok(json!({"relinked": [{"source": {"kind": "window", "id": 7}, "back": false}]}))));
        assert!(m.lost_text().unwrap().ends_with(&format!(
            "{}.",
            sentence(trf("{source} is not there yet", &[("source", "janela 7 (\"org.example.Editor\": \"Doc\")".into())]))
        )));
        // the window captured again (by itself, or a switch): said back, only the camera is said lost
        m.update(Msg::Status(json!({"recording": true, "lost_sources": [{"source": {"kind": "camera", "node": "obs-cam"}, "error": "gone"}]})));
        assert_eq!(m.lost.len(), 1);
        assert_eq!(
            m.notice,
            Some(sentence(trf("{source} is back in the recording", &[("source", "janela 7 (\"org.example.Editor\": \"Doc\")".into())])))
        );
        assert!(m.relink_said.is_none(), "the list changed: the old answer goes");
        // the camera plugged again is a new device: the engine says why it does not come back, Relink is not offered
        let why = "The camera obs-cam came back as a new device";
        m.update(Msg::Status(
            json!({"recording": true, "lost_sources": [{"source": {"kind": "camera", "node": "obs-cam"}, "error": why, "needs_approval": true}]}),
        ));
        let cam = m.lost_text().unwrap();
        assert!(cam.contains(why) && !cam.contains(tr("Relink")), "{cam}");
        assert!(!m.can_relink());
        // a status without the field (an older engine) changes nothing; an empty list clears it
        m.update(Msg::Status(json!({"recording": true})));
        assert_eq!(m.lost.len(), 1);
        m.update(Msg::Status(json!({"recording": true, "lost_sources": []})));
        assert_eq!(m.lost_text(), None);
        // gone with the recording, and a new one starts with none
        m.update(Msg::SourceLost { source: json!({"kind": "monitor", "connector": "DP-1"}), what: String::new() });
        assert_eq!(
            m.lost_text(),
            Some(by_itself(
                sentence(trf("{source} was lost: the recording goes on without it", &[("source", trf("Screen {name}", &[("name", "DP-1".into())]))])),
                false
            ))
        );
        m.update(Msg::StopClicked);
        assert_eq!(m.lost_text(), None, "only while it records");
    }

    /// Recording after the preview, with sound on: the engine asks the person again (the preview's approval covers only
    /// the same source, without sound, to a new file). The preview stays on, the app's own dialog shows the engine's
    /// full text (the microphone in it), and allowing it starts the same recording.
    #[test]
    fn recording_after_a_preview_with_sound_asks_and_the_dialog_says_what() {
        let t0 = Instant::now();
        let mut m = ready();
        assert_eq!(m.update(Msg::PreviewClicked), vec![Effect::StartPreview]);
        m.update(Msg::PreviewStarted { recording: false });
        assert_eq!(m.preview, PreviewPhase::On);
        assert_eq!(m.update(Msg::StartClicked), vec![Effect::StartRecording]);
        // the request may be pushed before record.start's answer: not shown while starting, never as another program's
        let what = "Gravar a tela\nArquivo: \"a.mp4\"\nFonte: monitor DP-1\nMicrofone: dispositivo padrão";
        m.update(Msg::ConsentRequested(ConsentRequest { what: what.into(), ..req("rec", "tok", t0) }));
        assert!(m.consent_dialog().is_none(), "not while our own start is on its way");
        m.update(Msg::StartFailed { code: CONSENT_REQUIRED, message: "approval required".into(), request_id: Some("rec".into()) });
        assert_eq!(m.phase, Phase::AwaitingConsent);
        assert_eq!(m.preview, PreviewPhase::On, "the preview goes on while the person reads");
        let (r, own) = m.consent_dialog().expect("the dialog");
        assert!(own, "our own request");
        assert!(clip_what(&r.what).contains("Microfone: dispositivo padrão"), "the dialog says what is asked: {}", r.what);
        assert_eq!(m.update(Msg::Allow), vec![Effect::Approve("tok".into())]);
        assert_eq!(m.update(Msg::Approved), vec![Effect::StartRecording], "the same recording starts");
        m.update(Msg::Started { at: t0, status: json!({}) });
        assert!(m.is_recording());
        assert_eq!(m.preview, PreviewPhase::Off, "the recording shows its own picture");
    }

    #[test]
    fn a_programs_camera_is_said_to_be_one() {
        let v = json!({"cameras": [
            {"node": "v4l2-cam", "name": "EMEET", "width": 1920, "height": 1080, "program": false},
            {"node": "obs-cam", "name": "OBS Virtual Camera", "width": 1280, "height": 720, "program": true},
            {"node": "old", "name": "Old engine"}
        ]});
        let l = SourceList::from_json(&v);
        assert_eq!(l.cameras.iter().map(|c| c.program).collect::<Vec<_>>(), [false, true, false], "absent: a device's");
        assert_eq!(l.cameras[0].label(), trf("Camera {name}", &[("name", "EMEET".into())]));
        assert_eq!(l.cameras[1].label(), trf("Camera {name} (from a program)", &[("name", "OBS Virtual Camera".into())]));
        // a name is shown made safe
        let odd = CameraInfo { node: "x".into(), name: "a\u{202e}b".into(), width: 0, height: 0, program: true };
        assert!(!odd.label().contains('\u{202e}'));
    }

    #[test]
    fn errors_are_shown_and_can_be_dismissed() {
        let t0 = Instant::now();
        let mut m = ready();
        m.update(Msg::StartClicked);
        m.update(Msg::StartFailed { code: -32000, message: "folder not yours".into(), request_id: None });
        assert_eq!(m.phase, Phase::Error("folder not yours".into()));
        assert!(m.can_start(), "trying again is allowed from an error");
        m.update(Msg::DismissError);
        assert_eq!(m.phase, Phase::Idle);
        m.update(Msg::StartClicked);
        m.update(Msg::ConsentRequested(req("mine", "t", t0)));
        m.update(consent_failed(Some("mine")));
        m.update(Msg::Allow);
        m.update(Msg::ApproveFailed("Invalid or expired approval code".into()));
        assert_eq!(m.phase, Phase::Error("Invalid or expired approval code".into()));
        assert!(m.requests.is_empty());
    }

    #[test]
    fn the_record_button_needs_the_daemon_and_a_working_capture() {
        let mut m = Model::default();
        assert!(!m.can_start());
        assert!(m.update(Msg::StartClicked).is_empty(), "nothing happens while the service is not there");
        assert_eq!(m.phase, Phase::Idle);
        m.update(Msg::DaemonReady);
        assert!(!m.can_start(), "the daemon alone is not enough");
        m.update(Msg::Sources(Err("no screencast".into())));
        assert!(!m.can_start());
        assert_eq!(m.capture, CaptureState::Unavailable("no screencast".into()));
        m.update(Msg::Sources(Ok(SourceList::default())));
        assert!(m.can_start());
    }

    #[test]
    fn the_approval_text_is_cut_to_what_fits_on_a_screen() {
        let huge = format!("Mode: x\nFile: {}", "y".repeat(1 << 20));
        let c = clip_what(&huge);
        assert!(c.chars().count() <= MAX_WHAT_CHARS + 1 && c.starts_with("Mode: x"));
        assert_eq!(clip_what("short"), "short");
    }

    #[test]
    fn a_window_title_cannot_hide_text_in_the_list() {
        let w = WindowInfo { id: 1, title: "Pay\u{E0041}\u{061C}ment".into(), app_id: "app\u{202E}".into() };
        let (title, sub) = window_row(&w);
        assert_eq!(title, "Pay\\u{e0041}\\u{61c}ment");
        assert!(sub.contains("app\\u{202e}"), "{sub}");
        assert!(!title.chars().chain(sub.chars()).any(cast_core::text::is_unsafe_char));
    }

    #[test]
    fn a_sound_that_could_not_start_is_shown_while_the_video_records() {
        let mut m = ready();
        m.update(Msg::StartClicked);
        m.update(Msg::Started { at: Instant::now(), status: json!({"audio_error": "sound not recorded: no PipeWire"}) });
        assert_eq!(m.phase, Phase::Recording);
        assert_eq!(m.notice.as_deref(), Some("sound not recorded: no PipeWire"));
        let mut m = ready();
        m.update(Msg::StartClicked);
        m.update(Msg::Started { at: Instant::now(), status: json!({"audio_error": null}) });
        assert!(m.notice.is_none());
        // the scenes left out of the recording are said when it starts, after the sound's error, once
        let mut m = ready();
        m.start_note = Some("Fora desta gravação: Azul".into());
        m.update(Msg::StartClicked);
        m.update(Msg::Started { at: Instant::now(), status: json!({"audio_error": "sem som"}) });
        assert_eq!(m.notice.as_deref(), Some("sem som. Fora desta gravação: Azul"));
        assert!(m.start_note.is_none(), "said once");
    }

    #[test]
    fn a_failing_recording_goes_to_error_from_status_or_from_the_event() {
        let t0 = Instant::now();
        let mut m = ready();
        m.update(Msg::StartClicked);
        m.update(Msg::Started { at: t0, status: json!({}) });
        m.update(Msg::Status(json!({"recording": true, "fps": 30.0, "dropped": 1})));
        assert_eq!(m.stats.dropped, 1);
        m.update(Msg::Status(json!({"recording": true, "error": "disk full"})));
        assert_eq!(m.phase, Phase::Error("disk full".into()));
        assert!(m.started_at.is_none(), "the indicator goes off");
        let mut m = ready();
        m.update(Msg::StartClicked);
        m.update(Msg::Started { at: t0, status: json!({}) });
        m.update(Msg::RecordingFailed { path: "/a.mp4".into(), error: "I/O".into() });
        assert!(matches!(m.phase, Phase::Error(ref e) if e.contains("I/O") && e.contains("/a.mp4")));
        // a stale event while idle changes nothing
        let mut m = ready();
        m.update(Msg::RecordingFailed { path: "/a.mp4".into(), error: "x".into() });
        assert_eq!(m.phase, Phase::Idle);
    }

    #[test]
    fn losing_the_daemon_while_recording_is_an_error_and_while_idle_blocks_start() {
        let mut m = ready();
        m.update(Msg::StartClicked);
        m.update(Msg::Started { at: Instant::now(), status: json!({}) });
        m.update(Msg::DaemonUnavailable("connection refused".into()));
        assert!(matches!(m.phase, Phase::Error(_)));
        let mut m = ready();
        m.update(Msg::DaemonUnavailable("gone".into()));
        assert_eq!(m.phase, Phase::Idle);
        assert!(!m.can_start());
    }

    #[test]
    fn a_status_that_says_nothing_records_ends_the_recording_without_an_error() {
        let mut m = ready();
        m.update(Msg::StartClicked);
        m.update(Msg::Started { at: Instant::now(), status: json!({}) });
        m.update(Msg::Status(json!({"recording": false})));
        assert_eq!(m.phase, Phase::Idle);
        assert!(m.notice.is_some());
    }

    #[test]
    fn stopping_failures_are_errors() {
        let mut m = ready();
        m.update(Msg::StartClicked);
        m.update(Msg::Started { at: Instant::now(), status: json!({}) });
        m.update(Msg::StopClicked);
        m.update(Msg::StopFailed("could not finish the file".into()));
        assert_eq!(m.phase, Phase::Error("could not finish the file".into()));
    }

    #[test]
    fn profiles_only_set_engine_settings_and_the_params_are_what_the_daemon_accepts() {
        let cfg = |p: Profile| StartConfig {
            source: Source::Monitor { connector: "DP-1".into() },
            path: "/home/x/Videos/a.mp4".into(),
            preset: p.preset(),
            scene: None,
        };
        assert_eq!(Profile::Gamer.preset().fps, 60);
        assert!(!Profile::Podcast.preset().desktop_audio && Profile::Podcast.preset().mic);
        for p in Profile::ALL {
            let o = cast_engine::rpc::parse_start(&cfg(p).to_params()).unwrap_or_else(|e| panic!("{p:?}: {e:?}"));
            assert_eq!(o.fps, p.preset().fps);
            assert_eq!(o.bitrate_kbps, p.preset().bitrate_kbps);
            assert_eq!(o.desktop_audio == Some(cast_engine::AudioChoice::Default), p.preset().desktop_audio);
            assert_eq!(o.mic == Some(cast_engine::AudioChoice::Default), p.preset().mic);
            assert_eq!(o.cursor, p.preset().cursor);
            assert_eq!(o.replay_s, if p.preset().replay { REPLAY_S } else { 0 }, "the engine keeps the replay buffer the app asks for");
            assert!(!o.iso_audio);
        }
        // the pointer can be left out of the picture
        let mut hidden = cfg(Profile::Work);
        hidden.preset.cursor = false;
        assert!(!cast_engine::rpc::parse_start(&hidden.to_params()).unwrap().cursor);
        let w = StartConfig { source: Source::Window { id: 7 }, ..cfg(Profile::Work) };
        assert!(cast_engine::rpc::parse_start(&w.to_params()).is_ok());
    }

    #[test]
    fn sources_and_stats_are_read_from_the_daemons_json() {
        let l = SourceList::from_json(
            &json!({"monitors": [{"connector": "DP-1", "name": "Dell", "width": 1920, "height": 1080, "refresh_hz": 60.0}], "windows": [{"id": 3, "title": "Editor", "app_id": "gedit"}, {"nope": 1}]}),
        );
        assert_eq!(l.monitors.len(), 1);
        assert_eq!(l.windows, vec![WindowInfo { id: 3, title: "Editor".into(), app_id: "gedit".into() }]);
        assert!(SourceList::from_json(&json!({})).is_empty());
        let s = Stats::from_json(&json!({"fps": 29.5, "cpu_percent": 4.0, "gpu_percent": 31, "zero_copy": true}));
        assert_eq!((s.fps, s.gpu_percent, s.zero_copy), (29.5, Some(31), true));
    }

    #[test]
    fn the_preview_never_pretends_a_picture_exists_and_says_why_capture_fails() {
        let mut m = Model::default();
        assert!(m.preview().title.contains("Starting") || m.preview().title.contains("Iniciando"));
        m.update(Msg::DaemonReady);
        m.update(Msg::Sources(Err("no ScreenCast service on the bus".into())));
        let p = m.preview();
        assert!(p.body.contains("no ScreenCast service on the bus"), "the real reason is shown: {p:?}");
        assert!(!p.body.is_empty());
        m.update(Msg::Sources(Ok(SourceList::default())));
        assert_ne!(m.preview().body, "", "an empty list is said, not hidden");
        m.update(Msg::Sources(Ok(SourceList {
            monitors: vec![MonitorInfo { connector: "DP-1".into(), name: String::new(), width: 1, height: 1, refresh_hz: 60.0 }],
            windows: vec![],
            cameras: vec![],
        })));
        m.update(Msg::StartClicked);
        m.update(Msg::Started { at: Instant::now(), status: json!({"width": 1920, "height": 1080, "encoder": "nvenc"}) });
        let p = m.preview();
        assert!(p.body.contains("1920×1080") && p.body.contains("nvenc"), "{p:?}");
        let mut gone = Model::default();
        gone.update(Msg::DaemonUnavailable("connection refused".into()));
        assert!(gone.preview().body.contains("connection refused"));
    }

    #[test]
    fn a_working_sources_call_means_the_daemon_is_there() {
        let mut m = Model::default();
        m.update(Msg::DaemonUnavailable("x".into()));
        m.update(Msg::Sources(Ok(SourceList::default())));
        assert_eq!(m.daemon, DaemonState::Ready);
    }

    #[test]
    fn the_timer_format() {
        assert_eq!(format_timer(0), "00:00");
        assert_eq!(format_timer(75), "01:15");
        assert_eq!(format_timer(3725), "01:02:05");
    }
}
