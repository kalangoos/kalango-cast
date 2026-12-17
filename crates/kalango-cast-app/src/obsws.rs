//! The obs-websocket 5 protocol, for the Stream Deck, macros and apps that already speak it. A small server inside the
//! app (the studio the person sees), off by default. Only this machine may connect unless the person allows the local
//! network; every client must authenticate (the protocol's SHA-256 challenge, with a password generated here and
//! kept in a private file). Starting a recording through it goes through the same flow as the Record button: the
//! approval is asked as always. Status, chapters (markers), pause and replay go to the engine; resuming goes on the
//! app's registered connection (the engine takes it from there only).

use std::net::{IpAddr, SocketAddr, TcpListener, TcpStream};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Duration;

use base64::Engine as _;
use cast_core::trf;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};

use crate::kept::{self, Unkept};

/// The port obs-websocket uses.
pub const DEFAULT_PORT: u16 = 4455;
/// The largest message a client may send.
const MAX_MESSAGE: usize = 64 << 10;
/// The protocol's version this server speaks.
const WS_VERSION: &str = "5.5.0";

/// The person's choices for the server, kept in `$XDG_CONFIG_HOME/kalango/cast/obs-websocket.json` (mode 0600).
#[derive(Clone, Debug, PartialEq)]
pub struct Settings {
    pub enabled: bool,
    pub port: u16,
    pub password: String,
    /// Clients of the local network may connect (private addresses only); otherwise only this machine.
    pub lan: bool,
}

fn settings_path() -> PathBuf {
    gtk::glib::user_config_dir().join("kalango").join("cast").join("obs-websocket.json")
}

/// `N` bytes from the kernel's generator (getrandom); None if it cannot give them: never a predictable fallback.
pub(crate) fn random_bytes<const N: usize>() -> Option<[u8; N]> {
    let mut b = [0u8; N];
    let mut got = 0;
    while got < N {
        // SAFETY: writes at most N - got bytes into b[got..], which is that long.
        let n = unsafe { libc::getrandom(b[got..].as_mut_ptr().cast(), N - got, 0) };
        if n < 0 {
            if std::io::Error::last_os_error().kind() == std::io::ErrorKind::Interrupted {
                continue;
            }
            return None;
        }
        got += n as usize;
    }
    Some(b)
}

/// 24 random characters from the kernel's generator; None without randomness (the server does not start then).
pub fn new_password() -> Option<String> {
    random_bytes::<18>().map(|b| base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(b))
}

impl Settings {
    pub fn load() -> Settings {
        Self::load_from(&settings_path())
    }

    /// What was kept; off when there is nothing (or nothing readable): an erased file is a control turned off. Off too in a
    /// folder that cannot be changed: what is there may be what could not be erased.
    fn load_from(path: &std::path::Path) -> Settings {
        let believed = path.parent().is_some_and(|d| kept::writable(d).is_ok());
        let v: Value = kept::read(path, 16 << 10).and_then(|b| serde_json::from_slice(&b).ok()).unwrap_or(Value::Null);
        // a kept password, or a new one; without randomness, none (and the server refuses to start)
        let password = v["password"].as_str().filter(|p| p.len() >= 12).map(str::to_string).or_else(new_password).unwrap_or_default();
        Settings {
            enabled: believed && v["enabled"].as_bool().unwrap_or(false),
            port: v["port"].as_u64().and_then(|p| u16::try_from(p).ok()).filter(|p| *p >= 1024).unwrap_or(DEFAULT_PORT),
            password,
            lan: v["lan"].as_bool().unwrap_or(false),
        }
    }

    /// Keeps the settings in `path`, a private file; when they cannot be, what was there (it may be on, with a password
    /// since changed) does not survive, or it is said that it does.
    fn keep_in(&self, path: &std::path::Path) -> Result<(), Unkept> {
        let body = json!({"enabled": self.enabled, "port": self.port, "password": self.password, "lan": self.lan}).to_string();
        kept::keep(path, body.as_bytes())
    }
}

/// Keeps the settings off the GTK thread: one at a time, and only the last ones asked for.
#[derive(Clone)]
pub struct Keeper {
    path: PathBuf,
    last: Arc<AtomicU64>,
    disk: Arc<std::sync::Mutex<()>>,
}

impl Default for Keeper {
    fn default() -> Keeper {
        Keeper::at(settings_path())
    }
}

impl Keeper {
    fn at(path: PathBuf) -> Keeper {
        Keeper { path, last: Arc::default(), disk: Arc::default() }
    }

    /// How keeping `s` went; no answer (the channel closes) when others were asked for meanwhile.
    pub fn keep(&self, s: Settings) -> async_channel::Receiver<Result<(), Unkept>> {
        let (tx, rx) = async_channel::bounded(1);
        let n = self.last.fetch_add(1, Ordering::AcqRel) + 1;
        let me = self.clone();
        std::thread::spawn(move || {
            let _one = me.disk.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
            if me.last.load(Ordering::Acquire) == n {
                let _ = tx.send_blocking(s.keep_in(&me.path));
            }
        });
        rx
    }
}

/// What the window says of settings that could not be kept (nothing listens meanwhile).
pub fn unkept_text(e: &Unkept) -> String {
    match e {
        Unkept::Erased(why) => trf(
            "The obs-websocket settings could not be kept on disk ({why}): what was there was erased. Nothing listens until they can be. Trying again…",
            &[("why", why.clone())],
        ),
        Unkept::Stuck(why) => trf(
            "The obs-websocket settings could not be kept on disk ({why}), nor what was there erased. Nothing listens until they can be; if you close Kalango Cast before that, look here when you open it again. Trying again…",
            &[("why", why.clone())],
        ),
    }
}

/// base64(sha256(s)).
fn b64_sha256(s: &str) -> String {
    base64::engine::general_purpose::STANDARD.encode(Sha256::digest(s.as_bytes()))
}

/// What a client must send for `password`, given the server's salt and challenge (obs-websocket 5).
pub fn auth_string(password: &str, salt: &str, challenge: &str) -> String {
    b64_sha256(&format!("{}{challenge}", b64_sha256(&format!("{password}{salt}"))))
}

/// Constant-time comparison (the length is not secret).
pub(crate) fn same(a: &str, b: &str) -> bool {
    a.len() == b.len() && a.bytes().zip(b.bytes()).fold(0u8, |acc, (x, y)| acc | (x ^ y)) == 0
}

/// Whether a peer may connect: this machine always; the local network only if allowed, and only private addresses.
pub fn peer_allowed(ip: IpAddr, lan: bool) -> bool {
    if ip.is_loopback() {
        return true;
    }
    lan && match ip {
        IpAddr::V4(v4) => v4.is_private() || v4.is_link_local(),
        IpAddr::V6(v6) => (v6.segments()[0] & 0xfe00) == 0xfc00 || (v6.segments()[0] & 0xffc0) == 0xfe80,
    }
}

/// What a request asks of the studio.
#[derive(Clone, Debug, PartialEq)]
pub enum Action {
    Version,
    RecordStatus,
    Stats,
    StartRecord,
    StopRecord,
    ToggleRecord,
    PauseRecord,
    ResumeRecord,
    TogglePause,
    Chapter(String),
    SaveReplay,
    ReplayStatus,
    Scenes,
    SetScene(String),
    Unknown(String),
}

/// The requests answered, as obs-websocket names them.
pub const REQUESTS: [&str; 14] = [
    "GetVersion",
    "GetRecordStatus",
    "GetStats",
    "StartRecord",
    "StopRecord",
    "ToggleRecord",
    "PauseRecord",
    "ResumeRecord",
    "ToggleRecordPause",
    "CreateRecordChapter",
    "SaveReplayBuffer",
    "GetReplayBufferStatus",
    "GetSceneList",
    "SetCurrentProgramScene",
];

pub fn parse_action(request_type: &str, data: &Value) -> Action {
    let text = |k: &str| data[k].as_str().unwrap_or_default().chars().take(cast_core::markers::MAX_LABEL).collect::<String>();
    match request_type {
        "GetVersion" => Action::Version,
        "GetRecordStatus" => Action::RecordStatus,
        "GetStats" => Action::Stats,
        "StartRecord" => Action::StartRecord,
        "StopRecord" => Action::StopRecord,
        "ToggleRecord" => Action::ToggleRecord,
        "PauseRecord" => Action::PauseRecord,
        "ResumeRecord" => Action::ResumeRecord,
        "ToggleRecordPause" => Action::TogglePause,
        "CreateRecordChapter" => Action::Chapter(text("chapterName")),
        "SaveReplayBuffer" => Action::SaveReplay,
        "GetReplayBufferStatus" => Action::ReplayStatus,
        "GetSceneList" => Action::Scenes,
        "SetCurrentProgramScene" => Action::SetScene(text("sceneName")),
        other => Action::Unknown(other.chars().take(64).collect()),
    }
}

/// obs-websocket's request status codes used here.
pub mod code {
    pub const SUCCESS: u16 = 100;
    pub const MISSING_FIELD: u16 = 300;
    pub const UNKNOWN_REQUEST: u16 = 204;
    pub const OUTPUT_RUNNING: u16 = 500;
    pub const OUTPUT_NOT_RUNNING: u16 = 501;
    pub const OUTPUT_PAUSED: u16 = 502;
    pub const OUTPUT_NOT_PAUSED: u16 = 503;
    pub const RESOURCE_NOT_FOUND: u16 = 600;
    pub const REQUEST_FAILED: u16 = 702;
}

/// A request's answer: data, or (code, comment).
pub type Answer = Result<Value, (u16, String)>;

pub fn response(request_type: &str, request_id: &str, answer: Answer) -> Value {
    let (status, data) = match answer {
        Ok(d) => (json!({"result": true, "code": code::SUCCESS}), d),
        Err((c, comment)) => (json!({"result": false, "code": c, "comment": comment}), Value::Null),
    };
    let mut d = json!({"requestType": request_type, "requestId": request_id, "requestStatus": status});
    if !data.is_null() {
        d["responseData"] = data;
    }
    json!({"op": 7, "d": d})
}

/// "HH:MM:SS.mmm".
pub fn timecode(seconds: f64) -> String {
    let ms = (seconds.max(0.0) * 1000.0).round() as u64;
    format!("{:02}:{:02}:{:02}.{:03}", ms / 3_600_000, ms / 60_000 % 60, ms / 1000 % 60, ms % 1000)
}

/// GetRecordStatus from the engine's status (None: not recording).
pub fn record_status(st: Option<&Value>) -> Value {
    match st {
        Some(s) => {
            let secs = s["duration_s"].as_f64().unwrap_or(0.0);
            let bytes = s["path"].as_str().and_then(|p| std::fs::metadata(p).ok()).map(|m| m.len()).unwrap_or(0);
            json!({"outputActive": true, "outputPaused": s["paused"].as_bool().unwrap_or(false), "outputTimecode": timecode(secs),
                   "outputDuration": (secs * 1000.0) as u64, "outputBytes": bytes})
        }
        None => json!({"outputActive": false, "outputPaused": false, "outputTimecode": timecode(0.0), "outputDuration": 0, "outputBytes": 0}),
    }
}

