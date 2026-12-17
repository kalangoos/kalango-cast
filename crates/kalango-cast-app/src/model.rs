//! The app's view-model: a pure state machine (no GTK, no sockets) that the window renders and the workers feed.
//!
//! The recording's phases are `Idle → Starting → AwaitingConsent → Starting → Recording → Stopping → Idle`, with
//! `Error` reachable from any of them. [`Model::update`] takes a [`Msg`] (what the person or the daemon did) and
//! returns the [`Effect`]s the shell must run (socket calls); it never does I/O itself, so it is tested alone.

use std::time::{Duration, Instant};

use cast_core::i18n::n_;
use cast_core::{tr, trf, Source};
use serde_json::{json, Value};

/// What comes from a recording's microphone, as the service says (`mic_signal`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum MicSignal {
    #[default]
    Sound,
    /// Nothing at all (none there, unplugged).
    Nothing,
    /// Only pure silence (muted in the system).
    Silence,
}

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
    /// What is captured, on lines of its own that the dialog keeps in view (a service that is not ours may not say).
    pub facts: Option<RequestFacts>,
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

/// The most requests the window keeps for the person (the daemon holds one at a time).
pub const MAX_REQUESTS: usize = 4;

/// How long the daemon keeps a request for the person when it does not say (`cast_engine::rpc`'s default).
const DEFAULT_TTL: Duration = Duration::from_secs(120);

/// How often our held request is asked again while the person decides on the daemon's terminal.
pub const ASK_AGAIN_EVERY: Duration = Duration::from_secs(2);

/// How long "Allow" stays off once a request is on the screen.
pub const ALLOW_AFTER: Duration = Duration::from_secs(1);

/// How long "Allow" stays off for a new request that comes where another one was withdrawn or replaced shortly before
/// (marked "new request": the person may be about to click on what they were reading).
pub const ALLOW_AFTER_NEW: Duration = Duration::from_secs(3);

/// A request shown within this time of the one on the screen being withdrawn, replaced or expired is marked new.
pub const NEW_MARK_WINDOW: Duration = Duration::from_secs(30);

/// What the consent dialog's buttons may do (see [`Model::dialog_keys`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DialogKeys {
    /// "Allow" can be pressed.
    pub allow: bool,
    /// "Deny" can be pressed (not while an answer is on its way).
    pub deny: bool,
    /// "Allow" is the dialog's default (Enter) and has the focus; otherwise "Deny" has the focus.
    pub allow_is_default: bool,
}

/// The short facts of a request (as the service escaped them): the dialog shows them on lines of their own, always in
/// view, whatever the length of the full description below.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct RequestFacts {
    /// Who asks (the executable and pid the service sees at the other end of the connection).
    pub program: String,
    pub source: String,
    pub desktop_audio: String,
    pub mic: String,
    /// The programs whose sound is recorded, each on a track of its own (empty: none).
    pub app_audio: String,
    /// The media files whose sound is recorded, each shown whole (empty: none).
    pub media_audio: Vec<String>,
    /// The whole destination (the folder and the file).
    pub file: String,
    /// The sounds also in files of their own, when asked (empty otherwise).
    pub iso_audio: String,
    /// The last seconds kept in memory, when asked (empty otherwise).
    pub replay: String,
    /// The service says the request came from this window (by the connection's identity): never "another program".
    pub window: bool,
    /// For how long the service may allow it beyond this request ("this session"; "always" for this window only): the
    /// dialog offers just these, besides "only now".
    pub scopes: Vec<Scope>,
    /// Why it may be allowed only for this request, when so (the service's words).
    pub grant_note: String,
}

/// For how long an approval is: this request only, the program for the service's session, or always.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Scope {
    #[default]
    Once,
    Session,
    Always,
}

impl Scope {
    /// Its word for the service.
    pub fn word(self) -> &'static str {
        match self {
            Scope::Once => "once",
            Scope::Session => "session",
            Scope::Always => "always",
        }
    }
}

/// A program the person allowed for longer, as the service lists it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct GrantRow {
    /// What removes it.
    pub key: String,
    /// "session" or "always".
    pub scope: String,
    /// Kalango Cast's own window.
    pub window: bool,
    /// Kalango Cast's sound meters (they show the levels; nothing is recorded).
    pub levels: bool,
    /// The program's process (none for the window).
    pub pid: Option<u32>,
    /// The program's executable (empty for the window).
    pub path: String,
    pub mic: bool,
    pub sound: bool,
    /// The programs and media files whose sound it may capture.
    pub others: Vec<String>,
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
    /// Starts empty: the frame rate and the bitrate are the person's (Settings), the sounds what the person last left on
    /// the Studio's switches with it.
    Custom,
}

impl Profile {
    pub const ALL: [Profile; 4] = [Profile::Gamer, Profile::Work, Profile::Podcast, Profile::Custom];

    /// The English source string (translate with `tr` when shown).
    pub fn title(self) -> &'static str {
        match self {
            Profile::Gamer => n_("Gamer"),
            Profile::Work => n_("Work"),
            Profile::Podcast => n_("Podcast"),
            Profile::Custom => n_("Custom"),
        }
    }

    pub fn blurb(self) -> &'static str {
        match self {
            Profile::Gamer => n_("Smooth motion for games: 60 fps, high bitrate, computer sound and voice chat."),
            Profile::Work => n_("Lessons and presentations: 30 fps, lighter file, computer sound and microphone."),
            Profile::Podcast => n_("Voice first: 30 fps, small file, microphone only."),
            Profile::Custom => {
                n_("Starts empty: you set everything. The frame rate and the bitrate are in Settings; the sound is what you leave on the Studio.")
            }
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
            Profile::Custom => {
                let c = crate::settings::custom_profile();
                Preset { fps: c.fps, bitrate_kbps: c.kbps, desktop_audio: c.desktop_audio, mic: c.mic, cursor: true, iso_audio: false, replay: false }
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
    /// Muted from its first sample (the panic key pressed while it waited to start).
    pub muted: bool,
    /// The programs whose sound is recorded, each on a track of its own.
    pub app_audio: Vec<cast_capture::AppSound>,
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
        if !self.app_audio.is_empty() {
            v["app_audio"] = serde_json::to_value(&self.app_audio).unwrap_or(Value::Null);
        }
        if let Some(sc) = &self.scene {
            v["scene"] = sc["scene"].clone();
            v["collection"] = sc["collection"].clone();
            // the formats recorded at once (16:9, and 9:16 or 1:1 when the collection makes them)
            if let Some(f) = sc.get("formats") {
                v["formats"] = f.clone();
            }
        }
        if self.muted {
            v["muted"] = json!({"desktop": true, "mic": true});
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
    /// Seconds the recording's replay buffer keeps (0: it has none: nothing to save as a clip).
    pub replay_s: u32,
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
            replay_s: v["replay_s"].as_u64().map_or(0, |s| s.min(u64::from(u32::MAX)) as u32),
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
// (a request with its facts is the large one: a handful a minute at most, moved once into the model)
#[allow(clippy::large_enum_variant)]
pub enum Msg {
    DaemonReady,
    DaemonUnavailable(String),
    /// The service this app started is gone (it exited or was killed: the app saw its process end), with how.
    ServiceExited(String),
    Sources(Result<SourceList, String>),
    SelectProfile(Profile),
    StartClicked,
    /// Record pressed when it cannot start: said why.
    StartRefused,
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
        /// How long a request held for the person stays valid, as the daemon says.
        expires_in: Option<Duration>,
    },
    /// The daemon's answer to a scene switch.
    SceneSwitched(Result<(), String>),
    /// The service's answer, come at `at`, to muting or unmuting the recording's sounds (the panic key, the Mixer's Mute):
    /// what is muted now (the computer's sound, the microphone), or why not.
    Muted {
        at: Instant,
        muted: Result<(bool, bool), String>,
    },
    /// The service's answer to a call about what is hidden of the screens (`privacy.*`).
    Privacy(Result<serde_json::Value, String>),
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
    /// A page with sound meters is on screen, for these sounds (the microphone, the computer's): whether a grant lets
    /// them be read is asked of the service (nobody else is asked).
    LevelsWanted {
        mic: bool,
        sound: bool,
    },
    /// The service's word on [`Msg::LevelsWanted`]: whether a grant lets the meters read these sounds.
    LevelsChecked {
        mic: bool,
        sound: bool,
        allowed: bool,
    },
    /// The person pressed "Show levels": the service asks them, in the same dialog as a recording's.
    LevelsClicked {
        mic: bool,
        sound: bool,
    },
    /// The meters may read the sounds asked for, for this long ("once", "session", "always").
    LevelsAllowed {
        scope: String,
    },
    LevelsFailed {
        code: i64,
        message: String,
        request_id: Option<String>,
    },
    /// The meters' page left the screen: what was allowed "only now" ends with it.
    LevelsHidden,

    /// The daemon pushed a consent request to us, its registered handler.
    ConsentRequested(ConsentRequest),
    /// The daemon replaced a held request with a different one before it was answered.
    ConsentSuperseded {
        request_id: String,
        at: Instant,
    },
    /// We could not register as the consent handler (the code then goes to the daemon's terminal).
    HandlerUnavailable(String),
    /// We are the registered consent handler.
    HandlerRegistered,
    /// Another Kalango Cast window is this service's consent handler: its requests, ours included, go to that window.
    HandlerElsewhere(String),
    /// "Allow" pressed at `at` on the request whose id this is (the one the dialog showed).
    Allow {
        request_id: String,
        at: Instant,
    },
    /// Record pressed by hand in this window (a real click or key, or its shortcut): [`Msg::StartClicked`], and the start
    /// says so (see [`Effect::StartRecordingByHand`]).
    StartByHand,
    /// "For how long" chosen on the request whose id this is (the one the dialog showed).
    ScopeChosen {
        request_id: String,
        scope: Scope,
    },
    /// The list of the programs allowed for longer is wanted (the page that shows it is on the screen, or it changed).
    GrantsWanted,
    /// The service's list (or why it could not be had).
    GrantsListed(Result<Vec<GrantRow>, String>),
    /// "Remove" on the grant named this.
    RevokeGrant(String),
    /// The service's answer to a removal.
    Revoked(Result<(), String>),
    /// The service allowed a recording without asking (a program the person allowed for longer): who, and the scope.
    AutoApproved {
        program: String,
        scope: String,
    },
    /// "Deny" (or Esc, or closing the dialog) on the request whose id this is (the one the dialog showed).
    Deny(String),
    /// "Deny and do not ask again" on another program's request whose id this is: that program is not asked again
    /// while the service runs. Like "Allow", only once the dialog is armed.
    DenyAndBlock {
        request_id: String,
        at: Instant,
    },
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
    /// The stop was answered before the file was finished on disk (a disk that has not confirmed it yet): it is being
    /// finished, and the service's event says when it really ends.
    Finishing {
        path: String,
    },
    Status(Value),
    /// A clip of the replay buffer was asked (the card's button, or F9: the same button).
    ClipAsked,
    /// What the service answered to it: the clip (done, or still being finished on disk), or why not.
    ClipAnswered(Result<crate::iso::Clip, (Option<u64>, String)>),
    /// How a clip ended, in the service's word (its event, or its status): which (its id; an older service gives none,
    /// then its path names it), where it went, saved (its length), or why not.
    ClipEnded {
        id: Option<u64>,
        path: String,
        said: Result<Option<f64>, String>,
    },
    /// The service went away, or forgot the clip, before it said how it ended.
    ClipUnknown {
        id: Option<u64>,
        path: String,
    },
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
    /// The banner's button: "Entendi" for an error, "Parar o serviço" for a service that stopped answering long ago.
    BannerAction(Instant),
    /// A banner's "×": the notice, or the last "Saved", is put away.
    CloseNotice,
    CloseSaved,
    /// A recording was renamed (After recording's "Rename", or its undo): the last "Saved" names it as it is now.
    Renamed {
        from: String,
        to: String,
    },
    /// The service is there (it took the connection) but did not answer in time, at that moment: nothing is taken for
    /// stopped.
    ServiceSilent {
        why: String,
        at: Instant,
    },
    /// The service said on the connection checked to be it that a recording started (ours or another program's).
    ServiceRecording {
        path: String,
        at: Instant,
    },
    /// The service said a recording stopped (its file finished on disk), and how long it plays.
    ServiceStopped {
        path: String,
        duration_s: Option<f64>,
    },
    /// A call reached another process at the service's socket, not the service: it was refused, and nothing changes
    /// but the warning (what is recording is known from the service's own word).
    Impostor(String),
}

/// How a clip ended, in the service's word: its id (none from an older service), where it went, and how.
pub type ClipEnd = (Option<u64>, String, Result<Option<f64>, String>);

/// What the shell must do after an update.
#[derive(Clone, Debug, PartialEq)]
pub enum Effect {
    StartRecording,
    StartPreview,
    /// `levels.allow`, the person asked (`ask`: they pressed "Show levels") or not (a grant is looked for only).
    AskLevels {
        mic: bool,
        sound: bool,
        ask: bool,
    },
    /// The same, for a start the person made by hand in this window (a real click or key on Record, or its shortcut):
    /// the service is told so, and only such a start may use this window's "always". Carried by this start alone.
    StartRecordingByHand,
    /// `record.replay`: the answer comes as [`Msg::ClipAnswered`].
    SaveReplay,
    /// Follows a clip being finished on disk through the service's status (its event may not reach this window): its
    /// word comes as [`Msg::ClipEnded`] or [`Msg::ClipUnknown`].
    FollowClip {
        id: Option<u64>,
        path: String,
    },
    /// `record.start` again for our held request (named by this id), to start once the person allows it on the
    /// daemon's terminal (we are not its consent handler).
    AskAgain(String),
    Approve(String),
    /// Approve the request whose code this is, and allow its program for longer.
    ApproveFor(String, Scope),
    /// Ask the service for the programs allowed for longer (the answer comes as [`Msg::GrantsListed`]).
    ListGrants,
    /// Remove the grant named this (the answer comes as [`Msg::Revoked`]).
    Revoke(String),
    Deny(String),
    /// Deny, and the program that asked is not asked again while the service runs.
    DenyAndBlock(String),
    StopRecording,
    /// Withdraws a request of this window's that it no longer waits for (`consent.cancel`).
    Cancel(String),
    /// Stops the app's own service by force (it stopped answering for long): SIGTERM, then SIGKILL.
    KillService,
    /// A recording this app made ended and its file is finished on disk, at this path ("Automático ao terminar").
    RecordingSaved(String),
}

/// Whether a message is the app's own service's process seen gone.
#[derive(Clone, Copy, PartialEq)]
enum MsgKind {
    Exited,
    Other,
}

/// After how long without an answer the window offers to stop the app's own service.
pub const KILL_OFFER_AFTER: Duration = Duration::from_secs(20);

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
    /// We are the daemon's registered consent handler (its requests come to us).
    pub handler: bool,
    /// Another Kalango Cast window is (our requests are allowed in its dialog, not on a terminal).
    pub handler_elsewhere: bool,
    /// How long our held request stays valid, as the daemon said.
    pub own_expires_in: Option<Duration>,
    /// When to ask again for our held request (see [`Effect::AskAgain`]).
    pub next_ask: Option<Instant>,
    /// The request the dialog put on the screen, and when (see [`Model::dialog_keys`]).
    pub shown: Option<(String, Instant)>,
    /// The request on the screen is marked new (it came where another was withdrawn shortly before).
    pub shown_new: bool,
    /// When a request on the screen was last taken away before the person answered (withdrawn, replaced, expired).
    pub withdrawn_at: Option<Instant>,
    pub stats: Stats,
    pub started_at: Option<Instant>,
    /// A one-line result of the last action that asks for attention (denied, expired, a problem at the end...), shown
    /// until the next start.
    pub notice: Option<String>,
    /// "For how long" chosen in the dialog, for the request whose id this is (a new request starts at "only now").
    pub scope_choice: Option<(String, Scope)>,
    /// The programs allowed for longer, as the service last listed them.
    pub grants: Vec<GrantRow>,
    /// Why the list could not be had, or a removal failed (the service's words).
    pub grants_note: Option<String>,
    /// Counts every change of the list (the page draws it again when this changes).
    pub grants_version: u64,
    /// The last recording's "Saved …": a result that went well, shown as done (never as attention), until the next start
    /// or a notice.
    pub saved: Option<String>,
    /// The file that "Saved" speaks of (shown in the person's file manager from the banner).
    pub saved_path: Option<String>,
    /// What the service itself says it is recording (on the connection checked to be it): the indicator follows it,
    /// whatever any other reply said.
    pub service_recording: Option<(String, Instant)>,
    /// Our recordings stopped whose files the service is still finishing on disk (the stop was answered first): the
    /// service's event says when each really ends, or fails.
    pub finishing: Vec<String>,
    /// Those of `finishing` that this app recorded (not another program's it stopped): the end of each is told to the
    /// shell ([`Effect::RecordingSaved`]).
    pub finishing_own: Vec<String>,
    /// Since when the service has not answered (it is there: a recording it holds goes on), and why.
    pub silent: Option<(Instant, String)>,
    /// How many status questions in a row went unanswered (the next waits longer).
    pub silent_polls: u32,
    /// The window started this service (it may stop it by force).
    pub service_is_ours: bool,
    /// The person asked to stop the service that did not answer: its end is that, not a failure.
    pub stopping_service: bool,
    /// When the status being answered was asked (the window sets it as it asks).
    pub status_asked: Option<Instant>,
    /// The notice says the service is gone or being looked for (it goes when a service answers again).
    pub service_notice: bool,
    /// The file the service stopped by force was recording (said again, without "being started again", once a new
    /// service answers).
    pub stopped_file: Option<String>,
    /// What the recording in progress captures, as its status says: (the computer's sound, the microphone).
    pub capture_now: Option<(bool, bool)>,
    /// What the recording in progress has muted (the computer's sound, the microphone): silence goes in their place.
    pub muted_now: (bool, bool),
    /// What comes from the recording's microphone, as its status says ("On" says only that it was asked for).
    pub mic_signal: MicSignal,
    /// When the service last answered a mute: a status asked before it knows nothing of it.
    pub muted_at: Option<Instant>,
    /// What the replay card says of the last clip asked (the button and F9 say the same, in the banner too).
    pub clip_note: Option<String>,
    /// A clip is being asked (its answer is not in yet).
    pub clip_asking: bool,
    /// Our clips the service still finishes on disk (their ids, and the path the answer gave): its word (event or
    /// status) says when each ends, named by the id (round 37: a clip renamed on its way was never heard of again).
    pub clips_finishing: Vec<(Option<u64>, String)>,
    /// How recent clips ended in the service's word (heard, maybe, before the answer that names them): their ids, where
    /// they went, and how.
    pub clips_ended: Vec<ClipEnd>,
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
    /// The sound meters' own permission (the person's answer to "Show levels").
    pub levels: LevelsPhase,
    /// The sounds it was asked for (the microphone, the computer's).
    pub levels_sounds: (bool, bool),
    /// For how long the person allowed them ("once" ends when their page leaves the screen).
    pub levels_scope: Option<String>,
    /// The id the daemon gave our own `levels.allow` when it held it for the person.
    pub own_levels_request: Option<String>,
    /// When we started waiting for the person's answer to it.
    pub levels_since: Option<Instant>,
    /// The sounds a grant lets the meters read (the meters' own, or one to record them), as the service said last.
    pub levels_granted: (bool, bool),
    /// The sources of the scene recording that were lost and not captured again (the recording goes on without them):
    /// the engine's source and what the person reads for it. Emptied as the engine's list empties.
    pub lost: Vec<(Value, String)>,
    /// Why some of them cannot come back by themselves (a camera plugged again is a new device: it needs a new
    /// approval), as the engine says it, by source.
    pub lost_why: Vec<(Value, String)>,
    /// What the last "Relink" found (said under the lost sources until the list changes).
    pub relink_said: Option<String>,
    /// The sources on the air that send no picture now, as the engine says (F11: the picture stopped and nothing said
    /// it): the engine's source, what the person reads for it, the seconds without anything, and whether none came at
    /// all. Emptied as the engine's list empties.
    pub stalled: Vec<Stalled>,
    /// The notice when it says something went well ("Saved…", a source back): shown as done, not as a warning (any
    /// other notice put in its place is not this text any more).
    pub done_text: Option<String>,
}

/// What the window asks the service's permission for: each kind goes through the same dialog, as the window's own.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Asked {
    Recording,
    Preview,
    /// The sound meters' levels ("Show levels").
    Levels,
}