/// What the studio (the GTK side) is asked: an action and where its answer goes.
pub struct Ask {
    pub action: Action,
    pub reply: std::sync::mpsc::Sender<Answer>,
    /// The service's pause when the request came (None: not asked, or nothing records): the window's own state may not
    /// have seen a pause made a moment before.
    pub paused: Option<bool>,
    /// Set once nobody waits for the answer (the program left, or it was told the studio did not answer): nothing is
    /// done for it any more.
    pub withdrawn: Arc<AtomicBool>,
}

impl Ask {
    pub fn withdrawn(&self) -> bool {
        self.withdrawn.load(Ordering::Acquire)
    }
}

fn engine(method: &str, params: Value) -> Result<Value, String> {
    let socket = crate::client::default_socket().ok_or_else(|| cast_core::tr("not connected to the service").to_string())?;
    crate::client::call(&socket, method, params, Duration::from_secs(5)).map_err(|e| e.message())
}

fn engine_status() -> Option<Value> {
    engine("record.status", json!({})).ok().filter(|v| v["recording"] == json!(true))
}

/// Whether the service's recording is paused now (None: nothing records, or the service did not say). Waits for the
/// service: never on the GTK thread.
pub fn engine_paused() -> Option<bool> {
    engine_status().map(|s| s["paused"] == json!(true))
}

/// The studio's answer to `ask`'s request, waited for at most `within` and only while `gone` says the program still waits
/// for it: once it does not, the request is withdrawn (the studio does nothing for it, and closes a question it opened).
fn wait_for_studio(rx: &std::sync::mpsc::Receiver<Answer>, withdrawn: &AtomicBool, within: Duration, gone: &dyn Fn() -> bool) -> Answer {
    let until = std::time::Instant::now() + within;
    let why = loop {
        match rx.recv_timeout(Duration::from_millis(100)) {
            Ok(a) => return a,
            Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => break cast_core::tr("the studio did not answer"),
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {}
        }
        if gone() {
            break cast_core::tr("the program that asked has disconnected");
        }
        if std::time::Instant::now() >= until {
            break cast_core::tr("the studio did not answer");
        }
    };
    withdrawn.store(true, Ordering::Release);
    Err((code::REQUEST_FAILED, why.to_string()))
}

/// Answers an action: the engine's own ones here (off the GTK thread), the studio's through `ask`. `gone`: whether the
/// program that asked has left (nothing it asked is done after that).
fn answer(action: Action, ask: &async_channel::Sender<Ask>, gone: &dyn Fn() -> bool) -> Answer {
    let failed = |e: String| (code::REQUEST_FAILED, e);
    let via_studio = |action: Action| -> Answer {
        // starting (or resuming) waits for the person: the app's question, then the service's approval of the capture
        let within = if matches!(action, Action::StartRecord | Action::ToggleRecord | Action::ResumeRecord | Action::TogglePause) {
            START_ANSWERED_WITHIN + Duration::from_secs(20)
        } else {
            Duration::from_secs(60)
        };
        // (whether it is paused, from the service itself: the window learns of a pause a moment later)
        let paused = if matches!(action, Action::ResumeRecord | Action::TogglePause) { engine_paused() } else { None };
        let withdrawn = Arc::new(AtomicBool::new(false));
        let (tx, rx) = std::sync::mpsc::channel();
        ask.send_blocking(Ask { action, reply: tx, paused, withdrawn: withdrawn.clone() })
            .map_err(|_| (code::REQUEST_FAILED, cast_core::tr("the studio is closed").to_string()))?;
        wait_for_studio(&rx, &withdrawn, within, gone)
    };
    match action {
        Action::Version => Ok(json!({
            "obsVersion": format!("kalango-cast {}", env!("CARGO_PKG_VERSION")),
            "obsWebSocketVersion": WS_VERSION,
            "rpcVersion": 1,
            "availableRequests": REQUESTS,
            "supportedImageFormats": [],
            "platform": "linux",
            "platformDescription": "KalangoOS",
        })),
        Action::RecordStatus => Ok(record_status(engine_status().as_ref())),
        Action::Stats => {
            let s = engine_status();
            let f = |k: &str| s.as_ref().and_then(|v| v[k].as_f64()).unwrap_or(0.0);
            Ok(json!({"cpuUsage": f("cpu_percent"), "memoryUsage": f("rss_mb"), "activeFps": f("fps"),
                      "renderSkippedFrames": f("dropped") as u64, "outputSkippedFrames": f("dropped") as u64, "averageFrameRenderTime": f("encode_ms_avg")}))
        }
        Action::PauseRecord | Action::TogglePause if engine_paused() == Some(false) => {
            engine("record.pause", json!({})).map(|_| Value::Null).map_err(failed)
        }
        Action::PauseRecord => match engine_paused() {
            Some(true) => Err((code::OUTPUT_PAUSED, cast_core::tr("Already paused.").into())),
            _ => Err((code::OUTPUT_NOT_RUNNING, cast_core::tr("Not recording.").into())),
        },
        Action::Chapter(name) => {
            let label = if name.trim().is_empty() { Value::Null } else { json!(name.trim()) };
            engine("record.mark", json!({"label": label})).map(|_| Value::Null).map_err(|e| (code::OUTPUT_NOT_RUNNING, e))
        }
        Action::SaveReplay => {
            engine("record.replay", json!({})).map(|v| json!({"savedReplayPath": v["path"]})).map_err(|e| (code::OUTPUT_NOT_RUNNING, e))
        }
        Action::ReplayStatus => Ok(json!({"outputActive": engine_status().is_some_and(|s| s["replay_s"].as_u64().unwrap_or(0) > 0)})),
        Action::Unknown(t) => Err((code::UNKNOWN_REQUEST, trf("{request} is not answered by Kalango Cast.", &[("request", t)]))),
        other => via_studio(other),
    }
}

/// A running server; dropping it (or `stop`) ends it.
pub struct Server {
    stop: Arc<AtomicBool>,
    accept: Option<std::thread::JoinHandle<()>>,
    port: u16,
    /// The address it listens on (127.0.0.1, or 0.0.0.0 with the local network allowed).
    #[cfg(test)]
    ip: IpAddr,
}

/// The ports our own servers stopped listening on lately, and when: only a start on that port, just after, waits for it
/// ([`start`]).
static LAST_CLOSED: std::sync::Mutex<Vec<(u16, std::time::Instant)>> = std::sync::Mutex::new(Vec::new());

impl Server {
    /// The port it listens on (the one the system gave, when started on port 0).
    #[cfg(test)]
    pub fn port(&self) -> u16 {
        self.port
    }

    /// Stops listening; the port is free when this returns (a restart on the same port binds again at once).
    pub fn stop(&mut self) {
        self.stop.store(true, Ordering::Release);
        if let Some(t) = self.accept.take() {
            let _ = t.join();
            // a program another thread was starting at that moment had a copy of the listening socket from its fork
            // until its exec: once no start is in flight, none holds it (the port is really free)
            drop(cast_core::fork::no_start_in_flight());
            let mut closed = LAST_CLOSED.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
            // (the recent ones only: a few seconds' worth matters)
            closed.retain(|(p, at)| *p != self.port && at.elapsed() < Duration::from_secs(2));
            closed.push((self.port, std::time::Instant::now()));
        }
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        self.stop();
    }
}

/// Clients at once, at most (a Stream Deck, a macro, a companion app; never hundreds): the person's own programs, and
/// as many again of all the others together ([`Limits`]).
pub const MAX_CLIENTS: usize = 8;
/// A client that has not identified (the password) by then is closed.
#[cfg(not(test))]
const IDENTIFY_WITHIN: Duration = Duration::from_secs(10);
#[cfg(test)]
const IDENTIFY_WITHIN: Duration = Duration::from_secs(1);
/// The WebSocket opening (the HTTP upgrade) must be done by then.
#[cfg(not(test))]
const HANDSHAKE_WITHIN: Duration = Duration::from_secs(3);
#[cfg(test)]
const HANDSHAKE_WITHIN: Duration = Duration::from_millis(800);

/// A client's connection whose reads end at a deadline while it has one (the opening, then identifying): a client that
/// drips its bytes one at a time cannot keep a place.
struct Deadlined {
    s: TcpStream,
    until: Option<std::time::Instant>,
}

impl std::io::Read for Deadlined {
    fn read(&mut self, b: &mut [u8]) -> std::io::Result<usize> {
        if self.until.is_some_and(|u| std::time::Instant::now() > u) {
            return Err(std::io::ErrorKind::TimedOut.into());
        }
        self.s.read(b)
    }
}

impl std::io::Write for Deadlined {
    fn write(&mut self, b: &[u8]) -> std::io::Result<usize> {
        self.s.write(b)
    }
    fn flush(&mut self) -> std::io::Result<()> {
        self.s.flush()
    }
}

/// What a yes to the person's question does, decided again when the answer comes (the state may have changed while
/// the dialog was open): a yes to "start recording?" only ever starts (never a toggle that would stop one that began
/// meanwhile), a yes to "resume?" only resumes a recording still paused.
#[derive(Debug, PartialEq, Eq)]
pub enum AfterYes {
    Start,
    Resume,
    Nothing,
}

pub fn after_yes(starting: bool, now_recording: bool, now_paused: bool) -> AfterYes {
    match (starting, now_recording, now_paused) {
        (true, false, _) => AfterYes::Start,
        (false, true, true) => AfterYes::Resume,
        _ => AfterYes::Nothing,
    }
}

/// What the person's answer to the question does, with the studio as it is when the answer comes (`now`; `paused`, the
/// service's own word when it gave one: the window learns of a pause a moment later): refused, or what [`after_yes`]
/// decides from the recording now (never from when the question was asked).
pub fn decide(yes: bool, starting: bool, now: &crate::model::Model, paused: Option<bool>) -> Result<AfterYes, &'static str> {
    if !yes {
        return Err(if starting { cast_core::tr("The person did not start the recording.") } else { cast_core::tr("The person kept it paused.") });
    }
    Ok(after_yes(starting, now.is_recording(), paused.unwrap_or(now.stats.paused)))
}

/// The most a start asked by a program waits for the person (the app's question, then the service's approval, which
/// itself runs out in 2 min): past it, the program is told it was not answered.
pub const START_ANSWERED_WITHIN: Duration = Duration::from_secs(280);

/// The answer to a program's start, from the studio as it is after the person said yes (Q01: it was "done" at once, and
/// stayed so when the person then denied the service's approval): recording, or why not; None while it is still being
/// decided (starting, the approval open).
pub fn start_answer(now: &crate::model::Model) -> Option<Answer> {
    use crate::model::Phase;
    match &now.phase {
        Phase::Recording | Phase::Stopping => Some(Ok(Value::Null)),
        Phase::Starting | Phase::AwaitingConsent => None,
        Phase::Error(why) => Some(Err((code::REQUEST_FAILED, cast_core::text::humane(why)))),
        // denied, run out or withdrawn: the studio's word of it
        Phase::Idle => Some(Err((
            code::REQUEST_FAILED,
            now.notice.as_deref().map_or_else(|| cast_core::tr("The recording did not start.").to_string(), cast_core::text::humane),
        ))),
    }
}

/// Whether a program connected by obs-websocket asking for `action` needs the person's yes first: capturing (again)
/// is the person's decision, never a program's alone. The words to ask with, when it does.
pub fn asks_person(action: &Action, recording: bool, paused: bool) -> Option<&'static str> {
    match action {
        Action::StartRecord | Action::ToggleRecord if !recording => {
            Some(cast_core::tr("A program connected by obs-websocket (a Stream Deck, a macro) asked to start recording the screen."))
        }
        Action::ResumeRecord | Action::TogglePause if recording && paused => {
            Some(cast_core::tr("A program connected by obs-websocket (a Stream Deck, a macro) asked to capture the screen again."))
        }
        _ => None,
    }
}

/// Who is on the other end, for the limits on tries ([`Limits`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
enum Peer {
    /// A program of the person's own user: not limited.
    Own,
    /// A program of another user of this computer, by its UID (None: its UID could not be found).
    OtherUser(Option<u32>),
    /// A device of the local network, by its address (an IPv6 one by its /64: one device has many).
    Device(IpAddr),
}

/// Who `peer`, connected to us at `local`, is: a program of this computer by the user that owns its socket, a device by
/// its address. A connection from this computer whose socket is not found is another user's. (One from this computer
/// arrives from 127.0.0.1 or from the very address it reached; one from another address of this computer is taken for
/// a device, limited all the same.)
fn peer_of(peer: SocketAddr, local: SocketAddr) -> Peer {
    let ip = peer.ip().to_canonical();
    if !ip.is_loopback() && ip != local.ip().to_canonical() {
        return Peer::Device(match ip {
            IpAddr::V6(v6) => IpAddr::V6(std::net::Ipv6Addr::from(u128::from(v6) & !((1u128 << 64) - 1))),
            v4 => v4,
        });
    }
    match socket_owner(peer, local) {
        // SAFETY: geteuid has no preconditions and cannot fail
        Some(uid) if uid == unsafe { libc::geteuid() } => Peer::Own,
        Some(uid) => Peer::OtherUser(Some(uid)),
        None => Peer::OtherUser(None),
    }
}

/// The kernel's name for one TCP socket by its two ends (`struct inet_diag_sockid`): ports and addresses in network
/// order, an IPv4 address in the first word.
#[repr(C)]
#[derive(Clone, Copy)]
struct DiagSocket {
    sport: u16,
    dport: u16,
    src: [u32; 4],
    dst: [u32; 4],
    interface: u32,
    cookie: [u32; 2],
}

/// A question to sock_diag: one socket (`struct nlmsghdr` + `struct inet_diag_req_v2`).
#[repr(C)]
struct DiagAsk {
    header: libc::nlmsghdr,
    family: u8,
    protocol: u8,
    ext: u8,
    pad: u8,
    states: u32,
    id: DiagSocket,
}

/// Its answer (`struct inet_diag_msg`, after the header).
#[repr(C)]
#[derive(Clone, Copy)]
struct DiagAnswer {
    family: u8,
    state: u8,
    timer: u8,
    retrans: u8,
    id: DiagSocket,
    expires: u32,
    rqueue: u32,
    wqueue: u32,
    uid: u32,
    inode: u32,
}

/// `SOCK_DIAG_BY_FAMILY`, from linux/sock_diag.h.
const SOCK_DIAG_BY_FAMILY: u16 = 20;

/// The user that owns the socket at `peer` connected to `local` (its UID, as `ss -e` shows it); None when the kernel
/// has no such socket. Asked of the kernel's sock_diag by the socket's two ends, the one it finds at once: the table in
/// /proc/net/tcp says the same, but reading it took 0.3 s with 28 000 sockets (an attack's closed connections), and
/// every connection would wait that long.
fn socket_owner(peer: SocketAddr, local: SocketAddr) -> Option<u32> {
    let words = |ip: IpAddr| -> [u32; 4] {
        match ip {
            IpAddr::V4(v4) => [u32::from_ne_bytes(v4.octets()), 0, 0, 0],
            IpAddr::V6(v6) => {
                let o = v6.octets();
                std::array::from_fn(|i| u32::from_ne_bytes([o[i * 4], o[i * 4 + 1], o[i * 4 + 2], o[i * 4 + 3]]))
            }
        }
    };
    let ask = |family: i32, src: IpAddr, dst: IpAddr| -> Option<u32> {
        let id = DiagSocket {
            sport: peer.port().to_be(),
            dport: local.port().to_be(),
            src: words(src),
            dst: words(dst),
            interface: 0,
            // INET_DIAG_NOCOOKIE: any socket with these ends
            cookie: [!0, !0],
        };
        let question = DiagAsk {
            header: libc::nlmsghdr {
                nlmsg_len: std::mem::size_of::<DiagAsk>() as u32,
                nlmsg_type: SOCK_DIAG_BY_FAMILY,
                nlmsg_flags: libc::NLM_F_REQUEST as u16,
                nlmsg_seq: 1,
                nlmsg_pid: 0,
            },
            family: family as u8,
            protocol: libc::IPPROTO_TCP as u8,
            ext: 0,
            pad: 0,
            states: !0,
            id,
        };
        // SAFETY: a netlink socket of ours, closed by the OwnedFd; the question is plain data of its own size, the
        // answer is read into a buffer of its length and only read back as plain data within what was received
        unsafe {
            use std::os::fd::{AsRawFd as _, FromRawFd as _};
            let fd = libc::socket(libc::AF_NETLINK, libc::SOCK_DGRAM | libc::SOCK_CLOEXEC, libc::NETLINK_SOCK_DIAG);
            if fd < 0 {
                return None;
            }
            let fd = std::os::fd::OwnedFd::from_raw_fd(fd);
            let wait = libc::timeval { tv_sec: 1, tv_usec: 0 };
            libc::setsockopt(
                fd.as_raw_fd(),
                libc::SOL_SOCKET,
                libc::SO_RCVTIMEO,
                (&raw const wait).cast(),
                std::mem::size_of::<libc::timeval>() as libc::socklen_t,
            );
            let size = std::mem::size_of::<DiagAsk>();
            if libc::send(fd.as_raw_fd(), (&raw const question).cast(), size, 0) != size as isize {
                return None;
            }
            let mut buf = [0u8; 1024];
            let n = libc::recv(fd.as_raw_fd(), buf.as_mut_ptr().cast(), buf.len(), 0);
            let header_size = std::mem::size_of::<libc::nlmsghdr>();
            if n < (header_size + std::mem::size_of::<DiagAnswer>()) as isize {
                return None;
            }
            let header = std::ptr::read_unaligned(buf.as_ptr().cast::<libc::nlmsghdr>());
            if header.nlmsg_type != SOCK_DIAG_BY_FAMILY {
                return None;
            }
            Some(std::ptr::read_unaligned(buf.as_ptr().add(header_size).cast::<DiagAnswer>()).uid)
        }
    };
    let (src, dst) = (peer.ip().to_canonical(), local.ip().to_canonical());
    match (src, dst) {
        (IpAddr::V4(s), IpAddr::V4(d)) => {
            // an IPv4 socket, or an IPv6 one that reached us through an IPv4 address
            ask(libc::AF_INET, src, dst).or_else(|| ask(libc::AF_INET6, IpAddr::V6(s.to_ipv6_mapped()), IpAddr::V6(d.to_ipv6_mapped())))
        }
        _ => ask(libc::AF_INET6, peer.ip(), local.ip()),
    }
}

/// Tries a limited peer has in reserve ([`Limits`]), and how often one more comes.
#[cfg(not(test))]
const TRIES: f64 = 5.0;
#[cfg(test)]
const TRIES: f64 = 3.0;
#[cfg(not(test))]
const ONE_TRY_EVERY: Duration = Duration::from_secs(12);
#[cfg(test)]
const ONE_TRY_EVERY: Duration = Duration::from_secs(5);
/// How long a limited peer's Identify takes until its answer, right or wrong.
#[cfg(not(test))]
const ANSWER_AFTER: Duration = Duration::from_secs(1);
#[cfg(test)]
const ANSWER_AFTER: Duration = Duration::from_millis(300);
/// Connections a limited peer holds at once.
const PLACES_EACH: usize = 2;

/// The limits on tries. A program of the person's own user has none: it can read the password's file anyway, and a
/// limit would only lock the person out (127.0.0.1 is every program here). Every other peer — another user of this
/// computer by its UID, a device by its address — has its own: at most [`PLACES_EACH`] connections, one Identify at a
/// time, and a try of a bucket of [`TRIES`] (one more each [`ONE_TRY_EVERY`]) taken before the password is looked at;
/// without a try, or with another Identify of it being answered, the connection closes and nothing is compared. Its
/// answer, right or wrong, comes [`ANSWER_AFTER`] the Identify, its place held meanwhile: many connections at once learn
/// nothing faster, and the time says nothing of the password. No peer's limits touch another's: a program of another
/// user never locks the person, or a device, out.
#[derive(Default)]
struct Limits {
    /// The places of the person's own programs.
    own: std::sync::atomic::AtomicUsize,
    others: std::sync::Mutex<Others>,
}

/// The limited peers' places (all of them, at most [`MAX_CLIENTS`]) and buckets.
#[derive(Default)]
struct Others {
    places: usize,
    each: std::collections::HashMap<Peer, Bucket>,
}

struct Bucket {
    tries: f64,
    at: std::time::Instant,
    places: usize,
    answering: bool,
}

impl Bucket {
    fn refill(&mut self) {
        let now = std::time::Instant::now();
        self.tries = (self.tries + now.duration_since(self.at).as_secs_f64() / ONE_TRY_EVERY.as_secs_f64()).min(TRIES);
        self.at = now;
    }
}

impl Limits {
    fn others(&self) -> std::sync::MutexGuard<'_, Others> {
        self.others.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// A place for a connection of `peer`; None when it has its share, or [`MAX_CLIENTS`] of its kind are connected.
    fn place(self: &Arc<Self>, peer: Peer) -> Option<Place> {
        if peer == Peer::Own {
            self.own.fetch_update(Ordering::AcqRel, Ordering::Acquire, |n| (n < MAX_CLIENTS).then_some(n + 1)).ok()?;
        } else {
            let mut o = self.others();
            if o.places >= MAX_CLIENTS {
                return None;
            }
            // (a table that cannot grow without end: a peer with no connection and a full bucket is as a new one)
            if o.each.len() > 4096 {
                o.each.retain(|_, b| {
                    b.refill();
                    b.places > 0 || b.tries < TRIES
                });
            }
            let b = o.each.entry(peer).or_insert_with(|| Bucket { tries: TRIES, at: std::time::Instant::now(), places: 0, answering: false });
            if b.places >= PLACES_EACH {
                return None;
            }
            b.places += 1;
            o.places += 1;
        }
        Some(Place { limits: self.clone(), peer })
    }