impl Asked {
    pub const ALL: [Asked; 3] = [Asked::Recording, Asked::Preview, Asked::Levels];
}

/// Where the window's ask of one kind is.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Waiting<'a> {
    /// Not asked (or given up).
    No,
    /// Sent, its reply not in yet: a request of the window's that comes now may be it.
    OnItsWay,
    /// Held for the person under this id (none: the reply did not say which).
    Held(Option<&'a str>),
}

/// The sound meters' permission: `Off → Asking → AwaitingConsent → Asking → On`; "only now" ends when their page
/// leaves the screen, and any of it when the service goes (its grants go with it).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum LevelsPhase {
    Off,
    Asking,
    AwaitingConsent,
    On,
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
            handler: false,
            handler_elsewhere: false,
            own_expires_in: None,
            next_ask: None,
            shown: None,
            shown_new: false,
            withdrawn_at: None,
            stats: Stats::default(),
            started_at: None,
            notice: None,
            start_note: None,
            preview: PreviewPhase::Off,
            preview_again: false,
            own_preview_request: None,
            held: Vec::new(),
            preview_since: None,
            levels: LevelsPhase::Off,
            levels_sounds: (false, false),
            levels_scope: None,
            own_levels_request: None,
            levels_since: None,
            levels_granted: (false, false),
            lost: Vec::new(),
            lost_why: Vec::new(),
            relink_said: None,
            stalled: Vec::new(),
            done_text: None,
            scope_choice: None,
            grants: Vec::new(),
            grants_note: None,
            grants_version: 0,
            saved: None,
            saved_path: None,
            service_recording: None,
            finishing: Vec::new(),
            finishing_own: Vec::new(),
            clip_note: None,
            clip_asking: false,
            clips_finishing: Vec::new(),
            clips_ended: Vec::new(),
            silent: None,
            silent_polls: 0,
            service_is_ours: false,
            stopping_service: false,
            status_asked: None,
            service_notice: false,
            stopped_file: None,
            capture_now: None,
            muted_now: (false, false),
            mic_signal: MicSignal::Sound,
            muted_at: None,
        }
    }
}

/// What the Studio says of sources the recording had lost that are back in it.
/// A source on the air that sends no picture ([`Model::stalled`]).
#[derive(Clone, Debug, PartialEq)]
pub struct Stalled {
    pub source: Value,
    pub name: String,
    pub still_s: u64,
    pub never: bool,
}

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

    /// Our recording keeps a replay buffer, as the service says (R08: a clip is offered only then; before its first
    /// status, not known: not offered).
    pub fn has_replay(&self) -> bool {
        self.is_recording() && self.stats.replay_s > 0
    }

    /// The person can change what is recorded only while nothing is starting or running.
    pub fn can_configure(&self) -> bool {
        matches!(self.phase, Phase::Idle | Phase::Error(_))
    }

    /// What records now, for the panic key: this window's recording, or any other the service says runs.
    pub fn panic_stage(&self) -> crate::panic_key::Stage {
        use crate::panic_key::Stage;
        match self.phase {
            Phase::Recording | Phase::Stopping => Stage::Own,
            // (the service says a recording started before it answers the start: it is most likely this one)
            Phase::Starting => Stage::Starting,
            _ if self.service_recording.is_some() || self.capture_now.is_some() => Stage::Other,
            Phase::AwaitingConsent => Stage::Starting,
            Phase::Idle | Phase::Error(_) => Stage::Nothing,
        }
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
            // a recording the service says runs, which this window did not start (or lost track of)
            _ => self.service_recording.as_ref().map_or(0, |(_, at)| now.saturating_duration_since(*at).as_secs()),
        }
    }

    /// What the indicator says, and whether its red dot and timer show: whenever something records, ours, or anything
    /// the service itself says it is recording.
    pub fn indicator(&self) -> (&'static str, bool) {
        let recording = matches!(self.phase, Phase::Recording | Phase::Stopping) || self.service_recording.is_some();
        if self.silent.is_some() && recording {
            return if self.paused() {
                (tr("PAUSED · the service is not answering…"), true)
            } else {
                (tr("REC · the service is not answering…"), true)
            };
        }
        match &self.phase {
            Phase::Recording if self.stats.paused => (tr("PAUSED"), true),
            Phase::Recording => (tr("REC"), true),
            Phase::Stopping => (tr("Finishing the file…"), true),
            _ if self.service_recording.is_some() => (tr("REC · the service is recording"), true),
            Phase::Starting => (tr("Starting…"), false),
            Phase::AwaitingConsent => (tr("Waiting for your permission"), false),
            Phase::Error(_) => (tr("Stopped with an error"), false),
            // (never "Ready" without a service that answers: V02; the same words as the service's chip)
            Phase::Idle => match &self.daemon {
                DaemonState::Unavailable(_) => (tr("Service unavailable"), false),
                DaemonState::Connecting => (tr("Service starting…"), false),
                DaemonState::Ready if self.silent.is_some() => (tr("Service not answering"), false),
                DaemonState::Ready => (tr("Ready"), false),
            },
        }
    }

    /// Why Record cannot start now, said when it is pressed anyway (V02: it was off, with no word): none when it can.
    pub fn start_blocker(&self) -> Option<String> {
        if self.can_start() || !self.can_configure() {
            return None;
        }
        Some(match (&self.daemon, &self.capture) {
            (DaemonState::Unavailable(why), _) => trf("the recording service is not available ({why})", &[("why", why.clone())]),
            (DaemonState::Connecting, _) => tr("the recording service is still starting").to_string(),
            (_, _) if self.silent.is_some() => tr("the recording service is not answering").to_string(),
            (_, CaptureState::Unknown) => tr("whether this session can be captured is still being checked").to_string(),
            (_, CaptureState::Unavailable(why)) => trf("capture is not available in this session ({why})", &[("why", why.clone())]),
            (_, CaptureState::Available) => tr("nothing is offered to record").to_string(),
        })
    }

    /// Our recording is paused (nothing is captured now).
    pub fn paused(&self) -> bool {
        self.phase == Phase::Recording && self.stats.paused
    }

    /// The Stop button can be pressed: our recording, or one the service says runs (the person may always stop it).
    pub fn can_stop(&self) -> bool {
        self.phase == Phase::Recording
            || (self.service_recording.is_some() && !matches!(self.phase, Phase::Stopping | Phase::Starting))
            // a stop the silent service has not answered yet: pressed again, asked again
            || (self.phase == Phase::Stopping && self.silent.is_some())
    }

    /// How long until the status is asked again: at once while the service answers; while it does not, 1, 2, 4, then
    /// 8 s between questions.
    pub fn status_wait(&self) -> Duration {
        if self.silent.is_none() {
            return Duration::ZERO;
        }
        Duration::from_secs(1 << self.silent_polls.saturating_sub(1).min(3))
    }

    /// The window offers to stop its own service by force: it has not answered for [`KILL_OFFER_AFTER`] while
    /// something records.
    pub fn offers_kill(&self, now: Instant) -> bool {
        self.service_is_ours && self.indicator().1 && self.silent.as_ref().is_some_and(|(t, _)| now.saturating_duration_since(*t) >= KILL_OFFER_AFTER)
    }

    /// What the banner says of a service that stopped answering (none while it answers).
    pub fn silence_text(&self, now: Instant) -> Option<String> {
        let (since, why) = self.silent.as_ref().filter(|_| self.indicator().1)?;
        let secs = now.saturating_duration_since(*since).as_secs().to_string();
        // (that it did not answer in time is what "has not answered" says: the reason only when it is another)
        if why == tr("the recording service did not answer in time") {
            return Some(if self.offers_kill(now) {
                trf(
                    "The recording service has not answered for {s} s. The recording may still be going on. You can stop the service: what was recorded up to its last saved piece is kept and finished on the Recording page.",
                    &[("s", secs)],
                )
            } else {
                trf("The recording service has not answered for {s} s. The recording is not taken for stopped: it is asked again.", &[("s", secs)])
            });
        }
        Some(if self.offers_kill(now) {
            trf(
                "The recording service has not answered for {s} s ({why}). The recording may still be going on. You can stop the service: what was recorded up to its last saved piece is kept and finished on the Recording page.",
                &[("s", secs), ("why", why.clone())],
            )
        } else {
            trf(
                "The recording service has not answered for {s} s ({why}). The recording is not taken for stopped: it is asked again.",
                &[("s", secs), ("why", why.clone())],
            )
        })
    }

    /// Whether the window must tell the model the time ([`Msg::Tick`]): a request waits for the person (the window's
    /// own, of any kind, or another program's) or one of the window's asks waits for its request, so that one that
    /// expires leaves the screen and the ask it was for ends.
    pub fn wants_ticks(&self) -> bool {
        !self.requests.is_empty() || Asked::ALL.into_iter().any(|k| self.waiting(k) != Waiting::No)
    }

    /// Which of the window's own asks the request `id` is: the one held for the person under that id (None: another
    /// program's, or one no ask waits for).
    pub fn own_kind(&self, id: &str) -> Option<Asked> {
        Asked::ALL.into_iter().find(|k| self.waiting(*k) == Waiting::Held(Some(id)))
    }

    /// The request the dialog shows, and whether it is our own start (true) or another program's (false). Ours only
    /// when its id is the one the daemon gave our `record.start`; everything else is labelled as another program's,
    /// with the daemon's exact lines. Nothing is shown while our own start is in flight (its id is not known yet), or
    /// while recording.
    pub fn consent_dialog(&self) -> Option<(&ConsentRequest, bool)> {
        if matches!(self.phase, Phase::Starting | Phase::Recording | Phase::Stopping) {
            return None;
        }
        // ours: an id one of our asks was given (each kind's: the recording's, the preview's), and (when the service says
        // who asked) the service says it was this window
        let ours = |r: &ConsentRequest| r.facts.as_ref().is_none_or(|f| f.window);
        Asked::ALL
            .into_iter()
            .find_map(|k| match self.waiting(k) {
                Waiting::Held(Some(id)) => self.requests.iter().find(|r| r.request_id == id && ours(r)),
                _ => None,
            })
            .map(|r| (r, true))
            .or_else(|| self.requests.iter().find(|r| !self.held.contains(&r.request_id)).map(|r| (r, false)))
    }

    /// Where the window's ask of `kind` is.
    fn waiting(&self, kind: Asked) -> Waiting<'_> {
        match kind {
            Asked::Recording => match self.phase {
                Phase::Starting => Waiting::OnItsWay,
                Phase::AwaitingConsent => Waiting::Held(self.own_request.as_deref()),
                _ => Waiting::No,
            },
            Asked::Preview => match self.preview {
                PreviewPhase::Asking => Waiting::OnItsWay,
                PreviewPhase::AwaitingConsent => Waiting::Held(self.own_preview_request.as_deref()),
                PreviewPhase::Off | PreviewPhase::On => Waiting::No,
            },
            Asked::Levels => match self.levels {
                LevelsPhase::Asking => Waiting::OnItsWay,
                LevelsPhase::AwaitingConsent => Waiting::Held(self.own_levels_request.as_deref()),
                LevelsPhase::Off | LevelsPhase::On => Waiting::No,
            },
        }
    }

    /// The sounds the sound meters may read now (the microphone, the computer's): those a grant lets them read (their
    /// own, or one to record them), those the person allowed with "Show levels", and, while a recording the person allowed
    /// runs, both (it captures them already). Nothing else: a meter never opens a sound before, and a preview is no
    /// permission for them (it shows the picture without sound, as its dialog says).
    pub fn levels_allowed(&self) -> (bool, bool) {
        if matches!(self.phase, Phase::Recording | Phase::Stopping) {
            return (true, true);
        }
        let (mut mic, mut sound) = self.levels_granted;
        if self.levels == LevelsPhase::On {
            mic |= self.levels_sounds.0;
            sound |= self.levels_sounds.1;
        }
        (mic, sound)
    }

    /// Whether the meters may read `mic` and `sound` (each one wanted).
    fn levels_cover(&self, mic: bool, sound: bool) -> bool {
        let (m, s) = self.levels_allowed();
        (m || !mic) && (s || !sound)
    }

    fn levels_off(&mut self) {
        self.levels = LevelsPhase::Off;
        self.levels_scope = None;
        self.own_levels_request = None;
        self.levels_since = None;
    }

    /// Whether `id` is the request of our own "Show levels", still waiting.
    fn is_own_levels(&self, id: &str) -> bool {
        self.levels == LevelsPhase::AwaitingConsent && self.own_levels_request.as_deref() == Some(id)
    }

    /// Whether some ask of the window's waits for the request `id`: one on its way (its reply may name it), or one held
    /// under that id (or under an id never said).
    fn waits_for(&self, id: &str) -> bool {
        Asked::ALL.into_iter().any(|k| match self.waiting(k) {
            Waiting::No => false,
            Waiting::OnItsWay | Waiting::Held(None) => true,
            Waiting::Held(Some(own)) => own == id,
        })
    }

    /// What comes from the microphone of the recording in progress, when it takes it now (not muted, not paused).
    pub fn mic_now(&self) -> MicSignal {
        if self.mic_taken() {
            self.mic_signal
        } else {
            MicSignal::Sound
        }
    }

    /// Whether the recording takes the microphone now (captured, not muted, not paused).
    fn mic_taken(&self) -> bool {
        self.capture_now.is_some_and(|c| c.1) && !self.muted_now.1 && !self.paused()
    }

    /// What the Studio says while the recording's microphone gives nothing (None: it does): a recording without the
    /// person's voice is never found out only afterwards.
    pub fn mic_text(&self) -> Option<String> {
        (self.mic_now() == MicSignal::Nothing).then(|| {
            tr("No sound is coming from the microphone: the recording has no voice. Check that it is connected and chosen as the system's input.")
                .to_string()
        })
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

    /// What the Studio says of the sources on the air that send no picture, while it records (None: all send): said at
    /// once, never found out after the recording (F1, F11).
    pub fn stalled_text(&self) -> Option<String> {
        if self.phase != Phase::Recording || self.stalled.is_empty() {
            return None;
        }
        let mut parts: Vec<String> = Vec::new();
        let never: Vec<&str> = self.stalled.iter().filter(|s| s.never).map(|s| s.name.as_str()).collect();
        let stopped: Vec<&Stalled> = self.stalled.iter().filter(|s| !s.never).collect();
        match never.as_slice() {
            [] => {}
            [one] => parts.push(sentence(trf(
                "{source} has sent no picture since the recording started, so it is not in the video. Check that it is still there: a screen on and unlocked, a window not minimised, a camera connected",
                &[("source", one.to_string())],
            ))),
            _ => parts.push(sentence(trf(
                "{sources} have sent no picture since the recording started, so they are not in the video. Check that they are still there: a screen on and unlocked, a window not minimised, a camera connected",
                &[("sources", never.join(", "))],
            ))),
        }
        match stopped.as_slice() {
            [] => {}
            [one] => parts.push(sentence(trf(
                "{source} has sent no new picture for {seconds} s: the recording keeps showing its last one. If something on it should be moving, its capture stopped (a screen turned off or locked, a window minimised): stop and record again",
                &[("source", one.name.clone()), ("seconds", one.still_s.to_string())],
            ))),
            _ => parts.push(sentence(trf(
                "{sources} have sent no new picture for a while: the recording keeps showing their last ones. If something on them should be moving, their capture stopped (a screen turned off or locked, a window minimised): stop and record again",
                &[("sources", stopped.iter().map(|s| s.name.as_str()).collect::<Vec<_>>().join(", "))],
            ))),
        }
        Some(parts.join(". ") + ".")
    }

    /// Whether the notice shown says something went well (a check, not a warning).
    pub fn notice_is_done(&self) -> bool {
        self.notice.is_some() && self.notice == self.done_text
    }

    /// The last "Saved" (`text`) and its file, or none.
    fn set_saved(&mut self, text: Option<String>, path: Option<&str>) {
        self.saved_path = text.as_ref().and(path).filter(|p| !p.is_empty()).map(str::to_string);
        self.saved = text;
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

    /// The dialog put request `request_id` on the screen at `at` (the window calls this each time it opens a dialog):
    /// every opening is a new showing, so "Allow" waits its second again, also for a request that was shown before.
    /// Whether it is marked new: it comes within [`NEW_MARK_WINDOW`] of the request on the screen being taken away before
    /// the person answered, and then "Allow" waits [`ALLOW_AFTER_NEW`].
    pub fn dialog_shown(&mut self, request_id: &str, at: Instant) -> bool {
        self.shown_new = self.withdrawn_at.is_some_and(|t| at.saturating_duration_since(t) < NEW_MARK_WINDOW);
        self.shown = Some((request_id.to_string(), at));
        self.shown_new
    }

    /// How long "Allow" stays off for the request on the screen.
    pub fn arming(&self) -> Duration {
        if self.shown_new {
            ALLOW_AFTER_NEW
        } else {
            ALLOW_AFTER
        }
    }

    /// The dialog was taken off the screen (the window calls this when it closes one).
    pub fn dialog_hidden(&mut self) {
        self.shown = None;
        self.shown_new = false;
    }

    /// A showing ends when the dialog no longer shows that request (answered, dropped, replaced, or hidden by the
    /// phase): shown again later, it is a new showing.
    fn forget_hidden_dialog(&mut self) {
        let showing = self.consent_dialog().map(|(r, _)| r.request_id.clone());
        if self.shown.as_ref().is_some_and(|(id, _)| Some(id) != showing.as_ref()) {
            self.shown = None;
        }
    }

    /// What the dialog's buttons may do at `now`; `None` when there is no dialog. "Allow" waits [`ALLOW_AFTER`] once
    /// the request is on the screen (a click or a key meant for what was there before never lands on it), and only our
    /// own start (the person just pressed Record) makes it the default and focused button: another program's request is
    /// allowed by a click on it, never by Enter; its dialog focuses "Deny".
    pub fn dialog_keys(&self, now: Instant) -> Option<DialogKeys> {
        let (req, own) = self.consent_dialog()?;
        let answering = self.approving.is_some();
        let on_screen_since = self.shown.as_ref().filter(|(id, _)| *id == req.request_id).map(|(_, at)| *at);
        let allow = !answering && on_screen_since.is_some_and(|at| now.saturating_duration_since(at) >= self.arming());
        Some(DialogKeys { allow, deny: !answering, allow_is_default: allow && own })
    }

    /// What the preview area says. There is no live picture yet (the engine records but does not stream frames to
    /// the window), so this is always text, and it says why capture works or does not.
    pub fn preview(&self) -> Preview {
        let (title, body) = match (&self.daemon, &self.capture, &self.phase) {
            // another window of Kalango Cast asks for this service: the person allows it there, not on a terminal
            (_, _, Phase::AwaitingConsent) if !self.handler && self.handler_elsewhere => (
                tr("Waiting for your permission"),
                tr("Another Kalango Cast window is the one that asks for this recording service: allow the recording in that window's dialog. Nothing is recorded until you allow it.").to_string(),
            ),
            (_, _, Phase::AwaitingConsent) if !self.handler => (
                tr("Waiting for your permission"),
                tr("This recording service was not started by Kalango Cast, so it asks on its own terminal: allow it there with kalango-cast approve CODE. Nothing is recorded until you allow it.").to_string(),
            ),
            (_, _, Phase::AwaitingConsent) => (tr("Waiting for your permission"), tr("Nothing is recorded until you allow it.").to_string()),
            (_, _, Phase::Recording) if self.stats.paused => (
                tr("Paused"),
                tr("The recording is paused: nothing is captured or written until you resume it.").to_string(),
            ),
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
            (DaemonState::Unavailable(why), _, _) => (tr("The recording service is not available"), sentence(why.clone())),
            (_, CaptureState::Unknown, _) => (tr("Checking whether this session can be captured…"), String::new()),
            (_, CaptureState::Unavailable(why), _) => (
                tr("Capture is not available in this session"),
                trf(
                    "{why}\n\nKalango Cast captures through the compositor's screen-cast, so it needs a KalangoOS (niri) session.",
                    &[("why", sentence(why.clone()))],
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

    /// A start asked for (`by_hand`: the person pressed Record in this window): only when one may start.
    fn start(&mut self, by_hand: bool) -> Vec<Effect> {
        if !self.can_start() {
            return Vec::new();
        }
        self.phase = Phase::Starting;
        self.notice = None;
        self.set_saved(None, None);
        self.own_request = None;
        vec![if by_hand { Effect::StartRecordingByHand } else { Effect::StartRecording }]
    }

    pub fn update(&mut self, msg: Msg) -> Vec<Effect> {
        // the service answered (or is known gone): it is not "silent" any more
        if matches!(
            msg,
            Msg::Status(_)
                | Msg::Sources(Ok(_))
                | Msg::DaemonReady
                | Msg::Stopped { .. }
                | Msg::Finishing { .. }
                | Msg::Started { .. }
                | Msg::ServiceExited(_)
                | Msg::DaemonUnavailable(_)
        ) {
            self.silent = None;
            self.silent_polls = 0;
        }
        // the service went away: what it said of its clips is of no use with the next one (its ids are its own: round 38)
        if matches!(msg, Msg::ServiceExited(_) | Msg::DaemonUnavailable(_)) {
            self.clips_ended.clear();
            // and what it allowed the meters (its grants are its own; "always" is found again with the next one)
            self.levels_off();
            self.levels_granted = (false, false);
        }
        let effects = self.apply(msg);
        self.forget_hidden_dialog();
        // nothing records: nothing to say of what it captures
        if !self.indicator().1 {
            self.capture_now = None;
        }
        effects
    }

    /// The service's word on our clip `id` (asked as `asked`, at `path` in the end): said in the card and in the banner,
    /// where it went (a finishing notice of it goes).
    fn clip_said(&mut self, id: Option<u64>, asked: &str, path: &str, said: Result<Option<f64>, String>) {
        self.clips_finishing.retain(|(i, p)| !crate::iso::same_clip(id, asked, *i, p));
        let finishing = trf("Finishing the clip on disk: {path}…", &[("path", cast_core::text::escape_unsafe(asked))]);
        if self.notice.as_deref() == Some(finishing.as_str()) {
            self.notice = None;
        }
        let shown = cast_core::text::escape_unsafe(path);
        match said {
            Ok(_) => {
                let text = trf("Saved: {path}", &[("path", shown)]);
                self.clip_note = Some(text.clone());
                self.set_saved(Some(text), Some(path));
            }
            Err(why) => {
                let text = trf("Not saved: {why}", &[("why", trf("{path}: {why}", &[("path", shown), ("why", why)]))]);
                self.clip_note = Some(text.clone());
                self.notice = Some(text);
            }
        }
    }

    fn apply(&mut self, msg: Msg) -> Vec<Effect> {
        let msg_kind = if matches!(msg, Msg::ServiceExited(_)) { MsgKind::Exited } else { MsgKind::Other };
        match msg {
            Msg::DaemonReady => {
                self.daemon = DaemonState::Ready;
                // what was said of the service being gone is over
                if std::mem::take(&mut self.service_notice) {
                    self.notice = None;
                }
                // the stop by force is over: what it left is still said, the restart no more
                if let Some(path) = self.stopped_file.take() {
                    self.notice = Some(trf(
                        "The recording service that did not answer was stopped. What it recorded is in {path} (the Recording page finishes it if needed).",
                        &[("path", path)],
                    ));
                } else if self.notice.as_deref() == Some(tr("The recording service that did not answer was stopped. It is being started again.")) {
                    self.notice = None;
                }
            }
            Msg::DaemonUnavailable(why) | Msg::ServiceExited(why) if self.stopping_service => {
                // the service the person asked to stop is gone: that is what was asked (said until its process is seen
                // gone: no later word of it, a signal it was sent, takes this one's place)
                if matches!(msg_kind, MsgKind::Exited) {
                    self.stopping_service = false;
                }
                self.daemon = DaemonState::Unavailable(why);
                self.handler = false;
                self.requests.clear();
                let path = self.recording_path().or_else(|| self.stopped_file.clone());
                self.service_recording = None;
                self.capture_now = None;
                if matches!(self.phase, Phase::Recording | Phase::Starting | Phase::AwaitingConsent | Phase::Stopping) {
                    self.phase = Phase::Idle;
                    self.started_at = None;
                    self.own_request = None;
                    self.approving = None;
                }
                // (the second word of it, with the recording already cleared, keeps the first, which named the file)
                match path {
                    Some(path) => {
                        self.notice = Some(trf(
                            "The recording service that did not answer was stopped. What it recorded is in {path} (the Recording page finishes it if needed). It is being started again.",
                            &[("path", path.clone())],
                        ));
                        self.stopped_file = Some(path);
                    }
                    None if self.notice.as_deref().is_none_or(|n| !n.contains('/')) => {
                        self.notice = Some(tr("The recording service that did not answer was stopped. It is being started again.").to_string())
                    }
                    None => {}
                }
            }
            Msg::DaemonUnavailable(why) => {
                self.daemon = DaemonState::Unavailable(why.clone());
                // the daemon's preview went with it
                self.preview_off();
                // nothing answers: nothing is said to be recording any more (the indicator never says REC for a service
                // that cannot be reached; Stop has nothing to stop)
                let path = self.recording_path();
                self.service_recording = None;
                self.capture_now = None;
                if matches!(self.phase, Phase::Recording | Phase::Starting | Phase::AwaitingConsent | Phase::Stopping) {
                    self.fail(match path {
                        Some(path) => trf(
                            "The recording service stopped answering ({why}): the recording stopped with it. What was recorded up to its last saved piece is in {path}; the Recording page finishes it.",
                            &[("why", why), ("path", path)],
                        ),
                        None => trf("The recording service stopped answering: {why}", &[("why", why)]),
                    });
                } else if self.notice.is_none() || self.service_notice {
                    // why it is not there now (another program in its place, not running…), until one answers
                    self.notice = Some(trf("The recording service is not available ({why}): it is looked for again.", &[("why", why)]));
                    self.service_notice = true;
                }
            }
            Msg::ServiceExited(why) => {
                self.daemon = DaemonState::Unavailable(why.clone());
                self.handler = false;
                // its questions went with it
                self.requests.clear();
                let path = self.recording_path();
                let recording = self.service_recording.is_some()
                    || matches!(self.phase, Phase::Recording | Phase::Starting | Phase::AwaitingConsent | Phase::Stopping);
                self.service_recording = None;
                self.capture_now = None;
                match path.filter(|_| recording) {
                    Some(path) => self.fail(trf(
                        "The recording service stopped ({why}) and the recording stopped with it. What was recorded up to its last saved piece is in {path}; the Recording page finishes it. The service is being started again.",
                        &[("why", why), ("path", path)],
                    )),
                    None => {
                        if recording {
                            self.fail(trf("The recording service stopped ({why}). The service is being started again.", &[("why", why)]));
                        } else {
                            self.notice = Some(trf("The recording service stopped ({why}): it is being started again.", &[("why", why)]));
                            self.service_notice = true;
                        }
                    }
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
            Msg::Muted { at, muted: Ok(m) } => {
                self.muted_now = m;
                self.muted_at = Some(at);
            }
            Msg::Muted { muted: Err(why), .. } => self.notice = Some(why),
            // (what is hidden: `crate::privacy`'s)
            Msg::Privacy(_) => {}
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
            Msg::LevelsWanted { mic, sound } => {
                if (mic || sound) && !self.levels_cover(mic, sound) && self.daemon == DaemonState::Ready {
                    return vec![Effect::AskLevels { mic, sound, ask: false }];
                }
            }
            Msg::LevelsChecked { mic, sound, allowed } => {
                self.levels_granted = if allowed { (mic, sound) } else { (false, false) };
            }
            Msg::LevelsClicked { mic, sound } => {
                if (mic || sound) && self.levels != LevelsPhase::Asking && self.levels != LevelsPhase::AwaitingConsent {
                    self.levels = LevelsPhase::Asking;
                    self.levels_sounds = (mic, sound);
                    self.levels_scope = None;
                    self.own_levels_request = None;
                    self.notice = None;
                    return vec![Effect::AskLevels { mic, sound, ask: true }];
                }
            }
            Msg::LevelsAllowed { scope } => {
                // the reply: what came meanwhile and is not ours is another program's
                self.held.clear();
                if self.levels == LevelsPhase::Asking {
                    self.levels = LevelsPhase::On;
                    self.levels_scope = Some(scope);
                }
            }
            Msg::LevelsFailed { code, message, request_id } => {
                self.held.clear();
                if self.levels == LevelsPhase::Asking {
                    if code == CONSENT_REQUIRED {
                        self.levels = LevelsPhase::AwaitingConsent;
                        self.own_levels_request = request_id;
                        self.levels_since = None;
                    } else {
                        self.levels_off();
                        self.notice = Some(message);
                    }
                }
            }
            Msg::LevelsHidden => {
                if self.levels == LevelsPhase::On && self.levels_scope.as_deref() == Some("once") {
                    self.levels_off();
                }
            }
            Msg::StartClicked => return self.start(false),
            Msg::StartRefused => {
                if let Some(why) = self.start_blocker() {
                    self.notice = Some(trf("Record cannot start now: {why}.", &[("why", why)]));
                    // (gone with the service's notice once it answers)
                    self.service_notice = self.daemon != DaemonState::Ready;
                }
            }
            Msg::StartByHand => return self.start(true),
            Msg::Started { at, status } => {
                // (also while waiting: asking again started it, once the person allowed it on the daemon's terminal)
                if matches!(self.phase, Phase::Starting | Phase::AwaitingConsent) {
                    self.phase = Phase::Recording;
                    // the daemon ended the preview: the recording shows its own picture
                    self.preview_off();
                    self.started_at = Some(at);
                    self.own_request = None;
                    self.lost.clear();
                    self.lost_why.clear();
                    self.relink_said = None;
                    self.stalled.clear();
                    self.stats = Stats::from_json(&status);
                    // the sound was asked for and could not start: say so while the video records
                    // (what the service said of this start meanwhile, "allowed without asking", stays said; the answer says it
                    // too, for the window's own start: its event may come before the window is the service's handler)
                    let unasked = status["allowed_without_asking"].as_str().map(|scope| {
                        let how = if scope == "always" { tr("always for this app") } else { tr("this session") };
                        trf(
                            "Recording allowed without asking ({how}): {program}",
                            &[("how", how.to_string()), ("program", tr("Kalango Cast (this window)").to_string())],
                        )
                    });
                    // the sound that could not start, and what the start left out (scenes), said while the video records
                    let notes: Vec<String> = status["audio_error"].as_str().map(str::to_string).into_iter().chain(self.start_note.take()).collect();
                    self.notice = (!notes.is_empty()).then(|| notes.join(". ")).or(unasked).or(self.notice.take());
                }
            }
            Msg::StartFailed { code, message, request_id, expires_in } => {
                if self.phase == Phase::Starting {
                    if code == CONSENT_REQUIRED {
                        self.phase = Phase::AwaitingConsent;
                        self.own_request = request_id;
                        self.own_expires_in = expires_in;
                        self.awaiting_since = None;
                        self.next_ask = None;
                    } else {
                        self.fail(message);
                    }
                } else if self.phase == Phase::AwaitingConsent && code != CONSENT_REQUIRED {
                    // asking again was answered with an end (denied, expired, replaced): nothing was recorded
                    self.phase = Phase::Idle;
                    self.own_request = None;
                    self.awaiting_since = None;
                    self.next_ask = None;
                    self.notice = Some(message);
                }
            }
            Msg::ConsentRequested(req) => {
                // the service says this window asked, but no ask of the window's (of any kind: a recording, a preview)
                // waits for that request (it gave up: the service answered too late, a frozen service let go): withdrawn,
                // never shown (as another program's or at all)
                let from_window = req.facts.as_ref().is_some_and(|f| f.window);
                if from_window && !self.waits_for(&req.request_id) {
                    return vec![Effect::Cancel(req.request_id)];
                }
                // a recording is running: the daemon refuses a second one before it asks anyone
                if !matches!(self.phase, Phase::Recording | Phase::Stopping) {
                    self.drop_request(&req.request_id);
                    // our preview (or the meters' levels) is being asked for: this may be its request (its reply says)
                    let asking = self.preview == PreviewPhase::Asking || self.levels == LevelsPhase::Asking;
                    if asking && !self.held.contains(&req.request_id) {
                        self.held.push(req.request_id.clone());
                    }
                    self.requests.push(req);
                    // the daemon holds one request at a time: a few kept here is plenty, whatever a flood sends (ours,
                    // if held, is never the one let go)
                    while self.requests.len() > MAX_REQUESTS {
                        let own = self.own_request.clone();
                        let Some(i) = self.requests.iter().position(|r| Some(&r.request_id) != own.as_ref()) else { break };
                        self.requests.remove(i);
                    }
                }
            }
            Msg::ConsentSuperseded { request_id, at } => {
                // taken away from under the person's eyes: what comes next where it was is marked new
                if self.shown.as_ref().is_some_and(|(id, _)| *id == request_id) {
                    self.withdrawn_at = Some(at);
                }
                if self.is_own_preview(&request_id) {
                    self.preview_off();
                    self.notice = Some(tr("The preview's request was replaced by a different one: ask for the preview again.").to_string());
                }
                if self.is_own_levels(&request_id) {
                    self.levels_off();
                    self.notice = Some(tr("The sound levels' request was replaced by a different one: press Show levels again.").to_string());
                }
                self.drop_request(&request_id);
                if self.phase == Phase::AwaitingConsent && self.own_request.as_deref() == Some(request_id.as_str()) {
                    self.phase = Phase::Idle;
                    self.own_request = None;
                    self.notice =
                        Some(tr("Your request was replaced by a different one before you answered: press Record to ask again.").to_string());
                }
            }
            Msg::HandlerUnavailable(why) => {
                self.handler_problem = Some(why);
                self.handler = false;
                self.handler_elsewhere = false;
            }
            Msg::HandlerElsewhere(why) => {
                self.handler_problem = Some(why);
                self.handler = false;
                self.handler_elsewhere = true;
            }
            Msg::HandlerRegistered => {
                self.handler_problem = None;
                self.handler = true;
                self.handler_elsewhere = false;
            }
            Msg::Allow { request_id, at } => {
                // only the request that was on the screen (one that replaced it meanwhile was never seen), and only once
                // "Allow" could be pressed (whatever the window did with the button)
                let pressable = self.dialog_keys(at).is_some_and(|k| k.allow);
                if let Some((req, _)) = self.consent_dialog().filter(|(r, _)| r.request_id == request_id && pressable) {
                    let req = req.clone();
                    let token = req.token.clone();
                    // the person answered what they read: nothing was taken from under their click
                    self.withdrawn_at = None;
                    // for how long: what was chosen for this very request, and only when the service may allow it so
                    let scope = self
                        .scope_choice
                        .take()
                        .filter(|(id, _)| *id == req.request_id)
                        .map(|(_, s)| s)
                        .filter(|s| req.facts.as_ref().is_some_and(|f| f.scopes.contains(s)))
                        .unwrap_or_default();
                    // our own start: the same record.start is re-sent when the daemon confirms the approval
                    self.approving = Some(req);
                    return vec![if scope == Scope::Once { Effect::Approve(token) } else { Effect::ApproveFor(token, scope) }];
                }
            }
            Msg::ScopeChosen { request_id, scope } => {
                // only for the request on the screen
                if self.consent_dialog().is_some_and(|(r, _)| r.request_id == request_id) {
                    self.scope_choice = Some((request_id, scope));
                }
            }
            Msg::GrantsWanted => return vec![Effect::ListGrants],
            Msg::GrantsListed(listed) => {
                match listed {
                    Ok(list) => {
                        self.grants = list;
                        self.grants_note = None;
                    }
                    Err(why) => self.grants_note = Some(why),
                }
                self.grants_version += 1;
            }
            Msg::RevokeGrant(key) => return vec![Effect::Revoke(key)],
            Msg::Revoked(answer) => {
                // what was allowed for longer may be gone: the meters ask the service again when they are shown
                self.levels_granted = (false, false);
                if self.levels == LevelsPhase::On && self.levels_scope.as_deref() != Some("once") {
                    self.levels_off();
                }
                if let Err(why) = answer {
                    self.grants_note = Some(why);
                    self.grants_version += 1;
                }
                // what the service has now, whatever happened
                return vec![Effect::ListGrants];
            }
            Msg::AutoApproved { program, scope } => {
                let how = if scope == "always" { tr("always for this app") } else { tr("this session") };
                self.notice = Some(trf("Recording allowed without asking ({how}): {program}", &[("how", how.to_string()), ("program", program)]));
            }
            Msg::Approved => {
                if let Some(req) = self.approving.take() {
                    self.drop_request(&req.request_id);
                    // the meters: the same levels.allow is sent again now that the daemon holds the approval
                    if self.is_own_levels(&req.request_id) {
                        self.levels = LevelsPhase::Asking;
                        self.own_levels_request = None;
                        self.levels_since = None;
                        let (mic, sound) = self.levels_sounds;
                        return vec![Effect::AskLevels { mic, sound, ask: true }];
                    }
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
                    if self.is_own_levels(&req.request_id) {
                        self.levels_off();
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
            Msg::Deny(request_id) => {
                // the request that was on the screen, like "Allow": never one that replaced it meanwhile
                if let Some((req, own)) = self.consent_dialog().filter(|(r, _)| r.request_id == request_id) {
                    let req = req.clone();
                    self.drop_request(&req.request_id);
                    self.withdrawn_at = None;
                    if self.is_own_preview(&req.request_id) {
                        self.preview_off();
                        self.notice = Some(tr("You did not allow the preview: nothing is shown.").to_string());
                        return vec![Effect::Deny(req.token)];
                    }
                    if self.is_own_levels(&req.request_id) {
                        self.levels_off();
                        self.notice = Some(tr("You did not allow the sound levels: the meters stay off.").to_string());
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
            Msg::DenyAndBlock { request_id, at } => {
                // only another program's request on the screen (our own start is the person's: plain "Deny"), and only
                // once it is armed, like "Allow" (a key meant for what was there before never silences a program)
                let armed = self.dialog_keys(at).is_some_and(|k| k.allow);
                if let Some((req, false)) = self.consent_dialog().filter(|(r, _)| r.request_id == request_id && armed) {
                    let req = req.clone();
                    self.drop_request(&req.request_id);
                    self.withdrawn_at = None;
                    self.notice = Some(
                        tr("You did not allow the recording, and that program will not ask again while the recording service runs.").to_string(),
                    );
                    return vec![Effect::DenyAndBlock(req.token)];
                }
            }
            Msg::Tick(now) => {
                if let Some((id, _)) = &self.shown {
                    if self.requests.iter().any(|r| r.request_id == *id && r.expired(now)) {
                        self.withdrawn_at = Some(now);
                    }
                }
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
                // the same for the meters' request
                if self.levels == LevelsPhase::AwaitingConsent {
                    let since = *self.levels_since.get_or_insert(now);
                    let waited = now.saturating_duration_since(since);
                    let gone = match &self.own_levels_request {
                        Some(id) => waited >= Duration::from_secs(5) && !self.requests.iter().any(|r| &r.request_id == id),
                        None => waited >= Duration::from_secs(130),
                    };
                    if gone {
                        self.levels_off();
                        self.notice = Some(tr("The sound levels' request expired without an answer.").to_string());
                    }
                }
                if self.phase == Phase::AwaitingConsent {
                    let since = *self.awaiting_since.get_or_insert(now);
                    let waited = now.saturating_duration_since(since);
                    let gone = match self.own_request.clone() {
                        // the dialog shows it: it goes when it is answered or expires
                        Some(id) if self.requests.iter().any(|r| r.request_id == id) => false,
                        // we are its handler and it is not here: it expired or was answered (it may still be on its
                        // way for a moment after the reply)
                        Some(_) if self.handler => waited >= Duration::from_secs(5),
                        // not our daemon: the person is asked on its terminal, for as long as the daemon said; we ask
                        // again now and then (same parameters, naming the request) to start once they allow it
                        Some(id) => {
                            if waited >= self.own_expires_in.unwrap_or(DEFAULT_TTL) {
                                true
                            } else {
                                let next = *self.next_ask.get_or_insert(since + ASK_AGAIN_EVERY);
                                if now >= next {
                                    self.next_ask = Some(now + ASK_AGAIN_EVERY);
                                    return vec![Effect::AskAgain(id)];
                                }
                                false
                            }
                        }
                        // we never learned which request is ours: give up when it would have expired anyway
                        None => waited >= DEFAULT_TTL + Duration::from_secs(10),
                    };
                    if gone {
                        self.phase = Phase::Idle;
                        self.own_request = None;
                        self.awaiting_since = None;
                        self.next_ask = None;
                        self.notice = Some(tr("The request expired without an answer: nothing was recorded.").to_string());
                    }
                }
            }
            Msg::ServiceSilent { why, at } => {
                if self.silent.is_none() {
                    self.silent = Some((at, why));
                }
                self.silent_polls = self.silent_polls.saturating_add(1);
            }
            Msg::ClipAsked => {
                if self.clip_asking {
                    return vec![];
                }
                // (F9, or a button left from before: said, never a "Not saved" from the service)
                if !self.has_replay() {
                    if self.is_recording() && self.stats.width > 0 {
                        self.notice = Some(tr("This recording has no replay buffer: turn it on in Performance before recording.").to_string());
                    }
                    return vec![];
                }
                self.clip_asking = true;
                self.clip_note = Some(tr("Saving the clip…").to_string());
                return vec![Effect::SaveReplay];
            }
            Msg::ClipAnswered(answer) => {
                self.clip_asking = false;
                match answer {
                    Ok(crate::iso::Clip { id, path, finishing: false, duration_s }) => self.clip_said(id, &path, &path, Ok(duration_s)),
                    Ok(crate::iso::Clip { id, path, .. }) => {
                        // its word may have come first (the event, on another connection)
                        let heard = self.clips_ended.iter().rev().find(|(i, p, _)| crate::iso::same_clip(id, &path, *i, p)).cloned();
                        if let Some((_, at, said)) = heard {
                            self.clip_said(id, &path, &at, said);
                        } else {
                            let text = trf("Finishing the clip on disk: {path}…", &[("path", cast_core::text::escape_unsafe(&path))]);
                            self.clip_note = Some(text.clone());
                            self.notice = Some(text);
                            self.clips_finishing.push((id, path.clone()));
                            return vec![Effect::FollowClip { id, path }];
                        }
                    }
                    Err((id, why)) => {
                        // (its end, as the service will tell it too: known as this one's when it comes)
                        if id.is_some() {
                            self.clips_ended.push((id, String::new(), Err(why.clone())));
                        }
                        let text = trf("Not saved: {why}", &[("why", why)]);
                        self.clip_note = Some(text.clone());
                        self.notice = Some(text);
                    }
                }
            }
            Msg::ClipEnded { id, path, said } => {
                self.clips_ended.push((id, path.clone(), said.clone()));
                if self.clips_ended.len() > 16 {
                    let _ = self.clips_ended.remove(0);
                }
                let ours = self.clips_finishing.iter().find(|(i, p)| crate::iso::same_clip(id, &path, *i, p)).cloned();
                if let Some((_, asked)) = ours {
                    self.clip_said(id, &asked, &path, said);
                }
            }
            Msg::ClipUnknown { id, path } => {
                let ours = self.clips_finishing.iter().find(|(i, p)| crate::iso::same_clip(id, &path, *i, p)).cloned();
                if let Some((_, asked)) = ours {
                    self.clips_finishing.retain(|(i, p)| !crate::iso::same_clip(id, &asked, *i, p));
                    let text = trf(
                        "Not known whether the clip was saved: the service ended before saying ({path})",
                        &[("path", cast_core::text::escape_unsafe(&asked))],
                    );
                    self.clip_note = Some(text.clone());
                    self.notice = Some(text);
                }
            }
            Msg::CloseNotice => self.notice = None,
            Msg::CloseSaved => self.set_saved(None, None),
            Msg::Renamed { from, to } => {
                if self.saved_path.as_deref() == Some(from.as_str()) {
                    let text = self
                        .saved
                        .take()
                        .map(|t| t.replace(&cast_core::text::escape_unsafe(&from), &cast_core::text::escape_unsafe(&to)).replace(&from, &to));
                    self.set_saved(text, Some(&to));
                }
            }
            Msg::BannerAction(now) => {
                if self.offers_kill(now) {
                    self.stopping_service = true;
                    // the file is named now: the service, let go, may end the recording itself before it exits (its
                    // "stopped" first, then its end: the end was said with no file, then nothing at all)
                    if let Some(path) = self.recording_path() {
                        self.stopped_file = Some(path);
                    }
                    self.notice = Some(tr("Stopping the recording service that does not answer…").to_string());
                    return vec![Effect::KillService];
                }
                if matches!(self.phase, Phase::Error(_)) {
                    self.phase = Phase::Idle;
                }
            }
            Msg::StopClicked => {
                if self.can_stop() {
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
                        Some(p) => {
                            self.notice = Some(cast_core::text::escape_unsafe(&p));
                            self.set_saved(None, None);
                        }
                        None => {
                            self.notice = None;
                            let own = !path.is_empty() && path == self.stats.path;
                            let text = trf("Saved {path} ({time})", &[("path", path.clone()), ("time", format_timer(duration_s as u64))]);
                            self.set_saved(Some(text), Some(&path));
                            if own {
                                return vec![Effect::RecordingSaved(path)];
                            }
                        }
                    }
                }
            }
            Msg::StopFailed(why) => {
                if self.phase == Phase::Stopping {
                    self.fail(why);
                }
            }
            Msg::Finishing { path } => {
                // stopped: a new recording may start now; the file is said as being finished until the service says
                // it really ended (a disk that does not confirm what it was given: round 34)
                if matches!(self.phase, Phase::Stopping | Phase::Recording) {
                    self.phase = Phase::Idle;
                    self.started_at = None;
                    self.set_saved(None, None);
                    self.notice = Some(trf(
                        "Finishing {path} on disk: the disk has not confirmed it yet. You can record again; you will be told when it is done.",
                        &[("path", cast_core::text::escape_unsafe(&path))],
                    ));
                    if !path.is_empty() && path == self.stats.path {
                        self.finishing_own.push(path.clone());
                    }
                    self.finishing.push(path);
                }
            }
            Msg::Status(v) => {
                // the status is the truth, never an event: a recording the service was said (pushed) to have started
                // before this status was asked, and that the status says is not running, is not shown as recording (a
                // program at the socket that pushes a made-up "recording_started" does not keep a REC up)
                let not_running = v["recording"].as_bool() == Some(false) && v["starting"].as_bool() != Some(true);
                if not_running && self.service_recording.as_ref().is_some_and(|(_, at)| self.status_asked.is_some_and(|asked| *at <= asked)) {
                    self.service_recording = None;
                }
                // (the microphone taken and giving nothing until this status: unplugged, gone)
                let mic_gone = self.mic_taken() && self.mic_signal == MicSignal::Nothing;
                // what the recording in progress captures (ours or another program's), for the Mixer
                self.capture_now = match (v["captures_desktop"].as_bool(), v["captures_mic"].as_bool()) {
                    (Some(d), Some(m)) if v["recording"].as_bool() != Some(false) => Some((d, m)),
                    // nothing records (or it is still starting): nothing to say yet
                    _ => None,
                };
                self.mic_signal = match v["mic_signal"].as_str() {
                    Some("nothing") => MicSignal::Nothing,
                    Some("silence") => MicSignal::Silence,
                    _ => MicSignal::Sound,
                };
                // and what it has muted (the panic key, the Mixer's Mute); a status asked before the last mute's answer is
                // of before it: "muted" never goes out for a moment, nor the captions' silence with it
                if self.capture_now.is_none() {
                    self.muted_now = (false, false);
                } else if self.muted_at.is_none_or(|at| self.status_asked.is_some_and(|asked| asked > at)) {
                    self.muted_now = (v["muted_desktop"].as_bool().unwrap_or(false), v["muted_mic"].as_bool().unwrap_or(false));
                }
                // the microphone that gave nothing (unplugged) gives something again, its sound or a quiet room's silence:
                // said, as a source back is (F26); muted or paused meanwhile is the person's doing, nothing is said
                if self.phase == Phase::Recording && mic_gone && self.mic_taken() && self.mic_signal != MicSignal::Nothing {
                    self.done(tr("The microphone is back: what it captures is recorded again").to_string());
                }
                // something to say that does not stop the recording (the new one could not take the old one's place)
                if self.phase == Phase::Recording {
                    if let Some(w) = v["warning"].as_str() {
                        self.notice = Some(cast_core::text::escape_unsafe(w));
                    }
                }
                if self.phase == Phase::Recording {
                    // the service's own word while recording, or its last failure once the recording is over
                    if let Some(err) = v["error"].as_str().or(v["last_error"].as_str()) {
                        self.fail(err.to_string());
                    } else if v["recording"].as_bool() == Some(false) {
                        self.phase = Phase::Idle;
                        self.started_at = None;
                        // (the service the person asked to stop ended it: that stop is what is said)
                        if !self.stopping_service {
                            self.notice = Some(tr("The recording ended outside this app.").to_string());
                        }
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
                        // the sources that send no picture: one the engine no longer lists sends again (said)
                        if let Some(list) = v["stalled_sources"].as_array() {
                            let back: Vec<String> =
                                self.stalled.iter().filter(|s| !list.iter().any(|l| l["source"] == s.source)).map(|s| s.name.clone()).collect();
                            if !back.is_empty() {
                                self.done(sentence(match back.as_slice() {
                                    [one] => trf("{source} sends pictures again", &[("source", one.clone())]),
                                    _ => trf("{sources} send pictures again", &[("sources", back.join(", "))]),
                                }));
                            }
                            self.stalled = list
                                .iter()
                                .map(|l| Stalled {
                                    name: self.lost_name(&l["source"]),
                                    source: l["source"].clone(),
                                    still_s: l["still_s"].as_u64().unwrap_or(0),
                                    never: l["never"].as_bool() == Some(true),
                                })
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
            Msg::RecordingFailed { path, error } if self.finishing.contains(&path) => {
                // one of ours being finished on disk failed in the end: said, whatever runs now (a new recording goes on)
                self.finishing.retain(|p| *p != path);
                self.finishing_own.retain(|p| *p != path);
                self.set_saved(None, None);
                self.notice = Some(trf("Recording failed ({path}): {error}", &[("path", path), ("error", error)]));
            }
            Msg::RecordingFailed { path, error } => {
                self.service_recording = None;
                // also once the status said it failed: the event brings the final word (where what was recorded is)
                if matches!(self.phase, Phase::Recording | Phase::Stopping | Phase::Starting | Phase::Error(_)) {
                    self.fail(trf("Recording failed ({path}): {error}", &[("path", path), ("error", error)]));
                }
            }
            Msg::ServiceRecording { path, at } => self.service_recording = Some((path, at)),
            Msg::ServiceStopped { path, duration_s } if self.finishing.contains(&path) => {
                // one of ours being finished on disk is done: saved, as a stop that was answered at once says
                self.finishing.retain(|p| *p != path);
                if self.finishing.is_empty() && self.phase != Phase::Recording {
                    self.notice = None;
                }
                let time = format_timer(duration_s.unwrap_or(0.0) as u64);
                let text = trf("Saved {path} ({time})", &[("path", path.clone()), ("time", time)]);
                self.set_saved(Some(text), Some(&path));
                if self.finishing_own.contains(&path) {
                    self.finishing_own.retain(|p| *p != path);
                    return vec![Effect::RecordingSaved(path)];
                }
            }
            Msg::ServiceStopped { path, .. } => {
                self.service_recording = None;
                // ours, stopped by somebody else (not by our Stop, which waits for its own reply)
                if self.phase == Phase::Recording && (self.stats.path.is_empty() || self.stats.path == path) {
                    self.phase = Phase::Idle;
                    self.started_at = None;
                    // (the service the person asked to stop ended it as it went: that stop is what is said)
                    if !self.stopping_service {
                        self.notice = Some(tr("The recording ended outside this app.").to_string());
                    }
                    if !path.is_empty() {
                        return vec![Effect::RecordingSaved(path)];
                    }
                }
            }
            Msg::Impostor(why) => {
                // a start cannot go on; anything else stays as the service says
                if self.phase == Phase::Starting {
                    self.fail(why);
                } else {
                    self.notice = Some(why);
                }
            }
        }
        Vec::new()
    }

    /// Where the recording that runs now is being written: ours (its status), or the one the service told us of.
    fn recording_path(&self) -> Option<String> {
        Some(self.stats.path.clone())
            .filter(|p| !p.is_empty() && matches!(self.phase, Phase::Recording | Phase::Stopping))
            .or_else(|| self.service_recording.as_ref().map(|(p, _)| p.clone()))
            .filter(|p| !p.is_empty())
    }

    fn fail(&mut self, why: String) {
        self.phase = Phase::Error(why);
        self.started_at = None;
        self.own_request = None;
        self.approving = None;
    }
}

/// The most of the service's approval text the dialog will lay out: more than the longest text our service makes (its
/// folder line alone can take some 8 200 characters, a 4096-character path with every character escaped), so nothing
/// of it is ever cut; this is the window not trusting a daemon that is not ours. The service puts the folder last, so
/// whatever is cut is never the source or the sounds.
pub const MAX_WHAT_CHARS: usize = 12_000;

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
    if v["finishing"] == json!(true) {
        return Msg::Finishing { path: v["path"].as_str().unwrap_or("").to_string() };
    }
    Msg::Stopped {
        path: v["path"].as_str().unwrap_or("").to_string(),
        duration_s: v["duration_s"].as_f64().unwrap_or(0.0),
        problem: v["status"]["error"].as_str().or(v["status"]["warning"].as_str()).map(str::to_string),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::iso::Clip;

    /// Our recording, with the replay buffer the service says it keeps.
    fn replaying() -> Model {
        Model { phase: Phase::Recording, stats: Stats { replay_s: REPLAY_S, width: 1920, ..Stats::default() }, ..Model::default() }
    }

    /// A clip is asked for only of a recording that keeps a replay buffer (R08: one without it was offered the button and
    /// got "Not saved" from the service): asked anyway (F9), it is said why, and nothing goes to the service.
    #[test]
    fn a_clip_is_asked_only_of_a_recording_with_a_buffer() {
        let mut m = Model { phase: Phase::Recording, stats: Stats { width: 1920, ..Stats::default() }, ..Model::default() };
        assert!(!m.has_replay());
        assert_eq!(m.update(Msg::ClipAsked), vec![]);
        assert!(!m.clip_asking && m.clip_note.is_none());
        assert_eq!(m.notice.as_deref(), Some(tr("This recording has no replay buffer: turn it on in Performance before recording.")));
        // nothing recording: nothing at all
        let mut idle = Model::default();
        assert_eq!(idle.update(Msg::ClipAsked), vec![]);
        assert_eq!(idle.notice, None);
        // the service's status says what the recording keeps
        let st = Stats::from_json(&serde_json::json!({"replay_s": 120, "width": 1920}));
        assert_eq!(st.replay_s, 120);
        assert_eq!(Stats::from_json(&serde_json::json!({})).replay_s, 0);
        assert!(replaying().has_replay());
        assert_eq!(replaying().update(Msg::ClipAsked), vec![Effect::SaveReplay]);
    }

    /// "Saved" knows its file (the banner shows it in the folder); each banner's "×" puts its own away, not the other's.
    #[test]
    fn a_banner_closes_alone_and_saved_knows_its_file() {
        let mut m = replaying();
        m.update(Msg::ClipAsked);
        m.update(Msg::ClipAnswered(Ok(crate::iso::Clip { id: None, path: "/v/a.mp4".into(), finishing: false, duration_s: None })));
        assert_eq!(m.saved_path.as_deref(), Some("/v/a.mp4"));
        m.notice = Some("Pânico: …".into());
        m.update(Msg::CloseNotice);
        assert_eq!(m.notice, None);
        assert!(m.saved.is_some(), "the other banner stays");
        m.update(Msg::CloseSaved);
        assert_eq!((m.saved.clone(), m.saved_path.clone()), (None, None));
    }

    /// Renamed in After recording, the recording is named as it is now by its "Saved" banner (the old path stayed, and
    /// "Show in folder" looked for a file that was no longer there); another file renamed changes nothing.
    #[test]
    fn the_saved_banner_follows_a_rename() {
        let mut m = Model { phase: Phase::Recording, ..Model::default() };
        m.update(Msg::Stopped { path: "/v/Cast 1.mp4".into(), duration_s: 106.0, problem: None });
        let saved = |p: &str| trf("Saved {path} ({time})", &[("path", p.to_string()), ("time", "01:46".to_string())]);
        assert_eq!((m.saved.clone(), m.saved_path.as_deref()), (Some(saved("/v/Cast 1.mp4")), Some("/v/Cast 1.mp4")));
        m.update(Msg::Renamed { from: "/v/Outra.mp4".into(), to: "/v/Nova.mp4".into() });
        assert_eq!(m.saved_path.as_deref(), Some("/v/Cast 1.mp4"), "another file");
        m.update(Msg::Renamed { from: "/v/Cast 1.mp4".into(), to: "/v/Como montar um teclado.mp4".into() });
        assert_eq!((m.saved.clone(), m.saved_path.as_deref()), (Some(saved("/v/Como montar um teclado.mp4")), Some("/v/Como montar um teclado.mp4")));
        // its undo: back
        m.update(Msg::Renamed { from: "/v/Como montar um teclado.mp4".into(), to: "/v/Cast 1.mp4".into() });
        assert_eq!(m.saved, Some(saved("/v/Cast 1.mp4")));
        // put away: a rename brings nothing back
        m.update(Msg::CloseSaved);
        m.update(Msg::Renamed { from: "/v/Cast 1.mp4".into(), to: "/v/B.mp4".into() });
        assert_eq!((m.saved.clone(), m.saved_path.clone()), (None, None));
    }

    /// A clip is said as the service says it (round 36: "Saved" was shown of a clip the service said was not saved,
    /// judged by its file): one asked at a time (the button and F9 are one flow); done in the answer; being finished
    /// until its event or its status says how it ended (which may come before the answer); the card and the banner
    /// say the same; another program's clip is not said here.
    #[test]
    fn a_clip_is_said_as_the_service_says_it() {
        let mut m = replaying();
        // (a service that gives no ids: the path names the clip)
        let clip = |p: &str, finishing: bool| Msg::ClipAnswered(Ok(Clip { id: None, path: p.into(), finishing, duration_s: None }));
        let saved = |p: &str| trf("Saved: {path}", &[("path", p.to_string())]);
        let finishing = |p: &str| trf("Finishing the clip on disk: {path}…", &[("path", p.to_string())]);
        let not_saved =
            |p: &str, why: &str| trf("Not saved: {why}", &[("why", trf("{path}: {why}", &[("path", p.to_string()), ("why", why.to_string())]))]);
        assert_eq!(m.update(Msg::ClipAsked), vec![Effect::SaveReplay]);
        assert_eq!(m.clip_note.as_deref(), Some(tr("Saving the clip…")));
        assert_eq!(m.update(Msg::ClipAsked), vec![], "one at a time");
        // done within the answer
        m.update(clip("/v/a.mp4", false));
        assert!(!m.clip_asking);
        assert_eq!((m.clip_note.clone(), m.saved.clone()), (Some(saved("/v/a.mp4")), Some(saved("/v/a.mp4"))));
        // being finished: followed until the service says; a failed sync is never "Saved"
        m.update(Msg::ClipAsked);
        assert_eq!(m.update(clip("/v/b.mp4", true)), vec![Effect::FollowClip { id: None, path: "/v/b.mp4".into() }]);
        assert_eq!((m.clip_note.clone(), m.notice.clone()), (Some(finishing("/v/b.mp4")), Some(finishing("/v/b.mp4"))));
        m.update(Msg::ClipEnded { id: None, path: "/v/b.mp4".into(), said: Err("No space left on device".into()) });
        let failed = not_saved("/v/b.mp4", "No space left on device");
        assert_eq!((m.clip_note.clone(), m.notice.clone()), (Some(failed.clone()), Some(failed.clone())));
        assert!(m.clips_finishing.is_empty());
        // the same word again (its status, after its event) changes nothing
        m.update(Msg::ClipEnded { id: None, path: "/v/b.mp4".into(), said: Ok(Some(6.0)) });
        assert_eq!(m.clip_note, Some(failed));
        // its word before the answer (the event on another connection): nothing left to follow
        m.update(Msg::ClipAsked);
        m.update(Msg::ClipEnded { id: None, path: "/v/c.mp4".into(), said: Ok(Some(3.0)) });
        assert_eq!(m.update(clip("/v/c.mp4", true)), vec![]);
        assert_eq!(m.clip_note, Some(saved("/v/c.mp4")));
        assert_ne!(m.notice, Some(finishing("/v/c.mp4")), "never said to be finishing");
        // the service gone before it said
        m.update(Msg::ClipAsked);
        m.update(clip("/v/d.mp4", true));
        m.update(Msg::ClipUnknown { id: None, path: "/v/d.mp4".into() });
        let unknown = trf("Not known whether the clip was saved: the service ended before saying ({path})", &[("path", "/v/d.mp4".to_string())]);
        assert_eq!(m.clip_note, Some(unknown.clone()));
        // another program's clip
        m.update(Msg::ClipEnded { id: None, path: "/v/other.mp4".into(), said: Err("x".into()) });
        assert_eq!(m.clip_note, Some(unknown));
        // refused
        m.update(Msg::ClipAsked);
        m.update(Msg::ClipAnswered(Err((None, "No recording is running".into()))));
        assert_eq!(m.clip_note, Some(trf("Not saved: {why}", &[("why", "No recording is running".to_string())])));
    }

    /// A clip is followed by its id, whatever name it ends up with (round 37: the service renamed it on its way, the
    /// window matched by the name of the answer, and said "not known whether it was saved" of a clip the service said
    /// was saved): its end is said where it went; another clip that went by the first name is not it; its word may come
    /// before the answer; a service that goes away is said so.
    #[test]
    fn a_clip_renamed_on_its_way_is_followed_by_its_id() {
        let mut m = replaying();
        let asked = |id: u64, p: &str| Msg::ClipAnswered(Ok(Clip { id: Some(id), path: p.into(), finishing: true, duration_s: None }));
        let saved = |p: &str| trf("Saved: {path}", &[("path", p.to_string())]);
        m.update(Msg::ClipAsked);
        assert_eq!(m.update(asked(7, "/v/a · replay.mp4")), vec![Effect::FollowClip { id: Some(7), path: "/v/a · replay.mp4".into() }]);
        // another clip ended at the name this one was to have: not this one
        m.update(Msg::ClipEnded { id: Some(8), path: "/v/a · replay.mp4".into(), said: Err("x".into()) });
        assert_eq!(m.clips_finishing.len(), 1);
        // this one, renamed
        m.update(Msg::ClipEnded { id: Some(7), path: "/v/a · replay (2).mp4".into(), said: Ok(Some(6.0)) });
        assert_eq!((m.clip_note.clone(), m.saved.clone()), (Some(saved("/v/a · replay (2).mp4")), Some(saved("/v/a · replay (2).mp4"))));
        assert!(m.clips_finishing.is_empty());
        assert_eq!(m.notice, None, "its finishing notice went");
        // its word before the answer, renamed
        m.update(Msg::ClipAsked);
        m.update(Msg::ClipEnded { id: Some(9), path: "/v/b (3).mp4".into(), said: Ok(Some(2.0)) });
        assert_eq!(m.update(asked(9, "/v/b.mp4")), vec![]);
        assert_eq!(m.clip_note, Some(saved("/v/b (3).mp4")));
        // the service gone before it said
        m.update(Msg::ClipAsked);
        m.update(asked(10, "/v/c.mp4"));
        m.update(Msg::ClipUnknown { id: Some(10), path: "/v/c.mp4".into() });
        let unknown = trf("Not known whether the clip was saved: the service ended before saying ({path})", &[("path", "/v/c.mp4".to_string())]);
        assert_eq!(m.clip_note, Some(unknown));
        assert!(m.clips_finishing.is_empty(), "no longer followed: {:?}", m.clips_finishing);
    }

    /// The clips of a service that went away are never taken for the next one's (round 38: each service counted its ids
    /// from 0, and the window said "Saved" of a new clip, finishing, because an earlier service's clip of that id was
    /// saved): what a service said of its clips goes with it; a refused clip's id is known as refused.
    #[test]
    fn an_earlier_services_clips_are_never_a_new_ones() {
        let mut m = Model::default();
        let asked = |id: u64, p: &str| Msg::ClipAnswered(Ok(Clip { id: Some(id), path: p.into(), finishing: true, duration_s: None }));
        // the first service: clip 2, saved
        m.update(Msg::ClipAsked);
        m.update(Msg::ClipAnswered(Ok(Clip { id: Some(2), path: "/v/a · replay 00-00-08.mp4".into(), finishing: false, duration_s: Some(8.0) })));
        m.update(Msg::ClipEnded { id: Some(2), path: "/v/a · replay 00-00-08.mp4".into(), said: Ok(Some(8.0)) });
        // it goes; the next one's clip 2 is being finished: followed, never said saved from the first one's word
        m.update(Msg::ServiceExited("signal 9".into()));
        m.update(Msg::ClipAsked);
        assert_eq!(
            m.update(asked(2, "/v/b · replay 00-00-09.mp4")),
            vec![Effect::FollowClip { id: Some(2), path: "/v/b · replay 00-00-09.mp4".into() }]
        );
        m.update(Msg::ClipEnded { id: Some(2), path: "/v/b · replay 00-00-09 · incompleta.mp4".into(), said: Err("EIO".into()) });
        assert!(m.clip_note.as_deref().is_some_and(|n| n.contains("00-00-09") && !n.contains("00-00-08")), "{:?}", m.clip_note);
        // the same when the service is found gone by not answering (round 39: only the exit was tested)
        m.update(Msg::ClipAsked);
        m.update(Msg::ClipAnswered(Ok(Clip { id: Some(5), path: "/v/c · replay 00-00-07.mp4".into(), finishing: false, duration_s: Some(7.0) })));
        m.update(Msg::ClipEnded { id: Some(5), path: "/v/c · replay 00-00-07.mp4".into(), said: Ok(Some(7.0)) });
        m.update(Msg::DaemonUnavailable("kalango-castd did not answer in time".into()));
        assert!(m.clips_ended.is_empty(), "{:?}", m.clips_ended);
        m.update(Msg::ClipAsked);
        assert_eq!(
            m.update(asked(5, "/v/d · replay 00-00-04.mp4")),
            vec![Effect::FollowClip { id: Some(5), path: "/v/d · replay 00-00-04.mp4".into() }]
        );
        // refused with its id: its end is known as this one's
        m.update(Msg::ClipAsked);
        m.update(Msg::ClipAnswered(Err((Some(7), "Disco cheio".into()))));
        assert!(m.clips_ended.iter().any(|(i, _, said)| *i == Some(7) && said.is_err()));
    }

    /// "Allow" pressed on the request the dialog shows, once it could be pressed.
    fn allow_shown(m: &mut Model) -> Vec<Effect> {
        let t = Instant::now();
        let id = m.consent_dialog().map(|(r, _)| r.request_id.clone()).unwrap_or_default();
        m.dialog_shown(&id, t);
        m.update(Msg::Allow { request_id: id, at: t + ALLOW_AFTER })
    }

    /// "Deny" pressed on the request the dialog shows.
    fn deny_shown(m: &mut Model) -> Vec<Effect> {
        let id = m.consent_dialog().map(|(r, _)| r.request_id.clone()).unwrap_or_default();
        m.update(Msg::Deny(id))
    }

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
            facts: None,
            token: token.into(),
            received: now,
            ttl: Duration::from_secs(120),
        }
    }

    fn consent_failed(id: Option<&str>) -> Msg {
        Msg::StartFailed { code: CONSENT_REQUIRED, message: "consent_required".into(), request_id: id.map(str::to_string), expires_in: None }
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
        assert_eq!(allow_shown(&mut m), vec![Effect::Approve("t0k".into())]);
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
        deny_shown(&mut m);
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
        assert_eq!(deny_shown(&mut m), vec![Effect::Deny("p2".into())]);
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
        assert_eq!(deny_shown(&mut m), vec![Effect::Deny("t0k".into())]);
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
        m.update(Msg::ConsentSuperseded { request_id: "prev".into(), at: Instant::now() });
        assert_eq!(m.preview, PreviewPhase::Off);
        assert_eq!(m.consent_dialog().map(|(r, own)| (r.request_id.clone(), own)), Some(("other".to_string(), false)));
        allow_shown(&mut m);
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
        let later = t0 + Duration::from_secs(5);
        m.dialog_shown("mine", t0);
        assert!(
            m.update(Msg::Allow { request_id: "another".into(), at: later }).is_empty(),
            "a request that was not on the screen is never approved"
        );
        assert_eq!(allow_shown(&mut m), vec![Effect::Approve("t0k3n".into())]);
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
        assert!(m.saved.as_deref().unwrap().contains("x.mp4"), "said as done");
        assert!(m.notice.is_none(), "not as attention");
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

    /// A stop answered before the disk confirmed the file (round 34: a stuck disk): the window is free to record again
    /// at once and says the file is being finished; the service's later word says how it ended, about that file only,
    /// never about a recording that runs by then.
    #[test]
    fn a_stop_answered_before_the_disk_is_done_frees_the_window_and_says_the_end_later() {
        let mut m = Model { phase: Phase::Stopping, ..Model::default() };
        m.update(stopped(&json!({"path": "/v/a.mp4", "finishing": true, "status": {"path": "/v/a.mp4"}})));
        assert_eq!(m.phase, Phase::Idle, "free to record again");
        assert!(m.notice.as_deref().is_some_and(|n| n.contains("/v/a.mp4")), "{:?}", m.notice);
        assert!(m.saved.is_none(), "not said saved before it is");
        assert_eq!(m.finishing, ["/v/a.mp4"]);
        // the disk confirmed it: saved, with its length
        m.update(Msg::ServiceStopped { path: "/v/a.mp4".into(), duration_s: Some(75.0) });
        assert_eq!(m.saved, Some(trf("Saved {path} ({time})", &[("path", "/v/a.mp4".into()), ("time", format_timer(75))])));
        assert!(m.notice.is_none() && m.finishing.is_empty());
        // another one is finished while a new recording runs, and fails: said, and the new recording goes on
        let mut m = Model { phase: Phase::Stopping, ..Model::default() };
        m.update(stopped(&json!({"path": "/v/b.mp4", "finishing": true})));
        m.phase = Phase::Recording;
        m.update(Msg::RecordingFailed { path: "/v/b.mp4".into(), error: "Disco cheio".into() });
        assert_eq!(m.phase, Phase::Recording, "the new recording is not the one that failed");
        assert!(m.notice.as_deref().is_some_and(|n| n.contains("/v/b.mp4") && n.contains("Disco cheio")), "{:?}", m.notice);
        // and its stopped event, if it came, is not taken for the new one's
        m.finishing.push("/v/c.mp4".into());
        m.update(Msg::ServiceStopped { path: "/v/c.mp4".into(), duration_s: Some(3.0) });
        assert_eq!(m.phase, Phase::Recording);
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
        assert!(m.saved.is_none(), "never a plain saved");
        assert!(!n.contains(&trf("Saved {path} ({time})", &[("path", "/home/a/Videos/a.mp4".into()), ("time", "0:10".into())])));
    }

    /// "Automático ao terminar" hears of each recording of this app whose file is finished, once: stopped here, finished
    /// later on a slow disk, or stopped by somebody else; never of a problem at the end, a failure, or another program's
    /// recording stopped here.
    #[test]
    fn the_end_of_our_recordings_is_told_once_and_only_theirs() {
        let saved = |p: &str| vec![Effect::RecordingSaved(p.into())];
        let ours = |p: &str| {
            let mut m = Model { phase: Phase::Stopping, ..Model::default() };
            m.stats.path = p.into();
            m
        };
        let mut m = ours("/v/a.mp4");
        assert_eq!(m.update(Msg::Stopped { path: "/v/a.mp4".into(), duration_s: 3.0, problem: None }), saved("/v/a.mp4"));
        // its event afterwards is not a second end
        assert!(m.update(Msg::ServiceStopped { path: "/v/a.mp4".into(), duration_s: Some(3.0) }).is_empty());
        let mut m = ours("/v/a.mp4");
        assert!(m.update(Msg::Stopped { path: "/v/a.mp4".into(), duration_s: 3.0, problem: Some("in .a.mp4.nova-1.mp4".into()) }).is_empty());
        // another program's recording, stopped here
        let mut m = ours("/v/older-of-ours.mp4");
        assert!(m.update(Msg::Stopped { path: "/v/theirs.mp4".into(), duration_s: 3.0, problem: None }).is_empty());
        // finished on disk later: told when the service says so, also while a new recording runs
        let mut m = ours("/v/b.mp4");
        assert!(m.update(stopped(&json!({"path": "/v/b.mp4", "finishing": true}))).is_empty());
        m.phase = Phase::Recording;
        m.stats.path = "/v/c.mp4".into();
        assert_eq!(m.update(Msg::ServiceStopped { path: "/v/b.mp4".into(), duration_s: Some(3.0) }), saved("/v/b.mp4"));
        // ... unless it failed in the end
        let mut m = ours("/v/d.mp4");
        m.update(stopped(&json!({"path": "/v/d.mp4", "finishing": true})));
        m.update(Msg::RecordingFailed { path: "/v/d.mp4".into(), error: "Disco cheio".into() });
        assert!(m.finishing_own.is_empty());
        // another program's, finished later: not told
        let mut m = ours("/v/older-of-ours.mp4");
        m.update(stopped(&json!({"path": "/v/theirs.mp4", "finishing": true})));
        assert!(m.update(Msg::ServiceStopped { path: "/v/theirs.mp4".into(), duration_s: Some(3.0) }).is_empty());
        // ours, stopped by somebody else (the service's word: the file is finished)
        let mut m = ours("/v/e.mp4");
        m.phase = Phase::Recording;
        assert_eq!(m.update(Msg::ServiceStopped { path: "/v/e.mp4".into(), duration_s: None }), saved("/v/e.mp4"));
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

    /// A recording that failed while the app only polled: the status's last failure is said, not "ended outside".
    #[test]
    fn a_failure_learned_only_from_the_status_is_said() {
        let mut m = Model { phase: Phase::Recording, ..Model::default() };
        m.update(Msg::Status(json!({"recording": false, "last_error": "Disco cheio: o que foi gravado está em /v/a.mp4"})));
        assert!(matches!(m.phase, Phase::Error(ref e) if e.contains("/v/a.mp4")), "{:?}", m.phase);
    }

    /// A request is ours only while we wait for our own start's approval: the same id once we no longer wait (the start
    /// went another way) is shown as another program's, never approved as if the app had asked.
    #[test]
    fn a_request_is_ours_only_while_we_wait_for_it() {
        let t0 = Instant::now();
        let mut m = ready();
        m.requests.push(req("mine", "a", t0));
        m.own_request = Some("mine".into());
        assert_eq!(m.phase, Phase::Idle);
        assert!(!m.consent_dialog().unwrap().1, "not waiting: another program's");
        m.phase = Phase::AwaitingConsent;
        assert!(m.consent_dialog().unwrap().1, "waiting: ours");
    }

    /// A service that stops answering (frozen, stalled) is not a stopped recording (round 21): REC stays, marked as not
    /// answering; Stop stays and can be pressed again; the status is asked again later and later; when it answers,
    /// everything is as before; after 20 s the window offers to stop its own service.
    #[test]
    fn a_silent_service_keeps_the_recording_and_stop() {
        let t0 = Instant::now();
        let mut m = ready();
        m.phase = Phase::Recording;
        m.stats.path = "/v/aula.mp4".into();
        m.service_is_ours = true;
        m.update(Msg::ServiceRecording { path: "/v/aula.mp4".into(), at: t0 });
        assert_eq!(m.status_wait(), Duration::ZERO);
        let mut waits = Vec::new();
        for k in 0..5 {
            m.update(Msg::ServiceSilent { why: "no answer".into(), at: t0 + Duration::from_secs(k) });
            waits.push(m.status_wait().as_secs());
        }
        assert_eq!(waits, [1, 2, 4, 8, 8]);
        assert_eq!(m.indicator(), (tr("REC · the service is not answering…"), true));
        assert_eq!(m.phase, Phase::Recording);
        assert!(m.service_recording.is_some() && m.daemon == DaemonState::Ready, "nothing taken for stopped");
        assert!(m.can_stop());
        assert!(m.silence_text(t0 + Duration::from_secs(5)).is_some_and(|t| t.contains("5")));
        assert!(!m.offers_kill(t0 + Duration::from_secs(19)));
        // Stop, unanswered: it can be pressed again, and is asked again
        assert_eq!(m.update(Msg::StopClicked), vec![Effect::StopRecording]);
        assert_eq!(m.phase, Phase::Stopping);
        assert!(m.can_stop());
        assert_eq!(m.update(Msg::StopClicked), vec![Effect::StopRecording]);
        // long silent: the window offers to stop its own service, and the banner's button does it
        let later = t0 + KILL_OFFER_AFTER;
        assert!(m.offers_kill(later));
        assert_eq!(m.update(Msg::BannerAction(later)), vec![Effect::KillService]);
        assert!(m.stopping_service);
        // not the window's service: never offered
        m.service_is_ours = false;
        assert!(!m.offers_kill(later));
        assert!(m.update(Msg::BannerAction(later)).is_empty());
        // the stopped service's end is what was asked: said, no error, nothing recording
        let mut k = m.clone();
        k.update(Msg::ServiceExited("signal 15".into()));
        assert!(!k.indicator().1 && !matches!(k.phase, Phase::Error(_)), "{:?}", k.phase);
        assert!(k.notice.as_deref().is_some_and(|n| n.contains("/v/aula.mp4")), "{:?}", k.notice);
        // its socket gone first (status refused), then its process seen gone, killed: still the true word, the file named
        let mut k = m.clone();
        k.update(Msg::DaemonUnavailable("not running".into()));
        assert!(k.stopping_service, "until its process is seen gone");
        k.update(Msg::ServiceExited("signal 9".into()));
        assert!(!k.stopping_service);
        let n = k.notice.clone().unwrap_or_default();
        assert!(n.contains("/v/aula.mp4") && !n.contains("signal 9") && !matches!(k.phase, Phase::Error(_)), "{n}");
        // let go, the service ends the recording itself first (its "stopped", or a late status), then exits: the end
        // still names the file, never "ended outside this app" nor nothing at all (T61)
        for first in [
            Msg::ServiceStopped { path: "/v/aula.mp4".into(), duration_s: Some(19.0) },
            Msg::Status(json!({"recording": false, "path": "/v/aula.mp4"})),
        ] {
            let mut e = m.clone();
            e.phase = Phase::Recording;
            e.update(first);
            assert_eq!(e.notice.as_deref(), Some(tr("Stopping the recording service that does not answer…")));
            e.update(Msg::ServiceExited("signal 15".into()));
            e.update(Msg::DaemonReady);
            let n = e.notice.clone().unwrap_or_default();
            assert!(n.contains("/v/aula.mp4"), "{n}");
        }
        // a new service answers: the file is still said, the restart no more
        k.update(Msg::DaemonReady);
        assert_eq!(
            k.notice.as_deref(),
            Some(
                trf(
                    "The recording service that did not answer was stopped. What it recorded is in {path} (the Recording page finishes it if needed).",
                    &[("path", "/v/aula.mp4".into())]
                )
                .as_str()
            )
        );
        // paused and silent: said paused
        let mut p = m.clone();
        p.phase = Phase::Recording;
        p.stats.paused = true;
        p.silent = Some((Instant::now(), "x".into()));
        assert_eq!(p.indicator(), (tr("PAUSED · the service is not answering…"), true));
        m.stopping_service = false;
        // it answers again: as before
        m.update(Msg::Status(json!({"recording": true, "path": "/v/aula.mp4"})));
        assert!(m.silent.is_none() && m.status_wait().is_zero());
        assert_ne!(m.indicator().0, tr("REC · the service is not answering…"));
        assert!(m.indicator().1);
    }

    /// Without a service that answers, the state never says "Ready", and Record pressed says why it cannot start (V02:
    /// "Pronto", and a press with no word); the reasons said on their own start with a capital, and the frozen
    /// service's banner does not say the same thing twice (T62).
    #[test]
    fn without_a_service_record_says_why_and_never_ready() {
        let mut m = Model::default();
        assert_eq!(m.indicator(), (tr("Service starting…"), false));
        m.update(Msg::DaemonUnavailable("o kalango-castd não foi encontrado".into()));
        assert_eq!(m.indicator(), (tr("Service unavailable"), false));
        assert_eq!(m.preview().body, "O kalango-castd não foi encontrado", "a reason on its own starts with a capital");
        m.update(Msg::StartRefused);
        let said = m.notice.clone().unwrap_or_default();
        assert_eq!(
            said,
            trf(
                "Record cannot start now: {why}.",
                &[("why", trf("the recording service is not available ({why})", &[("why", "o kalango-castd não foi encontrado".into())]))]
            )
        );
        assert_eq!(m.phase, Phase::Idle, "nothing started, no error");
        // the service answers: that word goes
        m.update(Msg::DaemonReady);
        assert_eq!(m.notice, None);
        assert_eq!(m.indicator(), (tr("Ready"), false));
        // there, but silent
        m.silent = Some((Instant::now(), tr("the recording service did not answer in time").into()));
        assert_eq!(m.indicator(), (tr("Service not answering"), false));
        // one that can start says nothing
        let mut r = ready();
        r.capture = CaptureState::Available;
        r.sources.monitors.push(MonitorInfo { connector: "DP-1".into(), name: "x".into(), width: 1, height: 1, refresh_hz: 60.0 });
        assert!(r.can_start() && r.start_blocker().is_none());
        // the frozen service's banner: "did not answer in time" is what "has not answered" says already
        let t0 = Instant::now();
        let mut f = ready();
        f.phase = Phase::Recording;
        f.silent = Some((t0, tr("the recording service did not answer in time").into()));
        let text = f.silence_text(t0 + Duration::from_secs(25)).unwrap();
        assert_eq!(text.matches(tr("the recording service did not answer in time")).count(), 0, "{text}");
        f.silent = Some((t0, "a conexão caiu".into()));
        assert!(f.silence_text(t0 + Duration::from_secs(25)).unwrap().contains("a conexão caiu"), "another reason is said");
    }

    /// The service says which request is the window's own (round 23: a request of the window answered after it gave up
    /// was shown as "another program's"): one it no longer waits for is withdrawn, never shown; one it waits for is its
    /// own; one the service says is not the window's is never shown as its own, whatever its id.
    #[test]
    fn the_services_word_tells_the_windows_own_request() {
        let t0 = Instant::now();
        let windows = |id: &str, window: bool| {
            let mut r = req(id, "t", t0);
            r.facts = Some(RequestFacts { program: "pid 1 · Kalango Cast".into(), window, ..RequestFacts::default() });
            r
        };
        // given up (a start that failed after 40 s without an answer): the late request is withdrawn
        let mut m = ready();
        m.phase = Phase::Error("o serviço não respondeu".into());
        assert_eq!(m.update(Msg::ConsentRequested(windows("late", true))), vec![Effect::Cancel("late".into())]);
        assert!(m.requests.is_empty() && m.consent_dialog().is_none(), "never shown");
        // waiting for another one of its own: that late one is withdrawn too
        let mut m = ready();
        m.update(Msg::StartClicked);
        m.update(consent_failed(Some("mine")));
        assert_eq!(m.update(Msg::ConsentRequested(windows("old", true))), vec![Effect::Cancel("old".into())]);
        // the one it waits for: its own
        assert!(m.update(Msg::ConsentRequested(windows("mine", true))).is_empty());
        assert!(m.consent_dialog().is_some_and(|(r, own)| r.request_id == "mine" && own));
        // the same id, but the service says another program asked: not its own
        let mut m = ready();
        m.update(Msg::StartClicked);
        m.update(consent_failed(Some("x")));
        m.update(Msg::ConsentRequested(windows("x", false)));
        assert!(m.consent_dialog().is_some_and(|(_, own)| !own));
    }

    /// What asks for `kind`, what the service's "held for the person" reply to it is, and what is sent again once allowed.
    fn ask_for(kind: Asked) -> (Msg, Effect) {
        match kind {
            Asked::Recording => (Msg::StartClicked, Effect::StartRecording),
            Asked::Preview => (Msg::PreviewClicked, Effect::StartPreview),
            Asked::Levels => (Msg::LevelsClicked { mic: true, sound: true }, Effect::AskLevels { mic: true, sound: true, ask: true }),
        }
    }

    fn held_for(kind: Asked, id: &str) -> Msg {
        match kind {
            Asked::Recording => consent_failed(Some(id)),
            Asked::Preview => preview_held(id),
            Asked::Levels => Msg::LevelsFailed { code: CONSENT_REQUIRED, message: "consent_required".into(), request_id: Some(id.into()) },
        }
    }

    /// The sound meters read nothing before the person allowed it (critic r1: they opened the microphone and the
    /// computer's sound as soon as their page showed): only a grant the service has (looked for, nobody asked), the
    /// person's yes to "Show levels" (only now: while their page shows; this session or always: by themselves), or a
    /// recording the person allowed lets them (a preview does not: it has no sound); a no, a request replaced or expired
    /// leaves them off and says why; the service going takes what it allowed with it.
    #[test]
    fn the_meters_read_nothing_before_the_person_allowed_it() {
        let t0 = Instant::now();
        let mut m = ready();
        assert_eq!(m.levels_allowed(), (false, false), "nothing before");
        // shown: a grant is looked for, nobody asked; none
        assert_eq!(m.update(Msg::LevelsWanted { mic: true, sound: false }), vec![Effect::AskLevels { mic: true, sound: false, ask: false }]);
        m.update(Msg::LevelsChecked { mic: true, sound: false, allowed: false });
        assert_eq!(m.levels_allowed(), (false, false));
        // "Show levels", only now: allowed while the page shows
        let (ask, again) = ask_for(Asked::Levels);
        assert_eq!(m.update(ask), vec![again.clone()]);
        assert_eq!(m.levels_allowed(), (false, false), "not before the answer");
        m.update(held_for(Asked::Levels, "lv"));
        let mut r = req("lv", "t-lv", t0);
        r.facts = Some(RequestFacts { window: true, scopes: vec![Scope::Session, Scope::Always], ..RequestFacts::default() });
        m.update(Msg::ConsentRequested(r));
        assert_eq!(allow_shown(&mut m), vec![Effect::Approve("t-lv".into())]);
        assert_eq!(m.update(Msg::Approved), vec![again.clone()]);
        assert_eq!(m.levels_allowed(), (false, false), "not before the service says so");
        m.update(Msg::LevelsAllowed { scope: "once".into() });
        assert_eq!(m.levels_allowed(), (true, true));
        m.update(Msg::LevelsHidden);
        assert_eq!(m.levels_allowed(), (false, false), "only now: gone with the page");
        // denied: off, and said
        m.update(Msg::LevelsClicked { mic: true, sound: true });
        m.update(held_for(Asked::Levels, "lv2"));
        m.update(Msg::ConsentRequested(req("lv2", "t-lv2", t0)));
        assert_eq!(m.update(Msg::Deny("lv2".into())), vec![Effect::Deny("t-lv2".into())]);
        assert_eq!((m.levels.clone(), m.levels_allowed()), (LevelsPhase::Off, (false, false)));
        assert_eq!(m.notice.as_deref(), Some(tr("You did not allow the sound levels: the meters stay off.")));
        // replaced before the answer: off, and said
        m.update(Msg::LevelsClicked { mic: true, sound: true });
        m.update(held_for(Asked::Levels, "lv3"));
        m.update(Msg::ConsentSuperseded { request_id: "lv3".into(), at: t0 });
        assert_eq!(m.levels, LevelsPhase::Off);
        // this session: by themselves while the page comes and goes
        m.update(Msg::LevelsClicked { mic: true, sound: true });
        m.update(Msg::LevelsAllowed { scope: "session".into() });
        m.update(Msg::LevelsHidden);
        assert_eq!(m.levels_allowed(), (true, true), "this session stays");
        assert!(m.update(Msg::LevelsWanted { mic: true, sound: true }).is_empty(), "allowed already: nothing asked");
        // a grant removed in Control: asked again when shown
        m.update(Msg::Revoked(Ok(())));
        assert_eq!(m.levels_allowed(), (false, false));
        // a grant the service has (the meters' own, or one to record): by themselves, for the sounds it covers
        m.update(Msg::LevelsChecked { mic: true, sound: false, allowed: true });
        assert_eq!(m.levels_allowed(), (true, false));
        assert_eq!(m.update(Msg::LevelsWanted { mic: true, sound: true }), vec![Effect::AskLevels { mic: true, sound: true, ask: false }]);
        // the service went: what it allowed went with it
        m.update(Msg::DaemonUnavailable("gone".into()));
        assert_eq!(m.levels_allowed(), (false, false));
        // a preview the person allowed shows the picture without sound (its dialog says so): no permission for the meters,
        // which still ask
        let mut m = ready();
        m.update(Msg::PreviewClicked);
        m.update(Msg::PreviewStarted { recording: false });
        assert_eq!(m.preview, PreviewPhase::On);
        assert_eq!(m.levels_allowed(), (false, false), "a preview is no permission for the sounds");
        assert_eq!(m.update(Msg::LevelsWanted { mic: true, sound: true }), vec![Effect::AskLevels { mic: true, sound: true, ask: false }]);
    }

    /// A request that expires leaves the screen and ends the ask it was for, whatever its kind (the window told the model
    /// the time only while its own recording waited: the preview's, the meters' and another program's dialog stayed up
    /// with "Expires in 0 s" and their asks never ended), and the window is told to tick while one waits.
    #[test]
    fn an_expired_request_leaves_the_screen_whatever_its_kind() {
        let t0 = Instant::now();
        let mut cases: Vec<(String, Model)> = Vec::new();
        for kind in Asked::ALL {
            let mut m = ready();
            assert!(!m.wants_ticks(), "nothing waits");
            let (ask, _) = ask_for(kind);
            m.update(ask);
            assert!(m.wants_ticks(), "{kind:?}: on its way");
            m.update(held_for(kind, "mine"));
            let mut r = req("mine", "t-mine", t0);
            r.facts = Some(RequestFacts { window: true, ..RequestFacts::default() });
            m.update(Msg::ConsentRequested(r));
            assert!(m.consent_dialog().is_some_and(|(r, own)| r.request_id == "mine" && own), "{kind:?}");
            assert!(m.wants_ticks(), "{kind:?}: shown");
            cases.push((format!("{kind:?}"), m));
        }
        let mut m = ready();
        m.update(Msg::ConsentRequested(req("other", "t-other", t0)));
        assert!(m.wants_ticks(), "another program's request waits");
        cases.push(("another program's".into(), m));
        for (what, mut m) in cases {
            for s in 0..=300 {
                if !m.wants_ticks() {
                    break;
                }
                m.update(Msg::Tick(t0 + Duration::from_secs(s)));
            }
            assert!(m.consent_dialog().is_none(), "{what}: still on the screen");
            assert!(!m.wants_ticks(), "{what}: still waits");
            assert!(m.phase != Phase::AwaitingConsent && m.preview != PreviewPhase::AwaitingConsent, "{what}");
            assert!(m.levels != LevelsPhase::AwaitingConsent, "{what}");
        }
    }

    /// Each of the window's own requests is known as what it asks (the dialog says nothing is recorded for a preview or
    /// the meters); another program's is none of them.
    #[test]
    fn each_own_request_is_known_by_its_kind() {
        let t0 = Instant::now();
        for kind in Asked::ALL {
            let mut m = ready();
            let (ask, _) = ask_for(kind);
            m.update(ask);
            m.update(held_for(kind, "mine"));
            assert_eq!(m.own_kind("mine"), Some(kind));
            m.update(Msg::ConsentRequested(req("other", "t-other", t0)));
            assert_eq!(m.own_kind("other"), None, "another program's");
            assert_eq!(m.own_kind("nobody"), None);
        }
    }

    /// Every kind of request the window makes, whatever the recording's phase (critic r1: the preview's own request came
    /// while nothing recorded and was withdrawn as "not waited for", so the preview never showed): the window's request is
    /// its own while that kind waits — on its way (the reply that names it not in yet) or held under that very id —, its
    /// push before or after that reply; one that no kind waits for is withdrawn, never shown.
    #[test]
    fn every_kind_of_the_windows_request_is_its_own_while_it_waits() {
        let t0 = Instant::now();
        let windows = |id: &str| {
            let mut r = req(id, &format!("t-{id}"), t0);
            r.facts = Some(RequestFacts { program: "Kalango Cast".into(), window: true, ..RequestFacts::default() });
            r
        };
        for kind in Asked::ALL {
            for before in [Phase::Idle, Phase::Error("o serviço não respondeu".into())] {
                for push_first in [true, false] {
                    let case = format!("{kind:?} after {before:?}, push first: {push_first}");
                    let mut m = ready();
                    m.phase = before.clone();
                    let (ask, again) = ask_for(kind);
                    assert_eq!(m.update(ask), vec![again.clone()], "{case}");
                    if push_first {
                        assert!(m.update(Msg::ConsentRequested(windows("mine"))).is_empty(), "{case}: on its way, it may be its own");
                        m.update(held_for(kind, "mine"));
                    } else {
                        m.update(held_for(kind, "mine"));
                        assert!(m.update(Msg::ConsentRequested(windows("mine"))).is_empty(), "{case}: held under this id");
                    }
                    assert!(m.consent_dialog().is_some_and(|(r, own)| own && r.request_id == "mine"), "{case}: {:?}", m.consent_dialog());
                    // one of the window's that no kind waits for (a start given up earlier): withdrawn
                    assert_eq!(m.update(Msg::ConsentRequested(windows("stale"))), vec![Effect::Cancel("stale".into())], "{case}");
                    assert!(m.consent_dialog().is_some_and(|(r, _)| r.request_id == "mine"), "{case}");
                    // allowed: the same ask is sent again
                    assert_eq!(allow_shown(&mut m), vec![Effect::Approve("t-mine".into())], "{case}");
                    assert_eq!(m.update(Msg::Approved), vec![again], "{case}");
                }
            }
            // nothing asked: the window's request is withdrawn
            let mut m = ready();
            assert_eq!(m.update(Msg::ConsentRequested(windows("late"))), vec![Effect::Cancel("late".into())], "{kind:?}");
        }
    }

    /// The status is the truth over a pushed event: a "recording_started" that the status asked afterwards does not
    /// confirm leaves no REC up; one pushed after the status was asked (it may have just started) stays until the next.
    #[test]
    fn the_status_wins_over_a_pushed_recording() {
        let t0 = Instant::now();
        let mut m = ready();
        m.update(Msg::ServiceRecording { path: "/v/fake.mp4".into(), at: t0 });
        assert!(m.indicator().1);
        m.status_asked = Some(t0 + Duration::from_millis(500));
        m.update(Msg::Status(json!({"recording": false})));
        assert!(!m.indicator().1, "a made-up recording does not stay");
        // asked before the push: the push may be newer, it stays until a status asked after it
        m.update(Msg::ServiceRecording { path: "/v/new.mp4".into(), at: t0 + Duration::from_secs(1) });
        m.update(Msg::Status(json!({"recording": false})));
        assert!(m.indicator().1, "a status older than the push decides nothing");
        m.status_asked = Some(t0 + Duration::from_secs(2));
        m.update(Msg::Status(json!({"recording": false, "starting": true})));
        assert!(m.indicator().1, "still starting");
        m.update(Msg::Status(json!({"recording": false})));
        assert!(!m.indicator().1);
    }

    /// A paused recording is said to be paused: the preview, and (in the window) the Mixer.
    #[test]
    fn a_paused_recording_is_said_paused() {
        let mut m = ready();
        m.phase = Phase::Recording;
        assert!(!m.paused());
        assert_eq!(m.preview().title, tr("Recording"));
        m.stats.paused = true;
        assert!(m.paused());
        assert_eq!(m.preview().title, tr("Paused"));
        assert_eq!(m.indicator().0, tr("PAUSED"));
    }

    /// The app's own service killed mid-recording: nothing says REC any more (header, Studio, Mixer), Stop has nothing
    /// to stop, the person is told the recording stopped with the service and where its file is; with no recording, a
    /// notice. A service that stops answering clears the same way.
    #[test]
    fn a_service_gone_mid_recording_clears_the_recording_and_says_where_the_file_is() {
        let now = Instant::now();
        let mut m = ready();
        m.phase = Phase::Recording;
        m.stats.path = "/v/aula.mp4".into();
        m.update(Msg::ServiceRecording { path: "/v/aula.mp4".into(), at: now });
        m.capture_now = Some((false, true));
        m.requests.push(req("other", "t", now));
        assert!(m.indicator().1 && m.can_stop());
        m.update(Msg::ServiceExited("signal 9".into()));
        assert!(!m.indicator().1, "no REC: {:?}", m.indicator());
        assert!(!m.can_stop());
        assert!(m.service_recording.is_none() && m.capture_now.is_none() && m.requests.is_empty());
        let Phase::Error(e) = &m.phase else { panic!("{:?}", m.phase) };
        assert!(e.contains("signal 9") && e.contains("/v/aula.mp4"), "{e}");
        assert!(matches!(m.daemon, DaemonState::Unavailable(_)));
        // another program's recording the service told us of: also cleared, also said
        let mut m = ready();
        m.update(Msg::ServiceRecording { path: "/v/outro.mp4".into(), at: now });
        m.update(Msg::ServiceExited("exit code 134".into()));
        assert!(!m.indicator().1);
        let Phase::Error(e) = &m.phase else { panic!("{:?}", m.phase) };
        assert!(e.contains("/v/outro.mp4"), "{e}");
        // nothing recording: a notice only; then why it is still not there; gone once a service answers
        let mut m = ready();
        m.update(Msg::ServiceExited("signal 9".into()));
        assert_eq!(m.phase, Phase::Idle);
        assert!(m.notice.as_deref().is_some_and(|n| n.contains("signal 9")));
        m.update(Msg::DaemonUnavailable("another program in its place".into()));
        assert!(m.notice.as_deref().is_some_and(|n| n.contains("another program in its place")), "{:?}", m.notice);
        m.update(Msg::DaemonReady);
        assert_eq!(m.notice, None);
        // a service that stops answering (not ours to watch): the indicator goes too
        let mut m = ready();
        m.update(Msg::ServiceRecording { path: "/v/x.mp4".into(), at: now });
        m.update(Msg::DaemonUnavailable("refused".into()));
        assert!(!m.indicator().1 && !m.can_stop());
    }

    /// As the consent handler, the push that describes our request can come a moment after the reply that names it: the
    /// wait is kept for that moment (5 s) and the request is ours when it comes; after it, with our request still absent
    /// (expired, answered elsewhere), the wait ends and says so.
    #[test]
    fn our_request_is_waited_for_a_moment_after_the_reply() {
        let t0 = Instant::now();
        let mut m = ready();
        m.update(Msg::HandlerRegistered);
        m.update(Msg::StartClicked);
        m.update(consent_failed(Some("mine")));
        m.update(Msg::Tick(t0));
        m.update(Msg::Tick(t0 + Duration::from_secs(4)));
        assert_eq!(m.phase, Phase::AwaitingConsent, "its push may still be on its way");
        m.update(Msg::ConsentRequested(req("mine", "a", t0)));
        assert!(m.consent_dialog().unwrap().1, "and it is ours when it comes");
        let mut m = ready();
        m.update(Msg::HandlerRegistered);
        m.update(Msg::StartClicked);
        m.update(consent_failed(Some("lost")));
        m.update(Msg::Tick(t0));
        m.update(Msg::Tick(t0 + Duration::from_secs(4)));
        assert_eq!(m.phase, Phase::AwaitingConsent);
        m.update(Msg::Tick(t0 + Duration::from_secs(6)));
        assert_eq!(m.phase, Phase::Idle, "never pushed: the wait ends after the moment");
        assert!(m.notice.is_some());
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
        assert_eq!(allow_shown(&mut m), vec![Effect::Approve("x".into())]);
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
        assert_eq!(allow_shown(&mut m), vec![Effect::Approve("t0k3n".into())]);
        assert!(m.update(Msg::Approved).is_empty(), "approving another program's request does not start our recording");
        assert_eq!(m.phase, Phase::Idle);
        assert!(m.consent_dialog().is_none());
        assert!(m.notice.is_some());
        m.update(Msg::ConsentRequested(req("agent2", "t2", t0)));
        assert_eq!(deny_shown(&mut m), vec![Effect::Deny("t2".into())]);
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

    /// "Allow" waits a second once a request is on the screen, whatever the window does with the button: a click or a
    /// key meant for what was there before never approves. Enter (the default button) and the focus go to "Allow" only
    /// for our own start; another program's request focuses "Deny" and is allowed by a click only.
    #[test]
    fn allow_waits_a_second_and_enter_is_only_for_our_own_start() {
        assert!(ALLOW_AFTER >= Duration::from_secs(1));
        let t0 = Instant::now();
        let second = t0 + ALLOW_AFTER;
        let just_before = second - Duration::from_millis(1);
        // another program's request
        let mut m = ready();
        m.update(Msg::ConsentRequested(req("agent", "ta", t0)));
        assert_eq!(m.dialog_keys(second), Some(DialogKeys { allow: false, deny: true, allow_is_default: false }), "not on the screen yet");
        m.dialog_shown("agent", t0);
        assert_eq!(m.dialog_keys(t0), Some(DialogKeys { allow: false, deny: true, allow_is_default: false }));
        assert_eq!(m.dialog_keys(just_before).map(|k| k.allow), Some(false));
        assert!(m.update(Msg::Allow { request_id: "agent".into(), at: t0 }).is_empty(), "too soon: a click meant for something else");
        assert!(m.update(Msg::Allow { request_id: "agent".into(), at: just_before }).is_empty());
        assert_eq!(m.dialog_keys(second), Some(DialogKeys { allow: true, deny: true, allow_is_default: false }), "never Enter for another program");
        assert_eq!(m.dialog_keys(t0 + Duration::from_secs(60)).map(|k| k.allow_is_default), Some(false));
        assert_eq!(m.update(Msg::Allow { request_id: "agent".into(), at: second }), vec![Effect::Approve("ta".into())]);
        assert_eq!(m.dialog_keys(second), Some(DialogKeys { allow: false, deny: false, allow_is_default: false }), "the answer is on its way");
        // a request that replaces it waits its own time, from its own showing
        let mut m = ready();
        m.update(Msg::ConsentRequested(req("a", "ta", t0)));
        m.dialog_shown("a", t0);
        assert_eq!(m.dialog_keys(second).map(|k| k.allow), Some(true));
        m.update(Msg::ConsentSuperseded { request_id: "a".into(), at: t0 });
        m.update(Msg::ConsentRequested(req("b", "tb", t0)));
        let t1 = t0 + Duration::from_secs(10);
        assert_eq!(m.dialog_keys(t1).map(|k| k.allow), Some(false), "b was never put on the screen");
        assert!(m.dialog_shown("b", t1), "it came where a was taken away: marked new");
        assert!(m.update(Msg::Allow { request_id: "b".into(), at: t1 }).is_empty());
        assert!(m.update(Msg::Allow { request_id: "b".into(), at: t1 + ALLOW_AFTER }).is_empty(), "a new one waits longer");
        assert_eq!(m.update(Msg::Allow { request_id: "b".into(), at: t1 + ALLOW_AFTER_NEW }), vec![Effect::Approve("tb".into())]);
        // our own start: after the second, Enter and the focus are on "Allow"
        let mut m = ready();
        m.update(Msg::StartClicked);
        m.update(Msg::ConsentRequested(req("mine", "tm", t0)));
        m.update(consent_failed(Some("mine")));
        m.dialog_shown("mine", t0);
        assert_eq!(m.dialog_keys(t0), Some(DialogKeys { allow: false, deny: true, allow_is_default: false }), "not even ours at once");
        assert_eq!(m.dialog_keys(second), Some(DialogKeys { allow: true, deny: true, allow_is_default: true }));
        assert!(m.update(Msg::Allow { request_id: "mine".into(), at: just_before }).is_empty());
        assert_eq!(m.update(Msg::Allow { request_id: "mine".into(), at: second }), vec![Effect::Approve("tm".into())]);
        assert!(Model::default().dialog_keys(second).is_none(), "no dialog");
    }

    /// Every opening of the dialog is a new showing: the same request, taken off the screen and shown again (the phase
    /// hid it, or the window closed and opened it), makes "Allow" wait its second again from the second showing.
    #[test]
    fn showing_the_same_request_again_waits_the_second_again() {
        let t0 = Instant::now();
        let t1 = t0 + Duration::from_secs(10);
        // the window closes the dialog and opens it again
        let mut m = ready();
        m.update(Msg::ConsentRequested(req("a", "ta", t0)));
        m.dialog_shown("a", t0);
        assert_eq!(m.dialog_keys(t0 + ALLOW_AFTER).map(|k| k.allow), Some(true));
        m.dialog_hidden();
        assert_eq!(m.dialog_keys(t1).map(|k| k.allow), Some(false), "off the screen: nothing to press");
        m.dialog_shown("a", t1);
        assert_eq!(m.dialog_keys(t1).map(|k| k.allow), Some(false), "shown again: the second starts again");
        assert!(m.update(Msg::Allow { request_id: "a".into(), at: t1 + ALLOW_AFTER / 2 }).is_empty());
        assert_eq!(m.update(Msg::Allow { request_id: "a".into(), at: t1 + ALLOW_AFTER }), vec![Effect::Approve("ta".into())]);
        // the window presents it again with no closing in between: a new showing all the same
        let mut m = ready();
        m.update(Msg::ConsentRequested(req("a", "ta", t0)));
        m.dialog_shown("a", t0);
        m.dialog_shown("a", t1);
        assert_eq!(m.dialog_keys(t1).map(|k| k.allow), Some(false), "the second counts from the last showing");
        assert!(m.update(Msg::Allow { request_id: "a".into(), at: t1 }).is_empty());
        // the phase hides it (our start in flight) and it comes back: a new showing too, even if the window did not say
        let mut m = ready();
        m.update(Msg::ConsentRequested(req("a", "ta", t0)));
        m.dialog_shown("a", t0);
        m.update(Msg::StartClicked);
        assert!(m.consent_dialog().is_none(), "hidden while our start is in flight");
        m.update(Msg::StartFailed { code: -32000, message: "no".into(), request_id: None, expires_in: None });
        assert_eq!(m.consent_dialog().map(|(r, _)| r.request_id.clone()), Some("a".into()), "back on the screen");
        assert_eq!(m.dialog_keys(t1).map(|k| k.allow), Some(false), "the first showing's second does not count");
        assert!(m.update(Msg::Allow { request_id: "a".into(), at: t1 }).is_empty());
        m.dialog_shown("a", t1);
        assert_eq!(m.dialog_keys(t1 + ALLOW_AFTER).map(|k| k.allow), Some(true));
    }

    /// "Deny" (and Esc, and closing the dialog) is for the request that was on the screen, like "Allow": never for one
    /// that replaced it meanwhile.
    #[test]
    fn deny_is_for_the_request_on_the_screen() {
        let t0 = Instant::now();
        let mut m = ready();
        m.update(Msg::ConsentRequested(req("old", "to", t0)));
        m.dialog_shown("old", t0);
        m.update(Msg::ConsentSuperseded { request_id: "old".into(), at: t0 });
        m.update(Msg::ConsentRequested(req("new", "tn", t0)));
        assert!(m.update(Msg::Deny("old".into())).is_empty(), "the Esc meant for the old one does not deny the new one");
        assert_eq!(m.consent_dialog().map(|(r, _)| r.request_id.clone()), Some("new".into()));
        assert_eq!(m.update(Msg::Deny("new".into())), vec![Effect::Deny("tn".into())]);
        assert!(m.consent_dialog().is_none());
    }

    #[test]
    fn a_replaced_request_disappears_and_ours_going_away_is_said() {
        let t0 = Instant::now();
        let mut m = ready();
        m.update(Msg::ConsentRequested(req("a", "ta", t0)));
        m.update(Msg::ConsentSuperseded { request_id: "a".into(), at: t0 });
        assert!(m.consent_dialog().is_none());
        m.update(Msg::ConsentRequested(req("b", "tb", t0)));
        assert_eq!(m.consent_dialog().unwrap().0.token, "tb");
        // ours is replaced by another program's request while we wait
        let mut m = ready();
        m.update(Msg::StartClicked);
        m.update(Msg::ConsentRequested(req("mine", "tm", t0)));
        m.update(consent_failed(Some("mine")));
        assert!(m.consent_dialog().unwrap().1);
        m.update(Msg::ConsentSuperseded { request_id: "mine".into(), at: t0 });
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
        assert_eq!(deny_shown(&mut m), vec![Effect::Deny("t0k3n".into())]);
        assert_eq!(m.phase, Phase::Idle);
        assert!(m.notice.is_some());
        assert!(m.can_start());
        assert!(allow_shown(&mut m).is_empty());
        assert!(m.update(Msg::Deny("mine".into())).is_empty());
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

    /// With a daemon the app did not start (we are not its consent handler), our request is asked on the daemon's
    /// terminal: the app waits as long as the daemon said the request lives (not 5 s), asks again now and then naming
    /// it, starts when the person allowed it, and says it expired only when it did.
    #[test]
    fn without_being_the_handler_we_wait_as_long_as_the_daemon_says_and_ask_again() {
        let t0 = Instant::now();
        let at = |s: u64| t0 + Duration::from_secs(s);
        let held = |ttl: u64| Msg::StartFailed {
            code: CONSENT_REQUIRED,
            message: "consent_required".into(),
            request_id: Some("mine".into()),
            expires_in: Some(Duration::from_secs(ttl)),
        };
        let waiting = || {
            let mut m = ready();
            m.update(Msg::HandlerUnavailable("not ours".into()));
            m.update(Msg::StartClicked);
            m.update(held(90));
            m
        };
        let mut m = waiting();
        assert_eq!(m.phase, Phase::AwaitingConsent);
        assert!(m.preview().body.contains("kalango-cast approve"), "{}", m.preview().body);
        assert!(m.consent_dialog().is_none(), "nothing to answer here");
        assert!(m.update(Msg::Tick(t0)).is_empty(), "the first tick starts the clock");
        assert!(m.update(Msg::Tick(at(1))).is_empty());
        assert_eq!(m.update(Msg::Tick(t0 + ASK_AGAIN_EVERY)), vec![Effect::AskAgain("mine".into())]);
        assert!(m.update(Msg::Tick(t0 + ASK_AGAIN_EVERY + Duration::from_millis(500))).is_empty(), "not more often");
        // still held: that answer changes nothing
        assert!(m.update(held(87)).is_empty());
        assert_eq!(m.phase, Phase::AwaitingConsent);
        m.update(Msg::Tick(at(6)));
        assert_eq!(m.phase, Phase::AwaitingConsent, "not expired after 5 s: the code is valid as long as the daemon said");
        m.update(Msg::Tick(at(89)));
        assert_eq!(m.phase, Phase::AwaitingConsent);
        m.update(Msg::Tick(at(90)));
        assert_eq!(m.phase, Phase::Idle, "expired when the daemon said it would");
        assert_eq!(m.notice.as_deref(), Some(tr("The request expired without an answer: nothing was recorded.")));
        // allowed on the terminal: asking again starts it
        let mut m = waiting();
        m.update(Msg::Tick(t0));
        assert_eq!(m.update(Msg::Tick(at(2))), vec![Effect::AskAgain("mine".into())]);
        m.update(Msg::Started { at: at(2), status: json!({"encoder": "nvenc"}) });
        assert!(m.is_recording());
        // denied (or replaced) on the terminal: asking again is told so, and that is said
        let mut m = waiting();
        m.update(Msg::Tick(t0));
        m.update(Msg::Tick(at(2)));
        let gone = "This request is no longer waiting";
        m.update(Msg::StartFailed { code: -32000, message: gone.into(), request_id: None, expires_in: None });
        assert_eq!(m.phase, Phase::Idle);
        assert_eq!(m.notice.as_deref(), Some(gone));
        // as its handler, the request comes to us: not here 5 s after the reply, it is gone
        let mut m = ready();
        m.update(Msg::HandlerRegistered);
        m.update(Msg::StartClicked);
        m.update(held(120));
        m.update(Msg::Tick(t0));
        assert!(m.update(Msg::Tick(at(4))).is_empty(), "no asking again: the dialog is the way");
        m.update(Msg::Tick(at(5)));
        assert_eq!(m.phase, Phase::Idle);
    }

    /// The Mixer says what the recording in progress captures, as its status says (another program's included), never
    /// the window's switches; nothing once nothing records, or while the status says it is not recording.
    #[test]
    fn what_the_recording_captures_comes_from_its_status() {
        let t0 = Instant::now();
        let mut m = ready();
        // another program's recording with no sound at all, whatever this window's profile says
        m.update(Msg::ServiceRecording { path: "/v/theirs.mp4".into(), at: t0 });
        assert_eq!(m.capture_now, None, "nothing said before its status");
        m.update(Msg::Status(json!({"recording": true, "captures_desktop": false, "captures_mic": false})));
        assert_eq!(m.capture_now, Some((false, false)));
        m.update(Msg::Status(json!({"recording": true, "captures_desktop": false, "captures_mic": true})));
        assert_eq!(m.capture_now, Some((false, true)));
        // a status that says nothing records (or starts), or says nothing of it: nothing claimed
        m.update(Msg::Status(json!({"recording": false, "captures_desktop": true, "captures_mic": true})));
        assert_eq!(m.capture_now, None);
        m.update(Msg::Status(json!({"recording": true, "captures_desktop": true, "captures_mic": true})));
        m.update(Msg::Status(json!({"recording": true})));
        assert_eq!(m.capture_now, None);
        // it ends: nothing records, nothing to say
        m.update(Msg::Status(json!({"recording": true, "captures_desktop": true, "captures_mic": false})));
        assert_eq!(m.capture_now, Some((true, false)));
        m.update(Msg::ServiceStopped { path: "/v/theirs.mp4".into(), duration_s: None });
        assert_eq!(m.capture_now, None);
    }

    /// A microphone that gives nothing is said while the recording takes it, until it gives something again; muted, off or
    /// with the recording over, there is nothing to say; only silence is not "nothing".
    #[test]
    fn a_microphone_that_gives_nothing_is_said() {
        let mut m = ready();
        m.update(Msg::ServiceRecording { path: "/v/a.mp4".into(), at: Instant::now() });
        let st = |signal: &str, mic: bool, muted: bool| json!({"recording": true, "captures_desktop": true, "captures_mic": mic, "muted_desktop": false, "muted_mic": muted, "mic_signal": signal});
        for (v, nothing) in [
            (st("sound", true, false), false),
            (st("nothing", true, false), true),
            (st("sound", true, false), false),
            (st("silence", true, false), false),
            (st("nothing", false, false), false),
            (st("nothing", true, true), false),
        ] {
            m.update(Msg::Status(v.clone()));
            assert_eq!(m.mic_text().is_some(), nothing, "{v}");
        }
        m.update(Msg::Status(st("silence", true, false)));
        assert_eq!(m.mic_now(), MicSignal::Silence);
        m.update(Msg::Status(st("nothing", true, false)));
        m.update(Msg::ServiceStopped { path: "/v/a.mp4".into(), duration_s: None });
        assert_eq!(m.mic_text(), None);
    }

    /// Where the person allows our own request, said truthfully: in the dialog of the other Kalango Cast window that is
    /// the service's handler, or on the terminal of a service started by hand.
    #[test]
    fn the_second_window_says_where_to_allow() {
        let mut m = ready();
        m.update(Msg::HandlerElsewhere("taken".into()));
        m.update(Msg::StartClicked);
        m.update(consent_failed(Some("mine")));
        assert_eq!(m.phase, Phase::AwaitingConsent);
        let body = m.preview().body;
        assert!(body.contains(tr("Another Kalango Cast window is the one that asks for this recording service: allow the recording in that window's dialog. Nothing is recorded until you allow it.")), "{body}");
        assert!(!body.contains("kalango-cast approve"), "{body}");
        // a service started by hand: its terminal
        let mut m = ready();
        m.update(Msg::HandlerUnavailable("not ours".into()));
        m.update(Msg::StartClicked);
        m.update(consent_failed(Some("mine")));
        assert!(m.preview().body.contains("kalango-cast approve"));
    }

    /// "Deny and do not ask again" is for another program's request on the screen only (our own start is the person's:
    /// plain "Deny"), and goes to the service as such.
    #[test]
    fn deny_and_do_not_ask_again_is_for_another_programs_request() {
        let t0 = Instant::now();
        let mut m = ready();
        m.update(Msg::ConsentRequested(req("theirs", "tt", t0)));
        m.dialog_shown("theirs", t0);
        let block = |id: &str, at| Msg::DenyAndBlock { request_id: id.into(), at };
        assert!(m.update(block("theirs", t0)).is_empty(), "not armed yet: a key meant for something else");
        assert!(m.update(block("other", t0 + ALLOW_AFTER)).is_empty(), "not the one on the screen");
        assert_eq!(m.update(block("theirs", t0 + ALLOW_AFTER)), vec![Effect::DenyAndBlock("tt".into())]);
        assert!(m.consent_dialog().is_none());
        // our own start: never blocked (only plain "Deny")
        let mut m = ready();
        m.update(Msg::StartClicked);
        m.update(consent_failed(Some("mine")));
        m.update(Msg::ConsentRequested(req("mine", "tm", t0)));
        assert!(m.consent_dialog().is_some_and(|(_, own)| own));
        m.dialog_shown("mine", t0);
        assert!(m.update(Msg::DenyAndBlock { request_id: "mine".into(), at: t0 + ALLOW_AFTER }).is_empty());
        assert_eq!(m.update(Msg::Deny("mine".into())), vec![Effect::Deny("tm".into())]);
    }

    /// A request that comes where another was taken away before the person answered (withdrawn, replaced, expired) is a
    /// new dialog marked new, whose "Allow" waits [`ALLOW_AFTER_NEW`]: a click meant for the one that was there never
    /// lands on it. Long after, or after the person's own answer, a request is not marked. "Allow" counts from the
    /// showing of the very request on the screen.
    #[test]
    fn a_request_where_another_was_taken_away_is_marked_new_and_waits_longer() {
        let t0 = Instant::now();
        let s = |n: u64| Duration::from_millis(n);
        let mut m = ready();
        m.update(Msg::ConsentRequested(req("q1", "t1", t0)));
        assert!(!m.dialog_shown("q1", t0), "the first is not new");
        assert_eq!(m.arming(), ALLOW_AFTER);
        // its program withdraws it 2 s later and asks again (or another replaces it)
        m.update(Msg::ConsentSuperseded { request_id: "q1".into(), at: t0 + s(2000) });
        m.update(Msg::ConsentRequested(req("q2", "t2", t0 + s(2050))));
        assert!(m.dialog_shown("q2", t0 + s(2100)), "marked new");
        assert!(ALLOW_AFTER_NEW >= Duration::from_secs(3));
        let keys = |m: &Model, at| m.dialog_keys(at).unwrap().allow;
        assert!(!keys(&m, t0 + s(2100) + ALLOW_AFTER), "not after the usual second");
        assert!(m.update(Msg::Allow { request_id: "q2".into(), at: t0 + s(3900) }).is_empty(), "the click meant for q1");
        assert!(keys(&m, t0 + s(2100) + ALLOW_AFTER_NEW));
        // the person answers it: the next one is not new
        m.update(Msg::Deny("q2".into()));
        m.update(Msg::ConsentRequested(req("q3", "t3", t0 + s(9000))));
        m.update(Msg::Tick(t0 + s(9000)));
        assert!(!m.dialog_shown("q3", t0 + s(9100)), "after the person's own answer");
        let mut m = ready();
        m.update(Msg::ConsentRequested(req("q1", "t1", t0)));
        m.dialog_shown("q1", t0);
        m.update(Msg::ConsentSuperseded { request_id: "q1".into(), at: t0 });
        m.update(Msg::ConsentRequested(req("q2", "t2", t0)));
        assert!(!m.dialog_shown("q2", t0 + NEW_MARK_WINDOW), "long after: not marked");
        // expired on the screen: the next is new
        let mut m = ready();
        let mut short = req("q1", "t1", t0);
        short.ttl = s(500);
        m.update(Msg::ConsentRequested(short));
        m.dialog_shown("q1", t0);
        m.update(Msg::Tick(t0 + s(600)));
        m.update(Msg::ConsentRequested(req("q2", "t2", t0 + s(700))));
        assert!(m.dialog_shown("q2", t0 + s(700)));
        // "Allow" counts from the showing of the request on the screen, never of another
        let mut m = ready();
        m.update(Msg::ConsentRequested(req("b", "tb", t0)));
        m.dialog_shown("a", t0);
        assert!(!keys(&m, t0 + s(5000)), "b was never shown");
    }

    /// The indicator follows the service's own word (pushed on the connection checked to be it): a recording it says
    /// runs shows the red dot and can be stopped here, also when this window did not start it or lost track of its own
    /// (a reply that could not be trusted); a refused impostor changes nothing but the warning, and never ends ours.
    #[test]
    fn the_indicator_follows_the_service_and_an_impostor_changes_nothing() {
        let t0 = Instant::now();
        let mut m = ready();
        assert_eq!(m.indicator(), (tr("Ready"), false));
        assert!(!m.can_stop());
        // another program's recording, approved here: the dot shows, with its time, and it can be stopped
        m.update(Msg::ServiceRecording { path: "/v/theirs.mp4".into(), at: t0 });
        assert_eq!(m.indicator(), (tr("REC · the service is recording"), true));
        assert_eq!(m.elapsed_seconds(t0 + Duration::from_secs(7)), 7);
        assert!(m.can_stop());
        assert_eq!(m.update(Msg::StopClicked), vec![Effect::StopRecording]);
        assert_eq!(m.phase, Phase::Stopping);
        m.update(Msg::ServiceStopped { path: "/v/theirs.mp4".into(), duration_s: None });
        m.update(Msg::Stopped { path: "/v/theirs.mp4".into(), duration_s: 7.0, problem: None });
        assert_eq!(m.indicator(), (tr("Ready"), false));
        // our own recording: a reply from another program at the socket is refused (Impostor) and changes nothing
        let mut m = ready();
        m.update(Msg::StartClicked);
        m.update(Msg::Started { at: t0, status: json!({"path": "/v/ours.mp4"}) });
        m.update(Msg::ServiceRecording { path: "/v/ours.mp4".into(), at: t0 });
        m.update(Msg::Impostor("another program".into()));
        assert!(m.is_recording(), "still recording");
        assert_eq!(m.notice.as_deref(), Some("another program"));
        // the stop failed (no service answered): the dot stays, as the service says, and it can be stopped again
        m.update(Msg::StopClicked);
        m.update(Msg::StopFailed("another program".into()));
        assert!(matches!(m.phase, Phase::Error(_)));
        assert!(m.indicator().1, "the service still records");
        assert!(m.can_stop());
        // the service says it stopped: only then the dot goes
        m.update(Msg::ServiceStopped { path: "/v/ours.mp4".into(), duration_s: None });
        assert!(!m.indicator().1);
        // a start refused because another program is at the socket fails, with no request labelled ours
        let mut m = ready();
        m.update(Msg::StartClicked);
        m.update(Msg::Impostor("another program".into()));
        assert_eq!(m.phase, Phase::Error("another program".into()));
        assert!(m.own_request.is_none() && m.consent_dialog().is_none());
        // ours, stopped by somebody else: said so
        let mut m = ready();
        m.update(Msg::StartClicked);
        m.update(Msg::Started { at: t0, status: json!({"path": "/v/ours.mp4"}) });
        m.update(Msg::ServiceStopped { path: "/v/ours.mp4".into(), duration_s: None });
        assert_eq!(m.phase, Phase::Idle);
        assert!(m.notice.is_some());
    }

    /// Whatever a flood sends, the window keeps a few requests (the daemon holds one at a time), never ours among the
    /// ones it lets go.
    #[test]
    fn a_flood_of_requests_keeps_a_few_and_never_drops_ours() {
        let t0 = Instant::now();
        let mut m = ready();
        m.update(Msg::StartClicked);
        m.update(Msg::ConsentRequested(req("mine", "tm", t0)));
        m.update(consent_failed(Some("mine")));
        for i in 0..10_000 {
            m.update(Msg::ConsentRequested(req(&format!("flood{i}"), "t", t0)));
        }
        assert!(m.requests.len() <= MAX_REQUESTS, "{}", m.requests.len());
        assert!(m.requests.iter().any(|r| r.request_id == "mine"));
        assert_eq!(m.consent_dialog().map(|(r, own)| (r.request_id.clone(), own)), Some(("mine".into(), true)));
    }

    /// A microphone that gave nothing (unplugged) and gives sound again is said back (F26), once; muted or paused, its
    /// silence was the person's doing and nothing is said.
    #[test]
    fn a_microphone_back_is_said() {
        let back = tr("The microphone is back: what it captures is recorded again");
        let t0 = Instant::now();
        let recording = || {
            let mut m = ready();
            m.update(Msg::StartClicked);
            m.update(Msg::Started { at: t0, status: json!({}) });
            m
        };
        let st = |signal: &str, muted: bool| json!({"recording": true, "captures_desktop": true, "captures_mic": true, "muted_mic": muted, "mic_signal": signal});
        let mut m = recording();
        m.update(Msg::Status(st("nothing", false)));
        assert!(m.mic_text().is_some());
        m.update(Msg::Status(st("sound", false)));
        assert_eq!(m.mic_text(), None);
        assert_eq!(m.notice.as_deref(), Some(back));
        assert!(m.notice_is_done());
        m.notice = None;
        m.update(Msg::Status(st("sound", false)));
        assert_eq!(m.notice, None, "said once");
        // back in a quiet room (or muted in the system): its silence comes, it is back all the same
        let mut m = recording();
        m.update(Msg::Status(st("nothing", false)));
        m.update(Msg::Status(st("silence", false)));
        assert_eq!(m.notice.as_deref(), Some(back));
        // muted while it gave nothing: the person's doing, not the microphone back
        let mut m = recording();
        m.update(Msg::Status(st("nothing", false)));
        m.update(Msg::Status(st("nothing", true)));
        assert_eq!(m.notice, None);
        m.update(Msg::Status(st("sound", true)));
        assert_eq!(m.notice, None);
    }

    /// A source whose picture stopped (or never came) is said while the recording goes, as a warning with what to do,
    /// and said back when pictures come again (F1, F11: the picture stopped and the app showed REC as if all went well).
    #[test]
    fn a_source_that_sends_no_picture_is_said_at_once_and_said_back() {
        let t0 = Instant::now();
        let mut m = ready();
        let screen = json!({"kind": "monitor", "connector": "Virtual-1"});
        let name = trf("Screen {name}", &[("name", "Virtual-1".into())]);
        m.update(Msg::StartClicked);
        m.update(Msg::Started { at: t0, status: json!({}) });
        m.update(Msg::Status(json!({"recording": true, "stalled_sources": []})));
        assert_eq!(m.stalled_text(), None);
        m.update(Msg::Status(json!({"recording": true, "stalled_sources": [{"source": screen, "still_s": 12}]})));
        let text = m.stalled_text().expect("said");
        assert!(text.starts_with(&sentence(name.clone())) && text.contains("12") && text.ends_with('.'), "{text}");
        assert_eq!(
            text,
            format!("{}.", sentence(trf(
                "{source} has sent no new picture for {seconds} s: the recording keeps showing its last one. If something on it should be moving, its capture stopped (a screen turned off or locked, a window minimised): stop and record again",
                &[("source", name.clone()), ("seconds", "12".into())],
            )))
        );
        // a status without the field (an older engine) changes nothing
        m.update(Msg::Status(json!({"recording": true})));
        assert!(m.stalled_text().is_some());
        // a camera that never sent anything joins it: both said, each as it is
        let cam = json!({"kind": "camera", "node": "lab-cam"});
        m.update(Msg::Status(
            json!({"recording": true, "stalled_sources": [{"source": screen, "still_s": 13}, {"source": cam, "still_s": 4, "never": true}]}),
        ));
        let both = m.stalled_text().unwrap();
        assert!(both.contains(&trf("Camera {name}", &[("name", "lab-cam".into())])) && both.contains("13"), "{both}");
        // pictures again: said back (a check), and no warning any more
        m.update(Msg::Status(json!({"recording": true, "stalled_sources": [{"source": cam, "still_s": 5, "never": true}]})));
        assert_eq!(m.notice, Some(sentence(trf("{source} sends pictures again", &[("source", name)]))));
        assert!(m.notice_is_done());
        m.update(Msg::Status(json!({"recording": true, "stalled_sources": []})));
        assert_eq!(m.stalled_text(), None);
        // only while it records
        m.update(Msg::Status(json!({"recording": true, "stalled_sources": [{"source": cam, "still_s": 9, "never": true}]})));
        m.update(Msg::StopClicked);
        assert_eq!(m.stalled_text(), None);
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
        m.update(Msg::StartFailed { code: CONSENT_REQUIRED, message: "approval required".into(), request_id: Some("rec".into()), expires_in: None });
        assert_eq!(m.phase, Phase::AwaitingConsent);
        assert_eq!(m.preview, PreviewPhase::On, "the preview goes on while the person reads");
        let (r, own) = m.consent_dialog().expect("the dialog");
        assert!(own, "our own request");
        assert!(clip_what(&r.what).contains("Microfone: dispositivo padrão"), "the dialog says what is asked: {}", r.what);
        assert_eq!(allow_shown(&mut m), vec![Effect::Approve("tok".into())]);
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
        m.update(Msg::StartFailed { code: -32000, message: "folder not yours".into(), request_id: None, expires_in: None });
        assert_eq!(m.phase, Phase::Error("folder not yours".into()));
        assert!(m.can_start(), "trying again is allowed from an error");
        m.update(Msg::BannerAction(Instant::now()));
        assert_eq!(m.phase, Phase::Idle);
        m.update(Msg::StartClicked);
        m.update(Msg::ConsentRequested(req("mine", "t", t0)));
        m.update(consent_failed(Some("mine")));
        allow_shown(&mut m);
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
        // our service's longest text (a 4096-character folder, escaped, last) is shown whole
        let folder = format!("Pasta: \"{}\"", "\\\\".repeat(4096));
        let ours = format!("Modo: x\nArquivo: \"a.mp4\"\nFonte: {}\nSom do computador: y\nMicrofone: z\nVídeo: v\n{folder}", "w".repeat(900));
        assert_eq!(clip_what(&ours), ours, "nothing cut");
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
            muted: false,
            scene: None,
            app_audio: Vec::new(),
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
        // muted from the start (the panic key while it waited): said only then
        assert!(cfg(Profile::Work).to_params().get("muted").is_none());
        let muted = StartConfig { muted: true, ..cfg(Profile::Work) };
        assert_eq!(muted.to_params()["muted"], json!({"desktop": true, "mic": true}));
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
        // (said as a sentence: its first letter up)
        assert!(p.body.contains("No ScreenCast service on the bus"), "the real reason is shown: {p:?}");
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
        assert!(gone.preview().body.to_lowercase().contains("connection refused"), "{:?}", gone.preview());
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

    /// "For how long": what the person chose for the request on the screen, and only what the service offers who asks;
    /// anything else is "only now".
    #[test]
    fn the_chosen_scope_is_sent_only_when_the_service_offers_it() {
        let t = Instant::now();
        let with = |scopes: Vec<Scope>| {
            let mut m = ready();
            let mut r = req("r1", "tk", t);
            r.facts = Some(RequestFacts { program: "pid 7 · /usr/bin/obs".into(), scopes, ..RequestFacts::default() });
            m.update(Msg::ConsentRequested(r));
            m
        };
        // another program, offered its session: chosen, sent
        let mut m = with(vec![Scope::Session]);
        m.update(Msg::ScopeChosen { request_id: "r1".into(), scope: Scope::Session });
        assert_eq!(allow_shown(&mut m), vec![Effect::ApproveFor("tk".into(), Scope::Session)]);
        // "always" it is not offered: only now
        let mut m = with(vec![Scope::Session]);
        m.update(Msg::ScopeChosen { request_id: "r1".into(), scope: Scope::Always });
        assert_eq!(allow_shown(&mut m), vec![Effect::Approve("tk".into())]);
        // nothing longer offered: only now
        let mut m = with(vec![]);
        m.update(Msg::ScopeChosen { request_id: "r1".into(), scope: Scope::Session });
        assert_eq!(allow_shown(&mut m), vec![Effect::Approve("tk".into())]);
        // chosen for another request (not the one on the screen): only now
        let mut m = with(vec![Scope::Session, Scope::Always]);
        m.update(Msg::ScopeChosen { request_id: "other".into(), scope: Scope::Always });
        assert_eq!(allow_shown(&mut m), vec![Effect::Approve("tk".into())]);
        // this window, offered always: chosen, sent
        let mut m = with(vec![Scope::Session, Scope::Always]);
        m.update(Msg::ScopeChosen { request_id: "r1".into(), scope: Scope::Always });
        assert_eq!(allow_shown(&mut m), vec![Effect::ApproveFor("tk".into(), Scope::Always)]);
        // nothing chosen: only now
        let mut m = with(vec![Scope::Session, Scope::Always]);
        assert_eq!(allow_shown(&mut m), vec![Effect::Approve("tk".into())]);
    }

    /// The list of the programs allowed for longer: asked for when wanted, kept as the service says (or why not), a
    /// removal asked of the service and the list asked again whatever its answer; a recording allowed without asking is
    /// said.
    #[test]
    fn the_grants_list_follows_the_service() {
        let mut m = ready();
        assert_eq!(m.update(Msg::GrantsWanted), vec![Effect::ListGrants]);
        let row = GrantRow {
            key: "always:window".into(),
            scope: "always".into(),
            window: true,
            levels: false,
            pid: None,
            path: String::new(),
            mic: true,
            sound: true,
            others: Vec::new(),
        };
        let v = m.grants_version;
        m.update(Msg::GrantsListed(Ok(vec![row.clone()])));
        assert_eq!((m.grants.clone(), m.grants_note.clone(), m.grants_version), (vec![row.clone()], None, v + 1));
        assert_eq!(m.update(Msg::RevokeGrant("always:window".into())), vec![Effect::Revoke("always:window".into())]);
        assert_eq!(m.update(Msg::Revoked(Err("no".into()))), vec![Effect::ListGrants]);
        assert_eq!(m.grants_note.as_deref(), Some("no"));
        assert_eq!(m.update(Msg::Revoked(Ok(()))), vec![Effect::ListGrants]);
        m.update(Msg::GrantsListed(Ok(vec![])));
        assert!(m.grants.is_empty() && m.grants_note.is_none());
        m.update(Msg::GrantsListed(Err("not the handler".into())));
        assert_eq!(m.grants_note.as_deref(), Some("not the handler"));
        // during our start: said, and still said once it started
        m.update(Msg::StartByHand);
        m.update(Msg::AutoApproved { program: "pid 7 · \"/usr/bin/obs\"".into(), scope: "session".into() });
        m.update(Msg::Started { at: Instant::now(), status: serde_json::json!({"recording": true}) });
        assert!(m.notice.as_deref().is_some_and(|n| n.contains("/usr/bin/obs") && n.contains(tr("this session"))), "{:?}", m.notice);
        // our own start, allowed always: its answer says so (its event may not have come)
        let mut m = ready();
        m.update(Msg::StartByHand);
        m.update(Msg::Started { at: Instant::now(), status: serde_json::json!({"recording": true, "allowed_without_asking": "always"}) });
        assert!(
            m.notice.as_deref().is_some_and(|n| n.contains(tr("always for this app")) && n.contains(tr("Kalango Cast (this window)"))),
            "{:?}",
            m.notice
        );
    }

    /// "By hand" is carried by the start the person made alone: a start that comes any other way (relayed: a script,
    /// obs-websocket, an agent), even right after a click, is not (security review: it was state the next start read).
    #[test]
    fn only_the_start_made_by_hand_says_so() {
        let mut m = ready();
        assert_eq!(m.update(Msg::StartByHand), vec![Effect::StartRecordingByHand]);
        let mut m = ready();
        assert_eq!(m.update(Msg::StartClicked), vec![Effect::StartRecording], "relayed: not by hand");
        // a start while one is starting: nothing, by hand or not
        assert!(m.update(Msg::StartByHand).is_empty());
    }

    /// What the panic key acts on: anything that records (this window's, another program's), then a start under way.
    #[test]
    fn the_panic_key_sees_whatever_records() {
        use crate::panic_key::Stage;
        let mut m = Model::default();
        assert_eq!(m.panic_stage(), Stage::Nothing);
        for (phase, stage) in [
            (Phase::Starting, Stage::Starting),
            (Phase::AwaitingConsent, Stage::Starting),
            (Phase::Recording, Stage::Own),
            (Phase::Stopping, Stage::Own),
            (Phase::Error("x".into()), Stage::Nothing),
        ] {
            m.phase = phase;
            assert_eq!(m.panic_stage(), stage, "{:?}", m.phase);
        }
        m.phase = Phase::Idle;
        m.service_recording = Some(("/v/another.mp4".into(), Instant::now()));
        assert_eq!(m.panic_stage(), Stage::Other, "another program's");
        m.phase = Phase::AwaitingConsent;
        assert_eq!(m.panic_stage(), Stage::Other, "another program's, while ours waits");
        m.phase = Phase::Starting;
        assert_eq!(m.panic_stage(), Stage::Starting, "said to have started before the start's own answer: held until that");
        m.phase = Phase::Recording;
        assert_eq!(m.panic_stage(), Stage::Own);
        (m.phase, m.service_recording, m.capture_now) = (Phase::Idle, None, Some((true, true)));
        assert_eq!(m.panic_stage(), Stage::Other, "by its status");
    }

    /// What is muted follows the service: its answer, and its status; but a status asked before the answer came knows
    /// nothing of it (the window never says "not muted", nor lets the captions speak, for a moment).
    #[test]
    fn a_status_older_than_the_mute_does_not_unmute() {
        let t0 = Instant::now();
        let at = |ms: u64| t0 + Duration::from_millis(ms);
        let status =
            |muted: bool| json!({"recording": true, "captures_desktop": true, "captures_mic": true, "muted_desktop": muted, "muted_mic": muted});
        let mut m = Model { daemon: DaemonState::Ready, phase: Phase::Recording, ..Model::default() };
        m.status_asked = Some(at(0));
        m.update(Msg::Status(status(false)));
        assert_eq!(m.muted_now, (false, false));
        // asked at 100, muted (answered) at 150, and only then the status of 100 comes
        m.status_asked = Some(at(100));
        m.update(Msg::Muted { at: at(150), muted: Ok((true, true)) });
        m.update(Msg::Status(status(false)));
        assert_eq!(m.muted_now, (true, true), "the status is of before");
        m.status_asked = Some(at(1100));
        m.update(Msg::Status(status(false)));
        assert_eq!(m.muted_now, (false, false), "a newer one is the truth");
        m.status_asked = Some(at(2100));
        m.update(Msg::Status(status(true)));
        assert_eq!(m.muted_now, (true, true));
        m.update(Msg::Muted { at: at(2200), muted: Err("no".into()) });
        assert_eq!((m.muted_now, m.notice.as_deref()), ((true, true), Some("no")));
        // nothing records any more: nothing is muted
        m.update(Msg::Status(json!({"recording": false})));
        assert_eq!(m.muted_now, (false, false));
    }
}