    /// The turn of an Identify of `peer`, a try taken from its bucket; None (nothing is compared) without a try, or with
    /// another Identify of it being answered.
    fn turn(self: &Arc<Self>, peer: Peer) -> Option<Turn> {
        let mut o = self.others();
        let b = o.each.get_mut(&peer)?;
        b.refill();
        if b.answering || b.tries < 1.0 {
            return None;
        }
        b.tries -= 1.0;
        b.answering = true;
        Some(Turn { limits: self.clone(), peer, since: std::time::Instant::now() })
    }
}

/// A connection's place ([`Limits::place`]), given back when it ends.
struct Place {
    limits: Arc<Limits>,
    peer: Peer,
}

impl Drop for Place {
    fn drop(&mut self) {
        if self.peer == Peer::Own {
            self.limits.own.fetch_sub(1, Ordering::AcqRel);
            return;
        }
        let mut o = self.limits.others();
        o.places -= 1;
        if let Some(b) = o.each.get_mut(&self.peer) {
            b.places -= 1;
        }
    }
}

/// A limited peer's Identify being answered ([`Limits::turn`]).
struct Turn {
    limits: Arc<Limits>,
    peer: Peer,
    since: std::time::Instant,
}

impl Turn {
    /// Waits until [`ANSWER_AFTER`] the Identify (or the server stops).
    fn wait(&self, stop: &AtomicBool) {
        let until = self.since + ANSWER_AFTER;
        while !stop.load(Ordering::Acquire) {
            let left = until.saturating_duration_since(std::time::Instant::now());
            if left.is_zero() {
                break;
            }
            std::thread::sleep(left.min(Duration::from_millis(100)));
        }
    }
}

impl Drop for Turn {
    fn drop(&mut self) {
        if let Some(b) = self.limits.others().each.get_mut(&self.peer) {
            b.answering = false;
        }
    }
}

/// Whether the client's end of `s` has closed (it sent its end, or the connection broke), even with bytes of it still
/// unread: requests it sent before leaving are not done for it.
fn peer_left(s: &TcpStream) -> bool {
    use std::os::fd::AsRawFd as _;
    let mut pfd = libc::pollfd { fd: s.as_raw_fd(), events: libc::POLLRDHUP, revents: 0 };
    // SAFETY: one initialized pollfd for a socket of ours that is open; no wait
    let n = unsafe { libc::poll(&mut pfd, 1, 0) };
    n > 0 && pfd.revents & (libc::POLLRDHUP | libc::POLLHUP | libc::POLLERR) != 0
}

/// Starts listening (this machine, or the local network when allowed).
pub fn start(s: &Settings, ask: async_channel::Sender<Ask>) -> std::io::Result<Server> {
    start_with(s, ask, peer_of)
}

/// [`start`], with who each peer is told by `who` (the tests' other users and devices).
fn start_with(s: &Settings, ask: async_channel::Sender<Ask>, who: fn(SocketAddr, SocketAddr) -> Peer) -> std::io::Result<Server> {
    if s.password.len() < 12 {
        return Err(std::io::Error::other(cast_core::tr("there is no password (this computer gave no randomness)")));
    }
    let bind = if s.lan { "0.0.0.0" } else { "127.0.0.1" };
    // a copy of the socket a library's own fork in this process took (the GPU driver starting, outside
    // cast_core::fork) lives until that child's exec: the port our own server freed a moment ago may be busy for a
    // moment, so up to 1 s — only then. A port another program holds (OBS on 4455) is said at once: this runs on the
    // GTK thread (the Control page applies the settings)
    let just_ours = LAST_CLOSED
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .iter()
        .any(|(port, at)| *port == s.port && s.port != 0 && at.elapsed() < Duration::from_secs(2));
    let mut tries = 0;
    let listener = loop {
        match TcpListener::bind((bind, s.port)) {
            Err(e) if e.kind() == std::io::ErrorKind::AddrInUse && just_ours && tries < 50 => {
                tries += 1;
                std::thread::sleep(Duration::from_millis(20));
            }
            r => break r?,
        }
    };
    let port = listener.local_addr()?.port();
    #[cfg(test)]
    let ip = listener.local_addr()?.ip();
    listener.set_nonblocking(true)?;
    let stop = Arc::new(AtomicBool::new(false));
    let (stop2, password, lan) = (stop.clone(), s.password.clone(), s.lan);
    let limits = Arc::new(Limits::default());
    let accept = std::thread::Builder::new().name("cast-obsws".into()).spawn(move || {
        while !stop2.load(Ordering::Acquire) {
            match listener.accept() {
                Ok((conn, peer)) => {
                    // a peer from elsewhere, or one too many of its kind: closed at once (no thread for it)
                    if !peer_allowed(peer.ip(), lan) {
                        continue;
                    }
                    let Ok(local) = conn.local_addr() else { continue };
                    let Some(place) = limits.place(who(peer, local)) else { continue };
                    let (password, ask, stop3) = (password.clone(), ask.clone(), stop2.clone());
                    let _ = std::thread::Builder::new().name("cast-obsws-client".into()).spawn(move || {
                        let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| serve(conn, &password, &ask, &stop3, place)));
                    });
                }
                Err(_) => std::thread::sleep(Duration::from_millis(50)),
            }
        }
    })?;
    Ok(Server {
        stop,
        accept: Some(accept),
        port,
        #[cfg(test)]
        ip,
    })
}

/// Whether the opening request may come in: one a web page made is refused (a page someone opened is not to reach the
/// person's studio). A browser always says where the page is from (`Origin`); native clients say nothing (Node's `ws`
/// under obs-websocket-js and Bitfocus Companion, Python's `websockets` under simpleobsws, Qt's QWebSocket) or, like
/// Python's websocket-client under obsws-python, the address they connect to (`http://127.0.0.1:4455`). That one comes
/// in when the address is a number or localhost: a page whose own name was made to point here ("DNS rebinding") names
/// it by that name.
fn opening_allowed(req: &tungstenite::handshake::server::Request) -> bool {
    let Some(origin) = req.headers().get("origin") else { return true };
    let (Ok(origin), Some(host)) = (origin.to_str(), req.headers().get("host").and_then(|h| h.to_str().ok())) else { return false };
    let name = host.rsplit_once(':').filter(|(_, port)| port.parse::<u16>().is_ok()).map_or(host, |(name, _)| name);
    let by_number = name.trim_start_matches('[').trim_end_matches(']').parse::<IpAddr>().is_ok();
    (by_number || name.eq_ignore_ascii_case("localhost"))
        && ["http://", "https://"].iter().any(|scheme| origin.eq_ignore_ascii_case(&format!("{scheme}{host}")))
}

/// [`opening_allowed`], or 403.
#[allow(clippy::result_large_err, reason = "the shape of tungstenite's callback for the opening request")]
fn refuse_pages(
    req: &tungstenite::handshake::server::Request,
    res: tungstenite::handshake::server::Response,
) -> Result<tungstenite::handshake::server::Response, tungstenite::handshake::server::ErrorResponse> {
    if opening_allowed(req) {
        return Ok(res);
    }
    let mut no = tungstenite::handshake::server::ErrorResponse::new(Some("Forbidden".into()));
    *no.status_mut() = tungstenite::http::StatusCode::FORBIDDEN;
    Err(no)
}

fn random_text() -> Option<String> {
    random_bytes::<24>().map(|b| base64::engine::general_purpose::STANDARD.encode(b))
}

/// Closes `ws` with obs-websocket's "authentication failed" and `reason`.
fn refuse(ws: &mut tungstenite::WebSocket<Deadlined>, reason: &str) {
    let frame = tungstenite::protocol::CloseFrame {
        code: tungstenite::protocol::frame::coding::CloseCode::Library(4009),
        // (a close frame's reason is at most 123 bytes)
        reason: reason.char_indices().take_while(|(i, c)| i + c.len_utf8() <= 123).map(|(_, c)| c).collect::<String>().into(),
    };
    let _ = ws.close(Some(frame));
    let _ = ws.flush();
}

/// One client, in its `place`: Hello, Identify (authenticated, one try, within the [`Limits`] of who it is), then
/// requests until it leaves or the server stops. What it asked and is still unanswered when it leaves is withdrawn. An
/// opening from a web page is refused.
fn serve(conn: TcpStream, password: &str, ask: &async_channel::Sender<Ask>, stop: &AtomicBool, place: Place) {
    let _ = conn.set_nonblocking(false);
    let _ = conn.set_read_timeout(Some(Duration::from_millis(500)));
    // (a second handle on the connection, to see the client leave while a request of it waits for the studio)
    let Ok(watch) = conn.try_clone() else { return };
    let config = tungstenite::protocol::WebSocketConfig::default().max_message_size(Some(MAX_MESSAGE)).max_frame_size(Some(MAX_MESSAGE));
    let since = std::time::Instant::now();
    let conn = Deadlined { s: conn, until: Some(since + HANDSHAKE_WITHIN) };
    let Ok(mut ws) = tungstenite::accept_hdr_with_config(conn, refuse_pages, Some(config)) else { return };
    ws.get_mut().until = Some(since + IDENTIFY_WITHIN);
    // no randomness, no challenge: the client is turned away rather than given a predictable one
    let (Some(salt), Some(challenge)) = (random_text(), random_text()) else { return };
    let hello = json!({"op": 0, "d": {"obsWebSocketVersion": WS_VERSION, "rpcVersion": 1, "authentication": {"challenge": challenge, "salt": salt}}});
    if ws.send(tungstenite::Message::text(hello.to_string())).is_err() {
        return;
    }
    let expected = auth_string(password, &salt, &challenge);
    let mut identified = false;
    while !stop.load(Ordering::Acquire) {
        if !identified && since.elapsed() > IDENTIFY_WITHIN {
            return;
        }
        let msg = match ws.read() {
            Ok(m) => m,
            Err(tungstenite::Error::Io(e)) if matches!(e.kind(), std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut) => continue,
            Err(_) => return,
        };
        let text = match msg {
            tungstenite::Message::Text(t) => t.to_string(),
            tungstenite::Message::Close(_) => return,
            _ => continue,
        };
        let Ok(v) = serde_json::from_str::<Value>(&text) else { return };
        match (v["op"].as_u64(), identified) {
            (Some(1), false) => {
                let given = v["d"]["authentication"].as_str().unwrap_or_default();
                // a limited peer: a try of its own first (without one, nothing is compared), and the answer at the same
                // moment whether the password is right or not
                let turn = match place.peer {
                    Peer::Own => None,
                    peer => match place.limits.turn(peer) {
                        Some(turn) => Some(turn),
                        None => return refuse(&mut ws, cast_core::tr("Too many tries from here: try again later.")),
                    },
                };
                let right = same(given, &expected);
                if let Some(turn) = &turn {
                    turn.wait(stop);
                }
                if !right {
                    return refuse(&mut ws, "Authentication failed");
                }
                identified = true;
                ws.get_mut().until = None;
                let _ = ws.send(tungstenite::Message::text(json!({"op": 2, "d": {"negotiatedRpcVersion": 1}}).to_string()));
            }
            (Some(6), true) => {
                // a request read after the client left (it sent it, then went): nobody waits for it, it is not done
                if peer_left(&watch) {
                    return;
                }
                let d = &v["d"];
                let request_type = d["requestType"].as_str().unwrap_or_default().chars().take(64).collect::<String>();
                let request_id = d["requestId"].as_str().unwrap_or_default().chars().take(128).collect::<String>();
                let action = parse_action(&request_type, &d["requestData"]);
                let reply = response(&request_type, &request_id, answer(action, ask, &|| peer_left(&watch)));
                if ws.send(tungstenite::Message::text(reply.to_string())).is_err() {
                    return;
                }
            }
            // anything before identifying, or an op this server does not take: the connection ends
            _ => return,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A program's start is answered once it is decided (Q01: "done" at once, and so it stayed when the person denied
    /// the service's approval next): recording is a success, a denial or a failure an error saying why, and while the
    /// approval is open there is no answer yet.
    #[test]
    fn a_programs_start_is_answered_once_decided() {
        use crate::model::{Model, Phase};
        let at = |phase: Phase| Model { phase, ..Model::default() };
        assert_eq!(start_answer(&at(Phase::Starting)), None);
        assert_eq!(start_answer(&at(Phase::AwaitingConsent)), None);
        assert_eq!(start_answer(&at(Phase::Recording)), Some(Ok(Value::Null)));
        let denied = Model { notice: Some("A captura foi negada.".into()), ..at(Phase::Idle) };
        assert_eq!(start_answer(&denied), Some(Err((code::REQUEST_FAILED, "A captura foi negada.".into()))));
        assert_eq!(start_answer(&at(Phase::Idle)), Some(Err((code::REQUEST_FAILED, cast_core::tr("The recording did not start.").into()))));
        let failed = start_answer(&at(Phase::Error("disco cheio".into())));
        assert_eq!(failed, Some(Err((code::REQUEST_FAILED, "disco cheio".into()))));
        // and the program waits for it: longer than the service's approval lasts
        assert!(START_ANSWERED_WITHIN > Duration::from_secs(120));
    }

    /// The obs-websocket 5 documentation's example: password "supersecretpassword", salt
    /// "lM1GncleQOaCu9lT1yeUZhFYnqhsLLP1G5lAGo3ixaI=", challenge "+IxH4CnCiqpX1rM9scsNynZzbOe4KhDeYcTNS3PDaeY=".
    #[test]
    fn authentication_matches_the_protocol() {
        let a = auth_string("supersecretpassword", "lM1GncleQOaCu9lT1yeUZhFYnqhsLLP1G5lAGo3ixaI=", "+IxH4CnCiqpX1rM9scsNynZzbOe4KhDeYcTNS3PDaeY=");
        assert_eq!(a, "1Ct943GAT+6YQUUX47Ia/ncufilbe6+oD6lY+5kaCu4=");
        assert!(same(&a, &a.clone()) && !same(&a, "x"));
    }

    #[test]
    fn passwords_and_challenges_are_random_and_never_empty() {
        let (a, b) = (new_password().unwrap(), new_password().unwrap());
        assert_eq!(a.len(), 24);
        assert_ne!(a, b);
        assert_ne!(random_text().unwrap(), random_text().unwrap());
        let (tx, _rx) = async_channel::unbounded();
        let none = Settings { enabled: true, port: 0, password: String::new(), lan: false };
        assert!(start(&none, tx).is_err(), "no password, no server");
    }

    #[test]
    fn only_this_machine_unless_the_local_network_is_allowed() {
        let ip = |s: &str| s.parse::<IpAddr>().unwrap();
        assert!(peer_allowed(ip("127.0.0.1"), false));
        assert!(peer_allowed(ip("::1"), false));
        assert!(!peer_allowed(ip("192.168.0.10"), false));
        assert!(peer_allowed(ip("192.168.0.10"), true));
        assert!(peer_allowed(ip("10.1.2.3"), true));
        assert!(peer_allowed(ip("fe80::1"), true));
        assert!(!peer_allowed(ip("8.8.8.8"), true), "never the internet");
        assert!(!peer_allowed(ip("2001:4860::8888"), true));
    }

    #[test]
    fn requests_map_to_actions_and_answers_have_the_protocol_shape() {
        assert_eq!(parse_action("CreateRecordChapter", &json!({"chapterName": "Abertura"})), Action::Chapter("Abertura".into()));
        assert_eq!(parse_action("SetCurrentProgramScene", &json!({"sceneName": "Podcast"})), Action::SetScene("Podcast".into()));
        assert!(matches!(parse_action("DeleteEverything", &json!({})), Action::Unknown(_)));
        let ok = response("StartRecord", "1", Ok(Value::Null));
        assert_eq!(ok["op"], 7);
        assert_eq!(ok["d"]["requestStatus"], json!({"result": true, "code": 100}));
        assert!(ok["d"].get("responseData").is_none());
        let bad = response("X", "2", Err((code::UNKNOWN_REQUEST, "no".into())));
        assert_eq!(bad["d"]["requestStatus"]["code"], 204);
        assert_eq!(timecode(3723.4567), "01:02:03.457");
        assert_eq!(record_status(None)["outputActive"], false);
        let st = json!({"duration_s": 61.0, "paused": true, "path": "/nonexistent.mp4"});
        assert_eq!(record_status(Some(&st))["outputTimecode"], "00:01:01.000");
        assert_eq!(record_status(Some(&st))["outputPaused"], true);
    }

    /// A real WebSocket client against the server: Hello, a wrong password closes, the right one identifies, and a
    /// request is answered (GetVersion needs neither the studio nor the engine).
    #[test]
    fn a_client_authenticates_and_is_answered() {
        // the port the system gives (never one freed and bound again: another socket may take it meanwhile)
        let settings = Settings { enabled: true, port: 0, password: "a-password-long-enough".into(), lan: false };
        let (tx, _rx) = async_channel::unbounded();
        let server = start(&settings, tx).unwrap();
        let port = server.port();
        let connect = || loop {
            if let Ok(c) = tungstenite::connect(format!("ws://127.0.0.1:{port}")) {
                break c.0;
            }
            std::thread::sleep(Duration::from_millis(50));
        };
        let read_json = |ws: &mut tungstenite::WebSocket<tungstenite::stream::MaybeTlsStream<TcpStream>>| -> Option<Value> {
            match ws.read().ok()? {
                tungstenite::Message::Text(t) => serde_json::from_str(&t).ok(),
                _ => None,
            }
        };
        // wrong password: closed
        let mut ws = connect();
        let hello = read_json(&mut ws).unwrap();
        assert_eq!(hello["op"], 0);
        ws.send(tungstenite::Message::text(json!({"op": 1, "d": {"rpcVersion": 1, "authentication": "wrong"}}).to_string())).unwrap();
        assert!(read_json(&mut ws).is_none(), "no Identified for a wrong password");
        // right password
        let mut ws = connect();
        let hello = read_json(&mut ws).unwrap();
        let (salt, challenge) = (hello["d"]["authentication"]["salt"].as_str().unwrap(), hello["d"]["authentication"]["challenge"].as_str().unwrap());
        let auth = auth_string("a-password-long-enough", salt, challenge);
        ws.send(tungstenite::Message::text(json!({"op": 1, "d": {"rpcVersion": 1, "authentication": auth}}).to_string())).unwrap();
        assert_eq!(read_json(&mut ws).unwrap()["op"], 2);
        ws.send(tungstenite::Message::text(json!({"op": 6, "d": {"requestType": "GetVersion", "requestId": "v1"}}).to_string())).unwrap();
        let r = read_json(&mut ws).unwrap();
        assert_eq!(r["d"]["requestId"], "v1");
        assert_eq!(r["d"]["requestStatus"]["result"], true);
        assert_eq!(r["d"]["responseData"]["rpcVersion"], 1);
        ws.send(tungstenite::Message::text(json!({"op": 6, "d": {"requestType": "Nope", "requestId": "n"}}).to_string())).unwrap();
        assert_eq!(read_json(&mut ws).unwrap()["d"]["requestStatus"]["code"], 204);
        // past the time to identify, an identified client is still served (the deadline was only for identifying)
        std::thread::sleep(IDENTIFY_WITHIN + Duration::from_millis(500));
        if let tungstenite::stream::MaybeTlsStream::Plain(s) = ws.get_ref() {
            s.set_read_timeout(Some(Duration::from_secs(3))).unwrap();
        }
        ws.send(tungstenite::Message::text(json!({"op": 6, "d": {"requestType": "GetVersion", "requestId": "v2"}}).to_string())).unwrap();
        assert_eq!(read_json(&mut ws).expect("answered after the deadline")["d"]["requestId"], "v2");
        let mut server = server;
        server.stop();
    }

    /// Stopping frees the port at once: turning the server off and on (a new password, the local network) binds again.
    #[test]
    fn a_restart_on_the_same_port_works() {
        let (tx, _rx) = async_channel::unbounded();
        // a fixed port below the system's range for ports it hands out (bind to port 0, a connection's own end): no
        // other socket of this process or another is given it between a stop and the start again, as one from that
        // range can be; the first free one of a few
        let range = std::fs::read_to_string("/proc/sys/net/ipv4/ip_local_port_range").unwrap_or_default();
        let low: u16 = range.split_whitespace().next().and_then(|p| p.parse().ok()).unwrap_or(32768);
        // (from a place of its own in 8000 ports: another run of these tests at the same time, in another process,
        // does not pick the same one)
        let span = 8000u32;
        let first_try = (std::process::id().wrapping_mul(2_654_435_761) ^ std::time::UNIX_EPOCH.elapsed().unwrap_or_default().subsec_nanos()) % span;
        let base = u32::from(low.saturating_sub(9000));
        let (settings, first) = (0..200)
            .map(|i| (base + (first_try + i * 37) % span) as u16)
            .find_map(|port| {
                let settings = Settings { enabled: true, port, password: "a-password-long-enough".into(), lan: false };
                start(&settings, tx.clone()).ok().map(|s| (settings, s))
            })
            .expect("a free port");
        drop(first);
        for _ in 0..3 {
            let server = start(&settings, tx.clone()).unwrap_or_else(|e| panic!("the port is free again: {e}; {}", holders(settings.port)));
            drop(server);
        }
    }

    /// Only this machine unless the local network is allowed: the listening address is 127.0.0.1, and 0.0.0.0 only with
    /// `lan`.
    #[test]
    fn it_listens_on_this_machine_unless_the_local_network_is_allowed() {
        let (tx, _rx) = async_channel::unbounded();
        let here = start(&Settings { enabled: true, port: 0, password: "a-password-long-enough".into(), lan: false }, tx.clone()).unwrap();
        assert_eq!(here.ip, IpAddr::from([127, 0, 0, 1]));
        let lan = start(&Settings { enabled: true, port: 0, password: "a-password-long-enough".into(), lan: true }, tx).unwrap();
        assert_eq!(lan.ip, IpAddr::from([0, 0, 0, 0]));
    }

    /// The wait for a port just freed is only for the port our own server stopped on: another port, busy, is refused at
    /// once even right after a stop elsewhere.
    #[test]
    fn the_wait_is_only_for_our_own_port() {
        let (tx, _rx) = async_channel::unbounded();
        let (_other, busy) = held_by_another_program();
        // our server stopped a moment ago, on another port
        LAST_CLOSED.lock().unwrap().push((busy.wrapping_add(1).max(1024), std::time::Instant::now()));
        let t0 = std::time::Instant::now();
        let e = start(&Settings { enabled: true, port: busy, password: "a-password-long-enough".into(), lan: false }, tx).err().expect("busy");
        assert_eq!(e.kind(), std::io::ErrorKind::AddrInUse);
        assert!(t0.elapsed() < Duration::from_millis(200), "{:?}", t0.elapsed());
    }

    /// Stopping waits while a program is being started elsewhere in this process (its fork holds a copy of the
    /// listening socket until its exec): when stop returns, no child has the port.
    #[test]
    fn stopping_waits_for_a_program_being_started() {
        let (tx, _rx) = async_channel::unbounded();
        let settings = Settings { enabled: true, port: 0, password: "a-password-long-enough".into(), lan: false };
        let mut server = start(&settings, tx).unwrap();
        // a start in flight (as cast_core::fork::spawn holds it)
        let (hold, held) = std::sync::mpsc::channel::<()>();
        let (go, gone) = std::sync::mpsc::channel::<()>();
        let starting = std::thread::spawn(move || {
            let _in_flight = cast_core::fork::spawning();
            go.send(()).unwrap();
            let _ = held.recv();
        });
        gone.recv().unwrap();
        let (done, stopped) = std::sync::mpsc::channel();
        let stopper = std::thread::spawn(move || {
            server.stop();
            done.send(()).unwrap();
        });
        assert!(stopped.recv_timeout(Duration::from_millis(300)).is_err(), "stop returned while a start was in flight");
        hold.send(()).unwrap();
        stopped.recv_timeout(Duration::from_secs(5)).expect("stopped once the start was done");
        starting.join().unwrap();
        stopper.join().unwrap();
    }

    /// A port another program holds (OBS on 4455) is refused at once: the start runs on the GTK thread (the Control page
    /// applies the settings), and only the port our own server just freed is waited for.
    #[test]
    fn a_port_someone_else_holds_is_refused_at_once() {
        let (tx, _rx) = async_channel::unbounded();
        let (_other, busy) = held_by_another_program();
        let settings = Settings { enabled: true, port: busy, password: "a-password-long-enough".into(), lan: false };
        let t0 = std::time::Instant::now();
        let e = start(&settings, tx).err().expect("busy");
        assert_eq!(e.kind(), std::io::ErrorKind::AddrInUse);
        assert!(t0.elapsed() < Duration::from_millis(200), "{:?}", t0.elapsed());
    }

    /// A port held as another program would hold it, and never one our servers of the other tests here freed lately:
    /// the system may give that one out again, and then the wait for our own port rightly applies (seen once in 180
    /// runs of the tests under load).
    fn held_by_another_program() -> (TcpListener, u16) {
        let recent = |p: u16| {
            LAST_CLOSED
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .iter()
                .any(|(q, at)| *q == p && at.elapsed() < Duration::from_secs(3))
        };
        (0..100)
            .map(|_| TcpListener::bind("127.0.0.1:0").unwrap())
            .map(|l| {
                let p = l.local_addr().unwrap().port();
                (l, p)
            })
            .find(|(_, p)| !recent(*p))
            .expect("a port no server here freed")
    }

    /// Who listens on `port` now (from /proc: the processes of this user with that socket), to say why a bind failed.
    fn holders(port: u16) -> String {
        let hex = format!(":{port:04X} ");
        let inodes: Vec<String> = ["/proc/net/tcp", "/proc/net/tcp6"]
            .iter()
            .filter_map(|f| std::fs::read_to_string(f).ok())
            .flat_map(|t| {
                t.lines()
                    .filter(|l| l.split_whitespace().nth(1).is_some_and(|a| format!("{a} ").ends_with(&hex)))
                    .filter_map(|l| {
                        let f: Vec<&str> = l.split_whitespace().collect();
                        // the inode, and the state (0A: listening, 06: time-wait, 01: connected)
                        Some(format!("{} state {}", f.get(9)?, f.get(3)?))
                    })
                    .collect::<Vec<_>>()
            })
            .collect();
        let mut who = Vec::new();
        for pid in
            std::fs::read_dir("/proc").into_iter().flatten().flatten().filter_map(|e| e.file_name().to_str().and_then(|n| n.parse::<u32>().ok()))
        {
            let Ok(fds) = std::fs::read_dir(format!("/proc/{pid}/fd")) else { continue };
            for fd in fds.flatten() {
                let link = std::fs::read_link(fd.path()).map(|l| l.display().to_string()).unwrap_or_default();
                if inodes.iter().any(|i| i.split(' ').next().is_some_and(|i| link == format!("socket:[{i}]"))) {
                    let cmd = std::fs::read_to_string(format!("/proc/{pid}/cmdline")).unwrap_or_default().replace('\0', " ");
                    who.push(format!(
                        "{pid} ({}{})",
                        if pid == std::process::id() { "this test, " } else { "" },
                        cmd.chars().take(120).collect::<String>()
                    ));
                }
            }
        }
        format!("sockets {inodes:?}, held by {who:?}")
    }

    /// At most MAX_CLIENTS at once: one more is closed at once (a page or a device cannot pile up threads).
    #[test]
    fn clients_are_limited() {
        let settings = Settings { enabled: true, port: 0, password: "a-password-long-enough".into(), lan: false };
        let (tx, _rx) = async_channel::unbounded();
        let server = start(&settings, tx).unwrap();
        let port = server.port();
        let connect = || tungstenite::connect(format!("ws://127.0.0.1:{port}")).map(|c| c.0);
        let mut held = Vec::new();
        let t0 = std::time::Instant::now();
        while held.len() < MAX_CLIENTS && t0.elapsed() < Duration::from_secs(5) {
            if let Ok(ws) = connect() {
                held.push(ws);
            }
        }
        assert_eq!(held.len(), MAX_CLIENTS);
        std::thread::sleep(Duration::from_millis(200));
        assert!(connect().is_err(), "one more is turned away");
        drop(held);
    }

    /// A client that opened the WebSocket but never identifies is closed; one that drips its opening is too.
    #[test]
    fn slow_clients_do_not_keep_a_place() {
        use std::io::{Read as _, Write as _};
        let settings = Settings { enabled: true, port: 0, password: "a-password-long-enough".into(), lan: false };
        let (tx, _rx) = async_channel::unbounded();
        let server = start(&settings, tx).unwrap();
        let port = server.port();
        let t0 = std::time::Instant::now();
        let mut ws = loop {
            if let Ok(c) = tungstenite::connect(format!("ws://127.0.0.1:{port}")) {
                break c.0;
            }
            assert!(t0.elapsed() < Duration::from_secs(5));
        };
        let _hello = ws.read();
        std::thread::sleep(IDENTIFY_WITHIN + Duration::from_millis(800));
        let closed = (0..20).any(|_| ws.read().is_err());
        assert!(closed, "not identified in time: closed");
        // the opening dripped a byte at a time, never finished: cut at its deadline, not kept while bytes come
        let mut c = TcpStream::connect(("127.0.0.1", port)).unwrap();
        let t0 = std::time::Instant::now();
        let head = b"GET / HTTP/1.1\r\nHost: x\r\nUpgrade: websocket\r\nX-Pad: ";
        let mut cut_after = None;
        for b in head.iter().chain(std::iter::repeat(&b'a')) {
            if c.write_all(&[*b]).is_err() {
                cut_after = Some(t0.elapsed());
                break;
            }
            std::thread::sleep(Duration::from_millis(100));
            if t0.elapsed() > HANDSHAKE_WITHIN + Duration::from_secs(4) {
                break;
            }
        }
        let _ = c.read(&mut [0u8; 1]);
        assert!(cut_after.is_some_and(|t| t < HANDSHAKE_WITHIN + Duration::from_secs(2)), "a dripped opening is cut at its deadline: {cut_after:?}");
        // the WebSocket open, then a frame dripped a byte at a time (each well inside a read's wait) and never an
        // Identify: cut when the time to identify is over, not kept while bytes come
        let (mut ws, _) = tungstenite::connect(format!("ws://127.0.0.1:{port}")).unwrap();
        let _hello = ws.read();
        let tungstenite::stream::MaybeTlsStream::Plain(mut c) = ws.into_inner() else { panic!("plain") };
        let t0 = std::time::Instant::now();
        // a masked text frame of 256 bytes
        let frame = [&[0x81u8, 0xfe, 0x01, 0x00, 1, 2, 3, 4][..], &[b'x'; 256][..]].concat();
        let mut cut_after = None;
        for b in &frame {
            if c.write_all(&[*b]).is_err() {
                cut_after = Some(t0.elapsed());
                break;
            }
            std::thread::sleep(Duration::from_millis(150));
            if t0.elapsed() > IDENTIFY_WITHIN + Duration::from_secs(4) {
                break;
            }
        }
        assert!(
            cut_after.is_some_and(|t| t < IDENTIFY_WITHIN + Duration::from_secs(2)),
            "a dripped frame is cut when the time to identify is over: {cut_after:?}"
        );
    }

    #[test]
    fn a_yes_is_decided_again_when_it_comes() {
        assert_eq!(after_yes(true, false, false), AfterYes::Start);
        assert_eq!(after_yes(true, true, false), AfterYes::Nothing, "it began meanwhile: a yes never stops it");
        assert_eq!(after_yes(false, true, true), AfterYes::Resume);
        assert_eq!(after_yes(false, true, false), AfterYes::Nothing, "resumed meanwhile");
        assert_eq!(after_yes(false, false, false), AfterYes::Nothing, "it ended meanwhile");
    }

    /// The answer is decided with the studio as it is when it comes: a yes to "start?" while a recording began
    /// meanwhile does nothing (never a second start or a stop), a no is refused with the words for it.
    #[test]
    fn the_answer_reads_the_studio_when_it_comes() {
        use crate::model::{Model, Phase};
        let idle = Model::default();
        assert_eq!(decide(true, true, &idle, None), Ok(AfterYes::Start));
        let recording = Model { phase: Phase::Recording, ..Model::default() };
        assert_eq!(decide(true, true, &recording, None), Ok(AfterYes::Nothing), "it began while the dialog was open");
        let mut paused = Model { phase: Phase::Recording, ..Model::default() };
        paused.stats.paused = true;
        assert_eq!(decide(true, false, &paused, None), Ok(AfterYes::Resume));
        assert_eq!(decide(true, false, &recording, None), Ok(AfterYes::Nothing), "resumed meanwhile");
        assert_eq!(decide(false, true, &idle, None), Err(cast_core::tr("The person did not start the recording.")));
        assert_eq!(decide(false, false, &paused, None), Err(cast_core::tr("The person kept it paused.")));
        // F13: the service's own state wins over the window's, which learns of a pause a moment later (ResumeRecord just
        // after PauseRecord said "Not paused.")
        assert_eq!(decide(true, false, &recording, Some(true)), Ok(AfterYes::Resume), "paused a moment ago");
        assert_eq!(decide(true, false, &paused, Some(false)), Ok(AfterYes::Nothing), "resumed a moment ago");
    }

    /// The kernel says whose a socket is: the owner of a real connection of this test (this user: the person, not
    /// limited); nobody for ends no socket has (another user, limited); a device by its address, an IPv6 one by its /64.
    #[test]
    fn the_kernel_says_whose_socket_it_is() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let here = listener.local_addr().unwrap();
        let client = TcpStream::connect(here).unwrap();
        let (_server_end, peer) = listener.accept().unwrap();
        // SAFETY: geteuid has no preconditions
        assert_eq!(socket_owner(peer, here), Some(unsafe { libc::geteuid() }));
        assert_eq!(peer_of(peer, here), Peer::Own);
        let t0 = std::time::Instant::now();
        for _ in 0..100 {
            socket_owner(peer, here);
        }
        assert!(t0.elapsed() < Duration::from_millis(500), "at once, however many sockets there are: {:?}", t0.elapsed());
        let gone: SocketAddr = "127.0.0.1:1".parse().unwrap();
        assert_eq!(socket_owner(gone, here), None);
        assert_eq!(peer_of(gone, here), Peer::OtherUser(None), "this computer, nobody found: another user");
        let lan: SocketAddr = "192.168.0.5:4455".parse().unwrap();
        assert_eq!(peer_of("192.0.2.7:5000".parse().unwrap(), lan), Peer::Device("192.0.2.7".parse().unwrap()));
        assert_eq!(peer_of("[::ffff:192.0.2.7]:5000".parse().unwrap(), lan), Peer::Device("192.0.2.7".parse().unwrap()));
        assert_eq!(peer_of("[2001:db8:1:2:ffff::99]:5000".parse().unwrap(), lan), Peer::Device("2001:db8:1:2::".parse().unwrap()));
        drop(client);
    }

    /// Each limited peer has its places and its bucket; the person's own programs have theirs, which no other peer's
    /// connections take.
    #[test]
    fn each_peer_has_its_own_limits() {
        let limits = Arc::new(Limits::default());
        let (other, device) = (Peer::OtherUser(Some(4242)), Peer::Device("192.0.2.1".parse().unwrap()));
        let held: Vec<Place> = (0..PLACES_EACH).map(|_| limits.place(other).unwrap()).collect();
        assert!(limits.place(other).is_none(), "{PLACES_EACH} places each");
        let more: Vec<Place> =
            (0..MAX_CLIENTS - PLACES_EACH).map(|i| limits.place(Peer::Device(IpAddr::from([192, 0, 2, 100 + i as u8]))).unwrap()).collect();
        assert!(limits.place(device).is_none(), "{MAX_CLIENTS} of the limited at most");
        let own: Vec<Place> = (0..MAX_CLIENTS).map(|_| limits.place(Peer::Own).expect("the person's places are their own")).collect();
        assert!(limits.place(Peer::Own).is_none());
        drop((own, more));
        // the bucket: a try per Identify, one at a time
        for _ in 0..TRIES as usize {
            let turn = limits.turn(other).unwrap();
            assert!(limits.turn(other).is_none(), "one Identify at a time");
            drop(turn);
        }
        assert!(limits.turn(other).is_none(), "no try left");
        limits.others().each.get_mut(&other).unwrap().at -= ONE_TRY_EVERY;
        assert!(limits.turn(other).is_some(), "one more after a while");
        let _device = limits.place(device).unwrap();
        assert!(limits.turn(device).is_some(), "another peer's bucket is its own");
        assert!(limits.turn(Peer::Device("192.0.2.200".parse().unwrap())).is_none(), "none for a peer with no place");
        drop(held);
    }

    /// What a client got for its Identify ([`identify_from`]).
    #[derive(Debug, PartialEq)]
    enum Outcome {
        Entered,
        /// Compared, and wrong.
        Wrong,
        /// Closed without comparing: no try left, or another being answered.
        TooMany,
        /// No place for it: closed before the opening.
        TurnedAway,
        /// The opening refused with this HTTP status.
        Refused(u16),
    }

    /// A connection to 127.0.0.1:`port` from `from` (127.0.0.2 is as much this computer as 127.0.0.1).
    fn connect_from(from: std::net::Ipv4Addr, port: u16) -> std::io::Result<TcpStream> {
        use std::os::fd::FromRawFd as _;
        let at = |ip: std::net::Ipv4Addr, port: u16| libc::sockaddr_in {
            sin_family: libc::AF_INET as libc::sa_family_t,
            sin_port: port.to_be(),
            sin_addr: libc::in_addr { s_addr: u32::from(ip).to_be() },
            sin_zero: [0; 8],
        };
        let (me, to, len) = (at(from, 0), at(std::net::Ipv4Addr::LOCALHOST, port), std::mem::size_of::<libc::sockaddr_in>() as libc::socklen_t);
        // SAFETY: a new socket, owned by the TcpStream at once; two addresses of the right type and length
        unsafe {
            let fd = libc::socket(libc::AF_INET, libc::SOCK_STREAM | libc::SOCK_CLOEXEC, 0);
            if fd < 0 {
                return Err(std::io::Error::last_os_error());
            }
            let s = TcpStream::from_raw_fd(fd);
            if libc::bind(fd, (&raw const me).cast(), len) != 0 || libc::connect(fd, (&raw const to).cast(), len) != 0 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(s)
        }
    }

    /// Identifies on the server at `port`, from `from`, with `password` (and `origin`, when given): what it got, and how
    /// long the Identify took to be answered.
    fn identify_from(from: std::net::Ipv4Addr, port: u16, password: &str, origin: Option<&str>) -> (Outcome, Duration) {
        use tungstenite::client::IntoClientRequest as _;
        let mut req = format!("ws://127.0.0.1:{port}").into_client_request().unwrap();
        if let Some(o) = origin {
            req.headers_mut().insert("Origin", o.parse().unwrap());
        }
        let stream = connect_from(from, port).unwrap();
        let _ = stream.set_read_timeout(Some(Duration::from_secs(10)));
        let mut ws = match tungstenite::client::client(req, stream) {
            Ok((ws, _)) => ws,
            Err(tungstenite::HandshakeError::Failure(tungstenite::Error::Http(r))) => return (Outcome::Refused(r.status().as_u16()), Duration::ZERO),
            Err(_) => return (Outcome::TurnedAway, Duration::ZERO),
        };
        let hello: Value = match ws.read() {
            Ok(tungstenite::Message::Text(t)) => serde_json::from_str(&t).unwrap(),
            _ => return (Outcome::TurnedAway, Duration::ZERO),
        };
        let (salt, challenge) = (hello["d"]["authentication"]["salt"].as_str().unwrap(), hello["d"]["authentication"]["challenge"].as_str().unwrap());
        let auth = auth_string(password, salt, challenge);
        let t0 = std::time::Instant::now();
        ws.send(tungstenite::Message::text(json!({"op": 1, "d": {"rpcVersion": 1, "authentication": auth}}).to_string())).unwrap();
        let outcome = match ws.read() {
            Ok(tungstenite::Message::Text(t)) if serde_json::from_str::<Value>(&t).unwrap()["op"] == 2 => Outcome::Entered,
            Ok(tungstenite::Message::Close(Some(f))) if f.reason == "Authentication failed" => Outcome::Wrong,
            Ok(tungstenite::Message::Close(Some(f))) if f.reason == cast_core::tr("Too many tries from here: try again later.") => Outcome::TooMany,
            other => panic!("{other:?}"),
        };
        (outcome, t0.elapsed())
    }

    /// The tests' peers: 127.0.0.2 is a program of another user, 127.0.0.3 and .4 two devices; the rest is who it is
    /// (this test's own connections: the person).
    fn test_peer(peer: SocketAddr, local: SocketAddr) -> Peer {
        match peer.ip().to_string().as_str() {
            "127.0.0.2" => Peer::OtherUser(Some(4242)),
            "127.0.0.3" => Peer::Device("192.0.2.1".parse().unwrap()),
            "127.0.0.4" => Peer::Device("192.0.2.2".parse().unwrap()),
            _ => peer_of(peer, local),
        }
    }

    const PERSON: std::net::Ipv4Addr = std::net::Ipv4Addr::new(127, 0, 0, 1);
    const OTHER_USER: std::net::Ipv4Addr = std::net::Ipv4Addr::new(127, 0, 0, 2);
    const DEVICE_A: std::net::Ipv4Addr = std::net::Ipv4Addr::new(127, 0, 0, 3);
    const DEVICE_B: std::net::Ipv4Addr = std::net::Ipv4Addr::new(127, 0, 0, 4);
    const RIGHT: &str = "a-password-long-enough";

    /// F23, the class: a program of another user guessing with many connections at once, the person's Stream Deck
    /// coming in meanwhile, and devices of the network. The guesses never go past the bucket and their answers take the
    /// same time right or wrong; the person always enters at once; a device is limited by its own bucket only; with no
    /// try left, or another Identify being answered, nothing is compared (the right password too is turned away).
    /// Before, after three wrong passwords from 127.0.0.1 the right one was refused for up to 10 min; then, a right one
    /// was answered at once and a wrong one later, and parallel connections guessed without limit.
    #[test]
    fn another_user_guessing_never_locks_the_person_out() {
        let settings = Settings { enabled: true, port: 0, password: RIGHT.into(), lan: false };
        let (tx, _rx) = async_channel::unbounded();
        let server = start_with(&settings, tx, test_peer).unwrap();
        let port = server.port();
        // the attack: 12 connections at once, again and again, for 2.5 s
        let t0 = std::time::Instant::now();
        let attack: Vec<_> = (0..12)
            .map(|_| {
                std::thread::spawn(move || {
                    let mut got = Vec::new();
                    while t0.elapsed() < Duration::from_millis(2500) {
                        got.push(identify_from(OTHER_USER, port, "wrong", None));
                    }
                    got
                })
            })
            .collect();
        for _ in 0..5 {
            std::thread::sleep(Duration::from_millis(300));
            let (outcome, took) = identify_from(PERSON, port, RIGHT, None);
            assert_eq!(outcome, Outcome::Entered, "the person enters during the attack");
            assert!(took < ANSWER_AFTER, "at once: {took:?}");
        }
        let got: Vec<(Outcome, Duration)> = attack.into_iter().flat_map(|t| t.join().unwrap()).collect();
        let compared: Vec<&Duration> = got.iter().filter(|(o, _)| *o == Outcome::Wrong).map(|(_, t)| t).collect();
        let most = TRIES + t0.elapsed().as_secs_f64() / ONE_TRY_EVERY.as_secs_f64();
        assert!(!compared.is_empty() && compared.len() as f64 <= most, "{} compared of {} tries, {most:.1} at most", compared.len(), got.len());
        assert!(compared.iter().all(|t| **t >= ANSWER_AFTER), "{compared:?}");
        assert!(got.iter().all(|(o, _)| matches!(o, Outcome::Wrong | Outcome::TooMany | Outcome::TurnedAway)), "never in");
        // a device: right or wrong, the answer comes at the same moment
        let (right, wrong) = (identify_from(DEVICE_A, port, RIGHT, None), identify_from(DEVICE_A, port, "wrong", None));
        assert_eq!((&right.0, &wrong.0), (&Outcome::Entered, &Outcome::Wrong));
        for took in [right.1, wrong.1] {
            assert!(took >= ANSWER_AFTER && took < ANSWER_AFTER + Duration::from_millis(150), "{right:?} {wrong:?}");
        }
        // its last try, then nothing is compared: the right password is turned away at once
        assert_eq!(identify_from(DEVICE_A, port, "wrong", None).0, Outcome::Wrong);
        let (outcome, took) = identify_from(DEVICE_A, port, RIGHT, None);
        assert_eq!(outcome, Outcome::TooMany, "no try left: not compared");
        assert!(took < ANSWER_AFTER, "{took:?}");
        // another device is limited by its own bucket only; while one Identify of it is answered, a second is not
        // compared
        let first = std::thread::spawn(move || identify_from(DEVICE_B, port, RIGHT, None));
        std::thread::sleep(ANSWER_AFTER / 3);
        assert_eq!(identify_from(DEVICE_B, port, RIGHT, None).0, Outcome::TooMany, "one at a time: not compared");
        assert_eq!(first.join().unwrap().0, Outcome::Entered);
        assert_eq!(identify_from(PERSON, port, RIGHT, None).0, Outcome::Entered);
        let mut server = server;
        server.stop();
    }

    /// A web page cannot open it: a browser's request says the page's origin; a native client's says none, or its own
    /// address (Python's websocket-client). A page whose name was made to point here names it by that name.
    #[test]
    fn a_web_page_cannot_reach_the_studio() {
        let req = |origin: Option<&str>, host: &str| {
            let mut r = tungstenite::http::Request::builder().header("Host", host);
            if let Some(o) = origin {
                r = r.header("Origin", o);
            }
            r.body(()).unwrap()
        };
        assert!(opening_allowed(&req(None, "127.0.0.1:4455")), "obs-websocket-js, Companion, Stream Deck");
        assert!(opening_allowed(&req(Some("http://127.0.0.1:4455"), "127.0.0.1:4455")), "obsws-python");
        assert!(opening_allowed(&req(Some("http://localhost:4455"), "localhost:4455")));
        assert!(opening_allowed(&req(Some("http://[::1]:4455"), "[::1]:4455")));
        assert!(opening_allowed(&req(Some("http://192.168.0.5:4455"), "192.168.0.5:4455")), "from the local network");
        assert!(!opening_allowed(&req(Some("https://site.example"), "127.0.0.1:4455")), "a page");
        assert!(!opening_allowed(&req(Some("null"), "127.0.0.1:4455")), "a file opened in the browser");
        assert!(!opening_allowed(&req(Some("http://localhost:8080"), "localhost:4455")), "a page of another local server");
        assert!(!opening_allowed(&req(Some("http://site.example:4455"), "site.example:4455")), "DNS rebinding");
        assert!(!opening_allowed(&req(Some("http://127.0.0.1:4455"), "")), "no Host");
        // through the server
        let settings = Settings { enabled: true, port: 0, password: RIGHT.into(), lan: false };
        let (tx, _rx) = async_channel::unbounded();
        let server = start(&settings, tx).unwrap();
        let port = server.port();
        assert_eq!(identify_from(PERSON, port, RIGHT, Some("https://site.example")).0, Outcome::Refused(403));
        assert_eq!(identify_from(PERSON, port, RIGHT, Some(&format!("http://127.0.0.1:{port}"))).0, Outcome::Entered);
        assert_eq!(identify_from(PERSON, port, RIGHT, None).0, Outcome::Entered);
        let mut server = server;
        server.stop();
    }

    /// F17: a program that leaves while its request waits for the studio has it withdrawn (the studio does nothing for
    /// it, and closes the question it opened); one it sent before leaving and not yet read never reaches the studio
    /// (the recording started "PAUSED" by requests run after their program was gone).
    #[test]
    fn the_requests_of_a_program_that_left_are_withdrawn() {
        let settings = Settings { enabled: true, port: 0, password: "a-password-long-enough".into(), lan: false };
        let (tx, rx) = async_channel::unbounded::<Ask>();
        let server = start(&settings, tx).unwrap();
        let (mut ws, _) = tungstenite::connect(format!("ws://127.0.0.1:{}", server.port())).unwrap();
        let Ok(tungstenite::Message::Text(t)) = ws.read() else { panic!("Hello") };
        let hello: Value = serde_json::from_str(&t).unwrap();
        let (salt, challenge) = (hello["d"]["authentication"]["salt"].as_str().unwrap(), hello["d"]["authentication"]["challenge"].as_str().unwrap());
        let auth = auth_string("a-password-long-enough", salt, challenge);
        ws.send(tungstenite::Message::text(json!({"op": 1, "d": {"rpcVersion": 1, "authentication": auth}}).to_string())).unwrap();
        assert!(matches!(ws.read(), Ok(tungstenite::Message::Text(_))), "Identified");
        // two requests, then it leaves: the first waits for the studio (the person's question), the second is still unread
        for id in ["r1", "r2"] {
            ws.send(tungstenite::Message::text(json!({"op": 6, "d": {"requestType": "StartRecord", "requestId": id}}).to_string())).unwrap();
        }
        let first = rx.recv_blocking().unwrap();
        assert!(matches!(first.action, Action::StartRecord) && !first.withdrawn());
        drop(ws);
        let until = std::time::Instant::now() + Duration::from_secs(3);
        while !first.withdrawn() && std::time::Instant::now() < until {
            std::thread::sleep(Duration::from_millis(20));
        }
        assert!(first.withdrawn(), "withdrawn once its program left");
        std::thread::sleep(Duration::from_millis(600));
        assert!(rx.try_recv().is_err(), "the second request is never asked");
        let mut server = server;
        server.stop();
    }

    #[test]
    fn capturing_is_asked_of_the_person() {
        assert!(asks_person(&Action::StartRecord, false, false).is_some());
        assert!(asks_person(&Action::ToggleRecord, false, false).is_some());
        assert!(asks_person(&Action::ToggleRecord, true, false).is_none(), "stopping is not asked");
        assert!(asks_person(&Action::ResumeRecord, true, true).is_some());
        assert!(asks_person(&Action::TogglePause, true, true).is_some());
        assert!(asks_person(&Action::TogglePause, true, false).is_none(), "pausing is not asked");
        assert!(asks_person(&Action::StopRecord, true, false).is_none());
    }

    /// The settings (the password) are private; kept as asked last; and those that cannot be kept never leave the old ones
    /// (on, with the old password) to be believed later.
    #[test]
    fn the_settings_are_private_and_never_the_old_ones() {
        use std::os::unix::fs::PermissionsExt;
        let dir = std::env::temp_dir().join(format!("kalango-cast-obsws-{}", std::process::id()));
        let mode = |p: &std::path::Path, m: u32| std::fs::set_permissions(p, std::fs::Permissions::from_mode(m));
        let _ = mode(&dir, 0o700);
        let _ = std::fs::remove_dir_all(&dir);
        let path = dir.join("obs-websocket.json");
        let on = Settings { enabled: true, port: 4455, password: "a-password-long-enough".into(), lan: true };
        on.keep_in(&path).unwrap();
        assert_eq!(std::fs::metadata(&path).unwrap().permissions().mode() & 0o777, 0o600);
        let read = Settings::load_from(&path);
        assert!(read.enabled && read.lan && read.password == on.password);
        // many at once, in whatever order their threads run: the last one is what is kept
        let k = Keeper::at(path.clone());
        let mut answers: Vec<_> = (0..40).map(|i| k.keep(Settings { port: 5000 + i, ..on.clone() })).collect();
        assert_eq!(answers.pop().unwrap().recv_blocking(), Ok(Ok(())));
        answers.into_iter().for_each(|a| {
            let _ = a.recv_blocking();
        });
        assert_eq!(Settings::load_from(&path).port, 5039);
        // SAFETY: geteuid only reads.
        if unsafe { libc::geteuid() } == 0 {
            return eprintln!("root writes anywhere: the read-only folder is not checked");
        }
        // turned off, and it cannot be written: the old one does not come back on
        mode(&dir, 0o500).unwrap();
        let e = k.keep(Settings { enabled: false, ..on.clone() }).recv_blocking().unwrap().unwrap_err();
        assert!(
            matches!(e, Unkept::Erased(_))
                && unkept_text(&e).contains(match &e {
                    Unkept::Erased(w) | Unkept::Stuck(w) => w.as_str(),
                })
        );
        assert!(!Settings::load_from(&path).enabled);
        mode(&dir, 0o700).unwrap();
        assert!(!Settings::load_from(&path).enabled, "erased");
        // nor can it be erased: said so, and not believed while the folder is so
        on.keep_in(&path).unwrap();
        mode(&path, 0o400).unwrap();
        mode(&dir, 0o500).unwrap();
        assert!(matches!(k.keep(Settings { enabled: false, ..on.clone() }).recv_blocking(), Ok(Err(Unkept::Stuck(_)))));
        assert!(!Settings::load_from(&path).enabled);
        mode(&dir, 0o700).unwrap();
        let _ = std::fs::remove_dir_all(&dir);
    }
}
