//! `kalango-castd`'s control channel: JSON-RPC 2.0, one request per line, over a Unix socket at
//! `$XDG_RUNTIME_DIR/kalango/cast.sock` (mode 0600 in a 0700 folder). Every connection's peer is checked with
//! `SO_PEERCRED`: only processes of the same user are served.
//!
//! Methods: `capabilities`, `sources.list`, `record.start` {source, path, encoder?, codec?, fps?, bitrate_kbps?,
//! desktop_audio?, mic?, overwrite?}, `record.stop`, `record.status`, `consent.approve` {token},
//! `consent.deny` {token}, `consent.handler.register`.
//!
//! **Consent.** Being the same user is not consent: any program of the person's could otherwise start recording the
//! screen and the microphone. With `consent = "ask"` (the default; `$XDG_CONFIG_HOME/kalango/cast.toml`), `record.start`
//! answers error -32001 `consent_required` and gives a one-time approval code only to the daemon's own trusted
//! channel (the [`Hook`], which `kalango-castd` prints on the person's terminal); the person runs
//! `kalango-cast approve CODE`, and the same `record.start` is then accepted once. This stops clients that cannot see
//! the terminal (agents through kalangod, scripts); it does **not** stop a hostile program of the same user that can
//! read the terminal or the daemon's memory.
//!
//! **A UI as the consent handler.** A trusted UI (`kalango-cast-app`) can register its connection with
//! `consent.handler.register` (the peer's uid is checked again: only the daemon's own user). From then on the
//! approval code and the recording's lifecycle are pushed to that connection as JSON-RPC notifications (`method`
//! "event", `params.type` = `consent_requested` {what, token, ttl_s} | `recording_started` | `recording_stopped` |
//! `recording_failed`), the code is **no longer printed on the terminal**, and `consent.approve`/`consent.deny` are
//! accepted **only from that connection**. **Registration needs a secret**: only the app that spawned the daemon has
//! it (it hands it over on a socketpair after the daemon says it is ready, see [`receive_secret`]), and `register`
//! must present it (`params.secret`, constant-time compare). A daemon that was not given a secret (started by systemd
//! or by hand) has **no handler at all**: consent stays on the terminal/journal path. The peer's executable is not a
//! credential and is not looked at. Nothing is handed over, and the terminal notice is not silenced, before
//! authentication succeeds.

use std::io::{BufRead, BufReader, Read, Write};
use std::os::fd::AsRawFd;
use std::os::unix::fs::{DirBuilderExt, FileTypeExt, MetadataExt, PermissionsExt};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use cast_core::{tr, trf, Source};
use serde_json::{json, Value};

use crate::recorder::{AudioChoice, FailNotify, RecordOptions, Recorder, StartError};
use crate::stats::Status;

/// The longest request line served (bytes, without the newline).
pub const MAX_LINE: usize = 1 << 20;
/// The most connections served at once.
pub const MAX_CONNECTIONS: usize = 16;
/// How long an approval request, and an approval, stay valid.
const CONSENT_TTL: Duration = Duration::from_secs(120);
/// Wrong approval codes after which the request is cancelled.
const MAX_WRONG_CODES: u32 = 5;

/// Separates the message from the request id inside a `consent_required` error until `handle_from` moves the id into
/// the error's `data`.
const ID_MARK: char = '\u{0}';

/// The error code of `record.start` when the person has not approved.
pub const CONSENT_REQUIRED: i64 = -32001;

/// The socket's default path.
pub fn default_socket() -> Option<PathBuf> {
    let dir = std::env::var_os("XDG_RUNTIME_DIR").filter(|d| !d.is_empty())?;
    Some(PathBuf::from(dir).join("kalango").join("cast.sock"))
}

/// The uid of a connected peer (`SO_PEERCRED`).
pub fn peer_uid(stream: &UnixStream) -> Option<u32> {
    let mut cred = libc::ucred { pid: 0, uid: 0, gid: 0 };
    let mut len = std::mem::size_of::<libc::ucred>() as libc::socklen_t;
    // SAFETY: getsockopt writes at most `len` bytes into the ucred we pass; the fd is a connected Unix socket.
    let r = unsafe { libc::getsockopt(stream.as_raw_fd(), libc::SOL_SOCKET, libc::SO_PEERCRED, (&mut cred as *mut libc::ucred).cast(), &mut len) };
    (r == 0).then_some(cred.uid)
}

/// The pid and uid of a connected peer (`SO_PEERCRED`).
pub fn peer_cred(stream: &UnixStream) -> Option<(u32, u32)> {
    let mut cred = libc::ucred { pid: 0, uid: 0, gid: 0 };
    let mut len = std::mem::size_of::<libc::ucred>() as libc::socklen_t;
    // SAFETY: getsockopt writes at most `len` bytes into the ucred we pass; the fd is a connected Unix socket.
    let r = unsafe { libc::getsockopt(stream.as_raw_fd(), libc::SOL_SOCKET, libc::SO_PEERCRED, (&mut cred as *mut libc::ucred).cast(), &mut len) };
    (r == 0).then_some((cred.pid as u32, cred.uid))
}

/// Who a process is: its pid and when it started (the 22nd field of `/proc/<pid>/stat`, in clock ticks since boot), so a
/// pid used again by another process later is never taken for it. None when it cannot be read.
pub fn process_identity(pid: u32) -> Option<(u32, u64)> {
    if pid == 0 {
        return None;
    }
    let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    Some((pid, start_of(&stat)?))
}

/// The start time in a `/proc/<pid>/stat` line. The command name (2nd field) may hold spaces and parentheses: the
/// fields after it start past its last ')'.
fn start_of(stat: &str) -> Option<u64> {
    stat[stat.rfind(')')? + 1..].split_whitespace().nth(19)?.parse().ok()
}

/// Compares two secrets without stopping at the first different byte (the length is not secret).
pub fn ct_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    a.iter().zip(b).fold(0u8, |acc, (x, y)| acc | (x ^ y)) == 0
}

/// Overwrites a buffer with zeros in a way the compiler may not remove.
pub fn zeroize(buf: &mut [u8]) {
    for b in buf.iter_mut() {
        // SAFETY: `b` is a valid, aligned, exclusive reference to a byte.
        unsafe { std::ptr::write_volatile(b, 0) };
    }
    std::sync::atomic::compiler_fence(Ordering::SeqCst);
}

/// The daemon's half of the secret handshake on the socketpair end `fd` the parent left us (`--secret-fd N`): says
/// "ready" with one byte, then reads the secret the parent sends (up to 256 bytes, until it closes its writing side),
/// zeroizes its buffers and closes the descriptor. The caller must already have set `PR_SET_DUMPABLE` to 0: the
/// parent sends the secret only after reading the ready byte, so nothing secret exists before that point.
pub fn receive_secret(fd: i32, timeout: Duration) -> std::io::Result<String> {
    use std::os::fd::FromRawFd;
    // SAFETY: the parent passed this descriptor to us for this one purpose and nothing else in the process uses it;
    // the UnixStream takes ownership and closes it when dropped.
    let mut sock = unsafe { UnixStream::from_raw_fd(fd) };
    sock.set_read_timeout(Some(timeout))?;
    sock.set_write_timeout(Some(timeout))?;
    sock.write_all(&[READY])?;
    let mut buf = [0u8; 256];
    let mut len = 0;
    let result = loop {
        match sock.read(&mut buf[len..]) {
            Ok(0) => break Ok(()),
            Ok(n) => {
                len += n;
                if len == buf.len() {
                    break Err(std::io::Error::other("the handler secret is too long"));
                }
            }
            Err(e) => break Err(e),
        }
    };
    let secret = result.and_then(|()| {
        let text = std::str::from_utf8(&buf[..len]).map_err(std::io::Error::other)?.trim().to_string();
        if text.len() < 16 {
            return Err(std::io::Error::other("the handler secret is too short"));
        }
        Ok(text)
    });
    zeroize(&mut buf);
    secret
}

/// The byte the daemon sends when it is ready to receive the secret.
pub const READY: u8 = b'R';

/// Only a peer of the daemon's own user is served (an unknown peer is not).
pub fn peer_allowed(peer: Option<u32>, me: u32) -> bool {
    peer == Some(me)
}

fn my_uid() -> u32 {
    // SAFETY: getuid has no preconditions.
    unsafe { libc::getuid() }
}

/// Creates the folder (0700, ours) and binds the socket (0600). A stale socket is replaced; anything else at that
/// path is left alone and refused; a folder owned by someone else or open to others is refused.
pub fn bind(path: &Path) -> std::io::Result<UnixListener> {
    let dir = path.parent().ok_or_else(|| std::io::Error::other("socket path"))?;
    if !dir.exists() {
        std::fs::DirBuilder::new().recursive(true).mode(0o700).create(dir)?;
    }
    let meta = std::fs::metadata(dir)?;
    if meta.uid() != my_uid() || meta.mode() & 0o077 != 0 {
        return Err(std::io::Error::other(format!("{}: {}", dir.display(), tr("the folder must be yours and closed to others (0700)"))));
    }
    if let Ok(m) = std::fs::symlink_metadata(path) {
        if !m.file_type().is_socket() {
            return Err(std::io::Error::other(format!("{}: {}", path.display(), tr("exists and is not a socket: not removing it"))));
        }
        // a live daemon answers; a stale socket does not
        if UnixStream::connect(path).is_ok() {
            return Err(std::io::Error::other(tr("kalango-castd is already running")));
        }
        std::fs::remove_file(path)?;
    }
    let listener = UnixListener::bind(path)?;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))?;
    Ok(listener)
}

/// Whether a client may start recording without the person approving it first.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum Consent {
    /// Every `record.start` needs a one-time approval (the default).
    #[default]
    Ask,
    /// Any client of the same user may record (the person chose this).
    Allow,
}

/// `consent = "ask" | "allow"` from a config file's text; anything else (or nothing) is `Ask`.
pub fn consent_from_config(text: &str) -> Consent {
    for line in text.lines() {
        let line = line.split('#').next().unwrap_or("").trim();
        if let Some((k, v)) = line.split_once('=') {
            if k.trim() == "consent" {
                return match v.trim().trim_matches('"') {
                    "allow" => Consent::Allow,
                    _ => Consent::Ask,
                };
            }
        }
    }
    Consent::Ask
}

/// The person's choice, from `$XDG_CONFIG_HOME/kalango/cast.toml` (`~/.config/...`); `Ask` when absent.
pub fn load_consent() -> Consent {
    let base = std::env::var_os("XDG_CONFIG_HOME")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".config")));
    base.and_then(|b| std::fs::read_to_string(b.join("kalango").join("cast.toml")).ok()).map(|t| consent_from_config(&t)).unwrap_or_default()
}

/// What the daemon tells its trusted channel (the [`Hook`]): the approval code (never sent to clients), and the
/// recording's lifecycle, for an indicator.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Event {
    /// A request is held for approval. `request_id` names it (not secret): the client whose `record.start` created it
    /// is told the same id in the `consent_required` error's `data`, so a UI can tell its own request from another's.
    ConsentRequested {
        what: String,
        token: String,
        request_id: String,
    },
    /// A held request was replaced by a different one before it was answered (its code is dead).
    ConsentSuperseded {
        request_id: String,
    },
    RecordingStarted {
        path: String,
    },
    RecordingStopped {
        path: String,
    },
    RecordingFailed {
        path: String,
        error: String,
    },
    /// The live was ended here, not by the person (the app that showed it froze or closed): why.
    LiveEnded {
        why: String,
    },
}

/// A callback for [`Event`]s. `kalango-castd` prints them on its terminal; a shell can show an indicator.
pub type Hook = Box<dyn Fn(&Event) + Send + Sync>;

/// Limits of the control channel.
#[derive(Clone, Copy, Debug)]
pub struct Limits {
    pub line: usize,
    pub connections: usize,
    /// How long an approval request, and an approval, stay valid.
    pub ttl: Duration,
}

impl Default for Limits {
    fn default() -> Self {
        Limits { line: MAX_LINE, connections: MAX_CONNECTIONS, ttl: CONSENT_TTL }
    }
}

struct Pending {
    token: String,
    /// The request's public name (see [`Event::ConsentRequested`]).
    id: String,
    /// What the person was asked to approve (kept to hand it to a handler that registers later).
    what: String,
    /// The request that was held (its parameters, as text): the approval is for this one only.
    fingerprint: String,
    created: Instant,
    approved: bool,
    wrong: u32,
    /// This approval was given back once already (after a start that failed for the environment): never twice.
    restored: bool,
}

/// What a used-up approval was, to give it back after an environment failure.
#[derive(Clone, Copy)]
struct Approval {
    /// When the person gave it (the first approval's clock; a restore does not renew it).
    created: Instant,
    restored: bool,
}

/// The write side of a connection, shared between its own thread (replies) and the daemon (pushed events).
type SharedOut = Arc<Mutex<UnixStream>>;

/// What a request knows about the connection it came on.
pub struct ConnCtx {
    id: u64,
    uid: Option<u32>,
    /// The process at the other end ([`process_identity`]), when known.
    process: Option<(u32, u64)>,
    out: SharedOut,
}

/// The connection registered as the consent handler, and its process (the app the person uses).
struct HandlerSlot {
    conn: u64,
    process: Option<(u32, u64)>,
    out: SharedOut,
}

/// How long a pushed event may block on a handler that does not read before it is dropped as dead.
const PUSH_TIMEOUT: Duration = Duration::from_secs(1);

/// Locks, whatever happened to the lock's last holder: a thread that panicked must not make the daemon answer "lock"
/// for ever (nor stop it from stopping the recording at exit). The data is plain state that every holder leaves
/// consistent before it can fail.
use crate::stats::lock;

/// A recording the daemon holds: a real [`Recorder`], or a stand-in in tests.
pub trait Running: Send {
    fn status(&self) -> Status;
    /// What stops the capture, leaving the writer to `stop` (a recording that failed). It is called without the
    /// daemon's lock held: stopping the capture joins threads and talks to the compositor.
    fn halt_handle(&self) -> Box<dyn FnOnce() + Send>;
    fn stop(self: Box<Self>) -> Result<(cast_mux::Summary, Status), String>;
    /// Ends a start that was cancelled: nothing it recorded is kept or put in place.
    fn cancel(self: Box<Self>) {
        let _ = self.stop();
    }
    /// The start is published (running): a replacement may now take the old recording's place.
    fn published(&self) {}
    /// Marks this moment of the recording.
    fn mark(&self, _label: &str, _at_s: Option<f64>) -> Result<cast_core::markers::Marker, String> {
        Err(tr("This recording does not take markers").into())
    }
    /// Takes back a marker; false when there was none.
    fn unmark(&self, _at_s: f64, _label: &str) -> Result<bool, String> {
        Err(tr("This recording does not take markers").into())
    }
    /// Pauses (`true`) or resumes (`false`) the recording.
    fn set_paused(&self, _paused: bool) -> Result<(), String> {
        Err(tr("This recording cannot be paused").into())
    }
    /// A copy of the replay buffer and where its clip goes.
    fn replay_snapshot(&self) -> Result<(cast_mux::Config, Vec<crate::replay::Sample>, PathBuf), String> {
        Err(tr("This recording has no replay buffer").into())
    }
    /// The live: what is recorded also goes to these destinations.
    fn live_start(&self, _dests: Vec<crate::live::Destination>) -> Result<(), String> {
        Err(tr("This recording cannot go live").into())
    }
    fn live_stop(&self) -> Result<Vec<crate::live::DestStatus>, String> {
        Err(tr("The live is not on").into())
    }
    fn live_status(&self) -> Vec<crate::live::DestStatus> {
        Vec::new()
    }
}

impl Running for Recorder {
    fn status(&self) -> Status {
        Recorder::status(self)
    }
    fn halt_handle(&self) -> Box<dyn FnOnce() + Send> {
        let capture = self.capture();
        Box::new(move || capture.halt())
    }
    fn stop(self: Box<Self>) -> Result<(cast_mux::Summary, Status), String> {
        Recorder::stop(*self)
    }
    fn cancel(self: Box<Self>) {
        Recorder::cancel(*self)
    }
    fn published(&self) {
        Recorder::publish(self)
    }
    fn mark(&self, label: &str, at_s: Option<f64>) -> Result<cast_core::markers::Marker, String> {
        Recorder::mark(self, label, at_s)
    }
    fn unmark(&self, at_s: f64, label: &str) -> Result<bool, String> {
        Recorder::unmark(self, at_s, label)
    }
    fn set_paused(&self, paused: bool) -> Result<(), String> {
        if paused {
            Recorder::pause(self)
        } else {
            Recorder::resume(self)
        }
    }
    fn replay_snapshot(&self) -> Result<(cast_mux::Config, Vec<crate::replay::Sample>, PathBuf), String> {
        Recorder::replay_snapshot(self)
    }
    fn live_start(&self, dests: Vec<crate::live::Destination>) -> Result<(), String> {
        Recorder::live_start(self, dests)
    }
    fn live_stop(&self) -> Result<Vec<crate::live::DestStatus>, String> {
        Recorder::live_stop(self)
    }
    fn live_status(&self) -> Vec<crate::live::DestStatus> {
        Recorder::live_status(self)
    }
}

/// What the compositor lists to record.
pub type SourceList = Arc<dyn Fn() -> Result<cast_capture::Sources, String> + Send + Sync>;

/// How the daemon starts a recording (the real one by default; tests plug a slow or failing one in).
pub type Starter = Arc<dyn Fn(RecordOptions, FailNotify) -> Result<Box<dyn Running>, StartError> + Send + Sync>;

/// The one recording's state. Starting is a state of its own so the slow part runs without the lock: `record.status`
/// and `record.stop` answer while a start is under way.
#[derive(Default)]
enum Slot {
    #[default]
    Idle,
    Starting {
        id: u64,
        cancel: Arc<AtomicBool>,
        /// A failure that came before the recording was published.
        failed: Option<String>,
    },
    Running {
        id: u64,
        rec: Box<dyn Running>,
        /// The `recording_failed` event went out already.
        notified: bool,
    },
    /// A recording that failed is being finished (what it recorded closed and kept): it still holds the place, its
    /// status says why, a stop waits for it and a new recording waits until it is done.
    Finishing { id: u64, error: String },
    /// A recording being stopped (`record.stop`: the capture halts, the file is finished): it still holds the place,
    /// so the daemon's end waits for it and a new recording waits until it is done.
    Stopping { id: u64 },
}

/// A call counted while it is handled and answered.
struct Answering<'a>(&'a std::sync::atomic::AtomicUsize);

impl<'a> Answering<'a> {
    fn new(n: &'a std::sync::atomic::AtomicUsize) -> Answering<'a> {
        n.fetch_add(1, Ordering::AcqRel);
        Answering(n)
    }
}

impl Drop for Answering<'_> {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::AcqRel);
    }
}

/// How long the daemon's end waits for the answers being written.
const ANSWERS_WAIT: Duration = Duration::from_secs(2);

/// Gives the place back when the stop or the finish of recording `id` ends, however it ends (a panic in it too): the
/// place never stays taken, and who waits on it is woken.
struct BackToIdle<'a> {
    core: &'a Core,
    id: u64,
}

impl Drop for BackToIdle<'_> {
    fn drop(&mut self) {
        {
            let mut slot = lock(&self.core.slot);
            if matches!(&*slot, Slot::Stopping { id: i } | Slot::Finishing { id: i, .. } if *i == self.id) {
                *slot = Slot::Idle;
            }
        }
        self.core.changed.notify_all();
    }
}

/// What the recording's own threads and the trusted channels share (a recording that fails reaches the person from
/// its writer thread, so this lives behind an `Arc`).
struct Core {
    slot: Mutex<Slot>,
    /// When the person's app last asked about the live (it does every second while it shows one).
    live_seen: Mutex<Option<Instant>>,
    /// How often the live's watcher looks, and how long the person's app may go without asking about the live.
    live_watch: (Duration, Duration),
    /// Why the last live was ended here (not by the person), to tell them: the live's status says it.
    live_ended: Mutex<Option<String>>,
    /// The live was started by the person's app (it shows it, and asks about it): only such a live ends when the app
    /// stops asking or goes away; one a script started (under Allow) is the script's.
    live_by_app: AtomicBool,
    /// A watcher of the live is running.
    watching: AtomicBool,
    /// What a test runs as the watcher is ending (the moment a live.start could slip in).
    #[cfg(test)]
    watch_exit: Mutex<Option<Box<dyn Fn() + Send>>>,
    handler: Mutex<Option<HandlerSlot>>,
    /// The connection of a handler dropped because it could not take an event (its socket broken, or not read): the
    /// person's app as good as gone. Its closing, or its silence, ends the live it started as if it were still the
    /// handler; a new handler clears it.
    lost_handler: Mutex<Option<u64>>,
    hook: Option<Hook>,
    ttl: Duration,
    next_id: AtomicU64,
    /// The daemon is exiting: no new recording starts.
    shutting_down: AtomicBool,
    /// Signalled when a start ends (a shutdown waits on it).
    changed: std::sync::Condvar,
    /// The final word of the last recording that failed (where what it recorded was kept), for a stop that waited.
    last_failed: Mutex<Option<(u64, String)>>,
    /// What the last recording stopped here covered (its file, who it is, its last stretch without a pause and its media
    /// time at the end): `record.status` says it after the stop, so what was said up to the stop is placed in it.
    last_recording: Mutex<Option<Value>>,
    /// Calls being handled or answered right now (the daemon's end waits for their answers to go out).
    answering: std::sync::atomic::AtomicUsize,
}

impl Default for Core {
    fn default() -> Self {
        Core {
            slot: Mutex::new(Slot::Idle),
            handler: Mutex::new(None),
            lost_handler: Mutex::new(None),
            hook: None,
            ttl: CONSENT_TTL,
            next_id: AtomicU64::new(0),
            shutting_down: AtomicBool::new(false),
            live_seen: Mutex::new(None),
            live_watch: (LIVE_WATCH_EVERY, LIVE_UNSEEN),
            live_ended: Mutex::new(None),
            live_by_app: AtomicBool::new(false),
            watching: AtomicBool::new(false),
            #[cfg(test)]
            watch_exit: Mutex::new(None),
            changed: std::sync::Condvar::new(),
            last_failed: Mutex::new(None),
            last_recording: Mutex::new(None),
            answering: std::sync::atomic::AtomicUsize::new(0),
        }
    }
}

impl Core {
    /// Tells the trusted channels: the registered UI first (every event), the hook (the terminal) for everything
    /// except an approval code a UI took.
    fn emit(&self, e: Event) {
        let delivered = self.push_to_handler(&e);
        if delivered && matches!(e, Event::ConsentRequested { .. } | Event::ConsentSuperseded { .. }) {
            return;
        }
        if let Some(h) = &self.hook {
            h(&e);
        }
    }

    /// Sends an event to the consent handler; a handler that cannot take it is dropped (the terminal takes over).
    fn push_to_handler(&self, e: &Event) -> bool {
        let mut slot = lock(&self.handler);
        let Some(h) = slot.as_ref() else { return false };
        let note = json!({"jsonrpc": "2.0", "method": "event", "params": event_json(e, self.ttl)});
        let sent = send_line(&mut *lock(&h.out), &note).is_ok();
        if !sent {
            *lock(&self.lost_handler) = Some(h.conn);
            *slot = None;
        }
        sent
    }

    /// Watches a live while the person's app is registered: when the app stops asking about it (it froze with its
    /// connection still open), nothing shows the live any more, and it ends. One watcher at a time; it ends with the
    /// live.
    fn watch_live(self: &Arc<Self>) {
        if self.watching.swap(true, Ordering::AcqRel) {
            return;
        }
        let me = self.clone();
        let (every, unseen_after) = self.live_watch;
        let spawned = std::thread::Builder::new().name("cast-live-watch".into()).spawn(move || loop {
            std::thread::sleep(every);
            let slot = lock(&me.slot);
            let (done, ended) = match &*slot {
                Slot::Running { rec, .. } if rec.live_status().iter().any(|d| d.state != "stopped") => {
                    let unseen = lock(&me.live_seen).is_none_or(|t| t.elapsed() > unseen_after);
                    // only a live the person's app started is expected to be asked about (without the app, or for a
                    // live a script started under Allow, nothing asks)
                    let app_was_there = lock(&me.handler).is_some() || lock(&me.lost_handler).is_some();
                    if unseen && app_was_there && me.live_by_app.load(Ordering::Acquire) {
                        let _ = rec.live_stop();
                        let why = trf(
                            "The live ended: Kalango Cast stopped showing it (it did not ask about it for {s} s; it may have frozen)",
                            &[("s", unseen_after.as_secs().to_string())],
                        );
                        *lock(&me.live_ended) = Some(why.clone());
                        (true, Some(why))
                    } else {
                        (false, None)
                    }
                }
                _ => (true, None),
            };
            if done {
                #[cfg(test)]
                if let Some(f) = lock(&me.watch_exit).as_ref() {
                    f();
                }
                // off while the slot is still held: a live.start (which holds it to start the live) either comes
                // before (and this watcher, still on, sees its live at the next look) or after (and starts another)
                me.watching.store(false, Ordering::Release);
                drop(slot);
                if let Some(why) = ended {
                    me.emit(Event::LiveEnded { why });
                }
                return;
            }
        });
        if spawned.is_err() {
            self.watching.store(false, Ordering::Release);
        }
    }

    /// Recording `id` failed for good (its writer thread says so): it is finished now (its capture stopped, what it
    /// recorded closed and kept), and the person is told why and where what was recorded is (a replacement that could
    /// not take the old one's place keeps it under a name of its own: never just the old file's name).
    fn recording_failed(self: &Arc<Self>, id: u64, error: String) {
        let rec = {
            let mut slot = lock(&self.slot);
            match &mut *slot {
                Slot::Starting { id: i, failed, .. } if *i == id => {
                    failed.get_or_insert(error.clone());
                    return;
                }
                Slot::Running { id: i, notified, .. } if *i == id && !*notified => {
                    match std::mem::replace(&mut *slot, Slot::Finishing { id, error: error.clone() }) {
                        Slot::Running { rec, .. } => rec,
                        _ => return,
                    }
                }
                _ => return,
            }
        };
        // off the writer thread and with no lock held: stopping waits for threads, the compositor and the disk, and
        // `record.status` must keep answering meanwhile (it says the recording is being finished, and why)
        let me = self.clone();
        let path = rec.status().path;
        let (path2, first) = (path.clone(), error.clone());
        let spawned = std::thread::Builder::new().name("cast-failed".into()).spawn(move || {
            let back = BackToIdle { core: &me, id };
            // a panic while finishing is the recording's failure, never a place taken for good
            let error = match std::panic::catch_unwind(std::panic::AssertUnwindSafe(move || rec.stop())) {
                Ok(Err(e)) if !e.is_empty() => e,
                _ => error,
            };
            *lock(&me.last_failed) = Some((id, error.clone()));
            me.emit(Event::RecordingFailed { path, error });
            drop(back);
        });
        if spawned.is_err() {
            // no thread to finish it on: the place is given back all the same and the person told (what it recorded is
            // where the recovery finds it)
            *lock(&self.last_failed) = Some((id, first.clone()));
            drop(BackToIdle { core: self, id });
            self.emit(Event::RecordingFailed { path: path2, error: first });
        }
    }
}

/// The daemon's state: at most one recording.
/// Destinations of one live, at most.
const MAX_DESTINATIONS: usize = 8;

#[derive(Default)]
pub struct Daemon {
    core: Arc<Core>,
    starter: Option<Starter>,
    /// Test seam: a wait between handling a call and writing its answer (a slow write).
    #[cfg(test)]
    answer_delay: Duration,
    /// Where the list of sources comes from (the compositor by default; tests plug a fixed list in).
    sources: Option<SourceList>,
    pending: Mutex<Option<Pending>>,
    pub dbus_address: Option<String>,
    pub consent: Consent,
    limits: Limits,
    active: AtomicUsize,
    next_conn: AtomicU64,
    /// The secret the app that spawned us passed over a pipe; a handler must present it.
    handler_secret: Option<String>,
}

impl Daemon {
    /// A daemon that talks to the session bus at `dbus_address` (the default bus when `None`), asking for consent.
    pub fn with_bus(dbus_address: Option<String>) -> Self {
        Self { dbus_address, ..Default::default() }
    }

    pub fn with_consent(mut self, consent: Consent) -> Self {
        self.consent = consent;
        self
    }

    /// How often the live's watcher looks, and how long the person's app may go without asking about the live before it
    /// ends (2 s and 15 s unless changed).
    pub fn with_live_watch(mut self, every: Duration, unseen: Duration) -> Self {
        if let Some(core) = Arc::get_mut(&mut self.core) {
            core.live_watch = (every, unseen);
        }
        self
    }

    pub fn with_hook(mut self, hook: Hook) -> Self {
        if let Some(core) = Arc::get_mut(&mut self.core) {
            core.hook = Some(hook);
        }
        self
    }

    /// Replaces where the sources come from (tests).
    pub fn with_sources(mut self, sources: SourceList) -> Self {
        self.sources = Some(sources);
        self
    }

    /// Replaces how recordings are started (tests; the default starts a real [`Recorder`]).
    pub fn with_starter(mut self, starter: Starter) -> Self {
        self.starter = Some(starter);
        self
    }

    /// The secret a consent handler must present to register (the app that spawned this daemon holds the other copy).
    pub fn with_handler_secret(mut self, secret: String) -> Self {
        self.handler_secret = Some(secret);
        self
    }

    pub fn with_limits(mut self, limits: Limits) -> Self {
        self.limits = limits;
        if let Some(core) = Arc::get_mut(&mut self.core) {
            core.ttl = limits.ttl;
        }
        self
    }

    fn emit(&self, e: Event) {
        self.core.emit(e);
    }

    fn push_to_handler(&self, e: &Event) -> bool {
        self.core.push_to_handler(e)
    }

    /// Whether `ctx` may resume a paused recording (capture again). Where the person approves recordings (`Ask`), only
    /// the registered handler's connection, and never without one: no handler (a daemon started by hand, the handler's
    /// connection gone) means no program can resume, not that every program can. With `Allow` the person chose that
    /// any client of theirs may record, so any may resume.
    fn may_resume(&self, ctx: Option<&ConnCtx>) -> Result<(), RpcError> {
        if self.consent == Consent::Allow {
            return Ok(());
        }
        let slot = lock(&self.core.handler);
        match (slot.as_ref(), ctx) {
            (Some(h), Some(c)) if h.conn == c.id => Ok(()),
            _ => Err((NOT_HANDLER, tr("Only Kalango Cast, open, can resume a paused recording (the person decides)").to_string())),
        }
    }

    /// Whether `ctx` comes from the app the person uses: the registered handler's connection, or another connection of
    /// the very same process (the app asks its questions each on a connection of its own; its pid and start time are
    /// the kernel's word, never the caller's).
    fn is_the_persons_app(&self, ctx: Option<&ConnCtx>) -> bool {
        match (lock(&self.core.handler).as_ref(), ctx) {
            (Some(h), Some(c)) => h.conn == c.id || (h.process.is_some() && h.process == c.process),
            _ => false,
        }
    }

    /// Whether `ctx` may approve or deny: with a handler registered, only its connection; otherwise anyone who
    /// holds the code (the terminal flow).
    fn may_decide(&self, ctx: Option<&ConnCtx>) -> Result<(), RpcError> {
        let slot = lock(&self.core.handler);
        match (slot.as_ref(), ctx) {
            (None, _) => Ok(()),
            (Some(h), Some(c)) if h.conn == c.id => Ok(()),
            _ => Err((NOT_HANDLER, tr("Only the registered consent handler may decide").to_string())),
        }
    }

    /// Who may be the consent handler: only a connection that presents the secret the app that spawned this daemon
    /// gave it (constant-time compare). A daemon without a secret has no handler. A failure says nothing about why.
    fn authenticate(&self, params: &Value) -> Result<(), RpcError> {
        let refused = || (NOT_HANDLER, tr("The consent handler could not be authenticated").to_string());
        let secret = self.handler_secret.as_ref().ok_or_else(refused)?;
        let presented = params.get("secret").and_then(|v| v.as_str()).unwrap_or("");
        if ct_eq(presented.as_bytes(), secret.as_bytes()) {
            Ok(())
        } else {
            Err(refused())
        }
    }

    fn register_handler(&self, ctx: Option<&ConnCtx>, params: &Value) -> Result<Value, RpcError> {
        let ctx = ctx.ok_or((NOT_HANDLER, tr("A handler must be a socket connection").to_string()))?;
        if !peer_allowed(ctx.uid, my_uid()) {
            return Err((NOT_HANDLER, tr("Only the daemon's own user may handle consent").to_string()));
        }
        // before anything is handed over or the terminal is silenced
        self.authenticate(params)?;
        {
            let mut slot = lock(&self.core.handler);
            if let Some(h) = slot.as_ref() {
                if h.conn != ctx.id {
                    return Err((NOT_HANDLER, tr("A consent handler is already registered").to_string()));
                }
            }
            let _ = lock(&ctx.out).set_write_timeout(Some(PUSH_TIMEOUT));
            *slot = Some(HandlerSlot { conn: ctx.id, process: ctx.process, out: ctx.out.clone() });
            *lock(&self.core.lost_handler) = None;
        }
        // a request that was held before the UI registered is handed over now (the terminal's notice stands too)
        let waiting = Some(lock(&self.pending)).and_then(|p| {
            p.as_ref().filter(|p| !p.approved && p.created.elapsed() <= self.limits.ttl).map(|p| Event::ConsentRequested {
                what: p.what.clone(),
                token: p.token.clone(),
                request_id: p.id.clone(),
            })
        });
        if let Some(e) = waiting {
            self.push_to_handler(&e);
        }
        Ok(json!({"registered": true}))
    }

    /// The connection ended: it stops being the handler.
    fn connection_closed(&self, id: u64) {
        let was_handler = {
            let mut slot = lock(&self.core.handler);
            let was = slot.as_ref().is_some_and(|h| h.conn == id);
            if was {
                *slot = None;
            }
            // (or the handler dropped earlier for an event it could not take: its connection closing now is the same)
            let mut lost = lock(&self.core.lost_handler);
            let was_lost = *lost == Some(id);
            if was_lost {
                *lost = None;
            }
            was || was_lost
        };
        if was_handler && self.core.live_by_app.load(Ordering::Acquire) {
            // the app the person uses is gone (closed, crashed, killed): nothing shows the live it started any more, so
            // it ends now (the recording goes on, and the app finds it when it opens again; sending the screen out does
            // not); a live a script started is the script's
            let ended = match &*lock(&self.core.slot) {
                Slot::Running { rec, .. } => {
                    let was_on = rec.live_status().iter().any(|d| d.state != "stopped");
                    let _ = rec.live_stop();
                    was_on.then(|| {
                        let why = tr("The live ended: Kalango Cast closed, so nothing showed it any more").to_string();
                        *lock(&self.core.live_ended) = Some(why.clone());
                        why
                    })
                }
                _ => None,
            };
            if let Some(why) = ended {
                self.core.emit(Event::LiveEnded { why });
            }
        }
    }
}

/// How often the live's watcher looks ([`Daemon::with_live_watch`] changes it).
const LIVE_WATCH_EVERY: Duration = Duration::from_secs(2);
/// How long the person's app may go without asking about the live.
const LIVE_UNSEEN: Duration = Duration::from_secs(15);

/// The error code of a consent decision or registration by a connection that may not make it.
pub const NOT_HANDLER: i64 = -32003;

fn event_json(e: &Event, ttl: Duration) -> Value {
    match e {
        Event::ConsentRequested { what, token, request_id } => {
            json!({"type": "consent_requested", "request_id": request_id, "what": what, "token": token, "ttl_s": ttl.as_secs()})
        }
        Event::ConsentSuperseded { request_id } => json!({"type": "consent_superseded", "request_id": request_id}),
        Event::RecordingStarted { path } => json!({"type": "recording_started", "path": path}),
        Event::RecordingStopped { path } => json!({"type": "recording_stopped", "path": path}),
        Event::RecordingFailed { path, error } => json!({"type": "recording_failed", "path": path, "error": error}),
        Event::LiveEnded { why } => json!({"type": "live_ended", "why": why}),
    }
}

type RpcError = (i64, String);

/// Writes one JSON-RPC message and its newline in a single write: formatted straight onto a socket it would be one tiny
/// write per token, hundreds of them, each counted in the socket's buffer at far more than its size (a reader that is
/// slow for a moment blocks the writer with half a message on the wire).
fn send_line(out: &mut impl Write, v: &Value) -> std::io::Result<()> {
    let mut line = v.to_string();
    line.push('\n');
    out.write_all(line.as_bytes())
}

fn error(id: &Value, code: i64, message: impl Into<String>) -> Value {
    json!({"jsonrpc": "2.0", "id": id, "error": {"code": code, "message": message.into()}})
}

fn audio_choice(v: Option<&Value>) -> Option<AudioChoice> {
    match v {
        None => Some(AudioChoice::Default),
        Some(Value::Bool(true)) => Some(AudioChoice::Default),
        Some(Value::Bool(false)) | Some(Value::Null) => Some(AudioChoice::Off),
        Some(Value::String(s)) => Some(AudioChoice::Named(s.clone())),
        _ => None,
    }
}

#[cfg(test)]
use cast_core::text::is_unsafe_char;

/// Rejects a client-supplied string that holds such characters.
fn plain(what: &str, s: &str) -> Result<(), RpcError> {
    plain_max(what, s, MAX_NAME_CHARS)
}

/// The longest name a request may carry (a monitor, a sound device): longer is refused, not cut.
const MAX_NAME_CHARS: usize = 256;
/// The longest path (Linux's PATH_MAX).
const MAX_PATH_CHARS: usize = 4096;
/// How much of any one field the approval text shows; the rest is counted, not shown.
const SHOW_CHARS: usize = 200;

fn plain_max(what: &str, s: &str, max: usize) -> Result<(), RpcError> {
    if s.chars().nth(max).is_some() {
        return Err((-32602, format!("{what}: {}", trf("longer than {n} characters", &[("n", max.to_string())]))));
    }
    if cast_core::text::has_unsafe(s) {
        return Err((-32602, format!("{what}: {}", tr("control or invisible characters are not allowed"))));
    }
    Ok(())
}

/// Validates `record.start`'s parameters into options.
pub fn parse_start(params: &Value) -> Result<RecordOptions, RpcError> {
    let bad = |m: String| (-32602, m);
    let source: Source = serde_json::from_value(params.get("source").cloned().unwrap_or(Value::Null)).map_err(|e| bad(format!("source: {e}")))?;
    let path_text = params.get("path").and_then(|p| p.as_str()).ok_or_else(|| bad("path".into()))?;
    plain_max("path", path_text, MAX_PATH_CHARS)?;
    if let Source::Monitor { connector } | Source::Area { connector, .. } = &source {
        plain("source", connector)?;
    }
    // one form of the path, used both for the recording and in the text the person approves (no `./`, no `//`)
    let path: PathBuf = Path::new(path_text).components().collect();
    if !path.is_absolute() {
        return Err(bad(tr("The path must be absolute").into()));
    }
    if path.components().any(|c| c == Component::ParentDir) {
        return Err(bad(tr("The path must not contain ..").into()));
    }
    if !path.extension().is_some_and(|e| e.eq_ignore_ascii_case("mp4")) {
        return Err(bad(tr("The path must end in .mp4").into()));
    }
    let mut o = RecordOptions::new(source, path);
    // a field of the wrong type is an error, never silently the default: what the person approves is what runs
    let typed = |name: &str, want: &str| bad(format!("{name}: {want}"));
    if let Some(v) = params.get("overwrite").filter(|v| !v.is_null()) {
        o.overwrite = v.as_bool().ok_or_else(|| typed("overwrite", "true or false"))?;
    }
    if let Some(v) = params.get("iso_audio").filter(|v| !v.is_null()) {
        o.iso_audio = v.as_bool().ok_or_else(|| typed("iso_audio", "true or false"))?;
    }
    if let Some(v) = params.get("replay_s").filter(|v| !v.is_null()) {
        let n = v.as_u64().filter(|n| *n <= u64::from(crate::recorder::MAX_REPLAY_S)).ok_or_else(|| typed("replay_s", "0 to 600"))?;
        o.replay_s = n as u32;
    }
    if let Some(v) = params.get("cursor").filter(|v| !v.is_null()) {
        o.cursor = v.as_bool().ok_or_else(|| typed("cursor", "true or false"))?;
    }
    if let Some(v) = params.get("encoder").filter(|v| !v.is_null()) {
        let e = v.as_str().ok_or_else(|| typed("encoder", "a name"))?;
        o.encoder = Some(cast_core::EncoderKind::parse(e).ok_or_else(|| bad(format!("encoder: {e}")))?);
    }
    if let Some(c) = params.get("codec") {
        o.codec = serde_json::from_value(c.clone()).map_err(|e| bad(format!("codec: {e}")))?;
    }
    if let Some(v) = params.get("fps").filter(|v| !v.is_null()) {
        o.fps = v.as_u64().ok_or_else(|| typed("fps", "a whole number"))?.min(u32::MAX as u64) as u32;
    }
    if let Some(v) = params.get("bitrate_kbps").filter(|v| !v.is_null()) {
        o.bitrate_kbps = v.as_u64().ok_or_else(|| typed("bitrate_kbps", "a whole number"))?.min(u32::MAX as u64) as u32;
    }
    o.normalize();
    o.desktop_audio = Some(audio_choice(params.get("desktop_audio")).ok_or_else(|| bad("desktop_audio".into()))?);
    o.mic = Some(audio_choice(params.get("mic")).ok_or_else(|| bad("mic".into()))?);
    for (what, c) in [("desktop_audio", &o.desktop_audio), ("mic", &o.mic)] {
        if let Some(AudioChoice::Named(n)) = c {
            plain(what, n)?;
        }
    }
    Ok(o)
}

/// A random one-time code from the kernel (128 bits, hex).
fn new_token() -> Result<String, RpcError> {
    let mut b = [0u8; 16];
    std::fs::File::open("/dev/urandom").and_then(|mut f| f.read_exact(&mut b)).map_err(|e| (-32000, e.to_string()))?;
    Ok(b.iter().map(|x| format!("{x:02x}")).collect())
}

/// What an approval is for: every field of the parsed request, so a different request needs its own approval.
fn fingerprint(o: &RecordOptions) -> String {
    format!("{o:?}")
}

/// Whether the window titles go to this caller: a daemon that allows everything, or a caller with the daemon's secret.
fn titles_visible(consent: Consent, has_secret: bool) -> bool {
    consent == Consent::Allow || has_secret
}

/// Takes what the windows say about their contents out of the list (their ids and the monitors stay).
fn redact_titles(s: &mut cast_capture::Sources) {
    for w in &mut s.windows {
        w.title.clear();
        w.app_id.clear();
    }
}

/// Text a client or the compositor chose, for the person to read: in quotes, backslash and quote escaped, and every
/// control or invisible character shown as `\u{..}` (so nothing in it can fake a line or hide text).
fn quote(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 2);
    out.push('"');
    for (c, bad) in cast_core::text::marked(s) {
        match c {
            '\\' => out.push_str("\\\\"),
            '"' => out.push_str("\\\""),
            c if bad => out.push_str(&format!("\\u{{{:x}}}", c as u32)),
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

/// [`quote`] for the approval text: at most [`SHOW_CHARS`] characters of it, then how long it really is, so a huge
/// value cannot push the rest of the text off the screen.
fn quote_short(s: &str) -> String {
    let total = s.chars().count();
    if total <= SHOW_CHARS {
        return quote(s);
    }
    let head: String = s.chars().take(SHOW_CHARS).collect();
    let q = quote(&head);
    format!("{}…\" {}", &q[..q.len() - 1], trf("({n} characters in all)", &[("n", total.to_string())]))
}

fn audio_text(c: &Option<AudioChoice>) -> String {
    match c {
        None | Some(AudioChoice::Off) => tr("off").into(),
        Some(AudioChoice::Default) => tr("default device").into(),
        Some(AudioChoice::Named(n)) => quote_short(n),
    }
}

/// What the person is asked to approve, in words, built from the parsed request (what is shown is what runs).
#[cfg(test)]
fn describe(o: &RecordOptions) -> String {
    describe_with(o, None)
}

/// [`describe`], naming the window (its app and title, as the compositor says) when they are known.
fn describe_with(o: &RecordOptions, window: Option<(&str, &str)>) -> String {
    let exists = std::fs::symlink_metadata(&o.path).is_ok();
    let mode = match (o.overwrite, exists) {
        (true, true) => tr("REPLACES an existing recording"),
        (true, false) => tr("new file (overwrite allowed, nothing there now)"),
        (false, true) => tr("refused: the file already exists"),
        (false, false) => tr("new file"),
    };
    let source = match &o.source {
        Source::Monitor { connector } => trf("monitor {name}", &[("name", quote_short(connector))]),
        Source::Window { id } => match window {
            Some((app, title)) => {
                trf("window {id} ({app}: {title})", &[("id", id.to_string()), ("app", quote_short(app)), ("title", quote_short(title))])
            }
            None => trf("window {id}", &[("id", id.to_string())]),
        },
        Source::Area { connector, x, y, width, height } => trf(
            "area {width}×{height} at {x},{y} of monitor {name}",
            &[
                ("width", width.to_string()),
                ("height", height.to_string()),
                ("x", x.to_string()),
                ("y", y.to_string()),
                ("name", quote_short(connector)),
            ],
        ),
    };
    let codec = match o.codec {
        cast_core::VideoCodec::H264 => "H.264",
        cast_core::VideoCodec::Hevc => "HEVC",
    };
    let bitrate = if o.bitrate_kbps == 0 { tr("automatic").to_string() } else { trf("{n} kbit/s", &[("n", o.bitrate_kbps.to_string())]) };
    let video = trf(
        "{codec}, {fps} fps, bitrate {bitrate}, encoder {encoder}, cursor {cursor}",
        &[
            ("codec", codec.to_string()),
            ("fps", o.fps.to_string()),
            ("bitrate", bitrate),
            ("encoder", o.encoder.map_or_else(|| tr("automatic").to_string(), |e| e.name().to_string())),
            ("cursor", if o.cursor { tr("shown") } else { tr("hidden") }.to_string()),
        ],
    );
    // the folder and the file decide the approval: always whole (escaped; the path itself is capped at 4096 characters)
    let folder = quote(&o.path.parent().unwrap_or(Path::new("/")).to_string_lossy());
    let file = quote(&o.path.file_name().unwrap_or_default().to_string_lossy());
    let mut facts = vec![
        // what decides the approval comes first (the mode and the file), then the free text that is cut to fit
        (tr("Mode"), mode.to_string()),
        (tr("File"), file),
        (tr("Folder"), folder),
        (tr("Source"), source),
        (tr("Desktop sound"), audio_text(&o.desktop_audio)),
        (tr("Microphone"), audio_text(&o.mic)),
        (tr("Video"), video),
    ];
    if o.iso_audio {
        // each sound also in a file of its own: said, since it is more files with the person's sound
        facts.push((
            tr("ISO sound files"),
            if o.overwrite {
                tr("one per sound, next to the file (replacing the ones of the same name)")
            } else {
                tr("one per sound, next to the file")
            }
            .to_string(),
        ));
    }
    if o.replay_s > 0 {
        // the last seconds kept in memory: said, since they can become a clip without another approval
        facts.push((
            tr("Replay buffer"),
            trf("the last {n} s in memory (not on disk), saved as a clip only when asked", &[("n", o.replay_s.to_string())]),
        ));
    }
    facts.iter().map(|(label, value)| format!("{label}: {value}")).collect::<Vec<_>>().join("\n")
}

impl Daemon {
    /// Answers one JSON-RPC request (a notification without id gets no answer).
    pub fn handle(&self, line: &str) -> Option<Value> {
        self.handle_from(None, line)
    }

    /// Like [`Daemon::handle`], for a request that came on a connection (`None`: no connection, as in tests).
    pub fn handle_from(&self, ctx: Option<&ConnCtx>, line: &str) -> Option<Value> {
        let req: Value = match serde_json::from_str(line) {
            Ok(v) => v,
            Err(e) => return Some(error(&Value::Null, -32700, format!("{}: {e}", tr("Invalid JSON")))),
        };
        let id = req.get("id").cloned();
        let method = req.get("method").and_then(|m| m.as_str()).unwrap_or("");
        let params = req.get("params").cloned().unwrap_or(json!({}));
        let result = self.call(ctx, method, &params);
        let id = id?;
        Some(match result {
            Ok(v) => json!({"jsonrpc": "2.0", "id": id, "result": v}),
            Err((CONSENT_REQUIRED, msg)) if msg.contains(ID_MARK) => {
                let (message, request_id) = msg.split_once(ID_MARK).unwrap_or((&msg, ""));
                json!({"jsonrpc": "2.0", "id": id, "error": {"code": CONSENT_REQUIRED, "message": message, "data": {"request_id": request_id}}})
            }
            Err((code, msg)) => error(&id, code, msg),
        })
    }

    /// Holds a request until the person approves it, or lets it through when it was approved (once) or consent is
    /// not asked for.
    fn check_consent(&self, fingerprint: String, what: String) -> Result<Option<Approval>, RpcError> {
        if self.consent == Consent::Allow {
            return Ok(None);
        }
        let mut slot = lock(&self.pending);
        // events go out after the lock is released: the hook is somebody else's code (a terminal that may not take it)
        let mut events = Vec::new();
        if let Some(p) = slot.as_ref() {
            if p.created.elapsed() > self.limits.ttl {
                *slot = None;
            }
        }
        match slot.as_ref() {
            Some(p) if p.approved && p.fingerprint == fingerprint => {
                let used = Approval { created: p.created, restored: p.restored };
                *slot = None;
                return Ok(Some(used));
            }
            // asked already, still waiting: no new code, no new notice
            Some(p) if !p.approved && p.fingerprint == fingerprint => {}
            _ => {
                // a different request replaces the held one: never silently, the handler is told which one died
                if let Some(old) = slot.as_ref().filter(|p| !p.approved) {
                    events.push(Event::ConsentSuperseded { request_id: old.id.clone() });
                }
                let token = new_token()?;
                let id = new_token()?[..16].to_string();
                *slot = Some(Pending {
                    token: token.clone(),
                    id: id.clone(),
                    what: what.clone(),
                    fingerprint,
                    created: Instant::now(),
                    approved: false,
                    wrong: 0,
                    restored: false,
                });
                events.push(Event::ConsentRequested { what, token, request_id: id });
            }
        }
        // the id travels in the error's data (see `handle_from`)
        let id = slot.as_ref().map(|p| p.id.clone()).unwrap_or_default();
        drop(slot);
        for e in events {
            self.emit(e);
        }
        Err((CONSENT_REQUIRED, format!("consent_required{ID_MARK}{id}")))
    }

    /// The app and title of window `id`, as the compositor says (None when it cannot be asked: the person is then
    /// shown the id only).
    fn window_info(&self, id: u64) -> Option<(String, String)> {
        let cast = cast_capture::ScreenCast::connect(self.dbus_address.as_deref()).ok()?;
        let w = cast.sources().ok()?.windows.into_iter().find(|w| w.id == id)?;
        Some((w.app_id, w.title))
    }

    /// The list as this caller may see it.
    fn filter_sources(&self, params: &Value, mut s: cast_capture::Sources) -> cast_capture::Sources {
        if !titles_visible(self.consent, self.authenticate(params).is_ok()) {
            redact_titles(&mut s);
        }
        s
    }

    /// Gives back the approval `check_consent` used up, after a start that failed for the environment once the output
    /// file was open. At most once per approval, never past the first approval's own deadline (the clock is not reset),
    /// and never for a different request than the one approved.
    fn restore_approval(&self, fingerprint: String, what: String, used: Option<Approval>) {
        let Some(used) = used else { return };
        if used.restored || used.created.elapsed() > self.limits.ttl {
            return;
        }
        let (Ok(token), Ok(id)) = (new_token(), new_token()) else { return };
        {
            let mut slot = lock(&self.pending);
            if slot.is_none() {
                *slot = Some(Pending {
                    token,
                    id: id[..16].to_string(),
                    what,
                    fingerprint,
                    created: used.created,
                    approved: true,
                    wrong: 0,
                    restored: true,
                });
            }
        }
    }

    fn approve(&self, params: &Value) -> Result<Value, RpcError> {
        let token = params.get("token").and_then(|t| t.as_str()).ok_or((-32602, "token".to_string()))?;
        let invalid = || (-32002, tr("Invalid or expired approval code").to_string());
        let mut slot = lock(&self.pending);
        let p = slot.as_mut().ok_or_else(invalid)?;
        if p.created.elapsed() > self.limits.ttl {
            *slot = None;
            return Err(invalid());
        }
        if p.token != token {
            p.wrong += 1;
            if p.wrong >= MAX_WRONG_CODES {
                *slot = None;
            }
            return Err(invalid());
        }
        p.approved = true;
        Ok(json!({"approved": true}))
    }

    /// The person said no: the held request is dropped (a new `record.start` asks again, with a new code).
    fn deny(&self, params: &Value) -> Result<Value, RpcError> {
        let token = params.get("token").and_then(|t| t.as_str()).ok_or((-32602, "token".to_string()))?;
        let mut slot = lock(&self.pending);
        match slot.as_ref() {
            Some(p) if p.token == token && p.created.elapsed() <= self.limits.ttl => {
                *slot = None;
                Ok(json!({"denied": true}))
            }
            _ => Err((-32002, tr("Invalid or expired approval code").to_string())),
        }
    }

    fn call(&self, ctx: Option<&ConnCtx>, method: &str, params: &Value) -> Result<Value, RpcError> {
        let app = |e: String| (-32000, e);
        match method {
            "capabilities" => Ok(json!({
                "version": env!("CARGO_PKG_VERSION"),
                "encoders": cast_encode::probe(),
                "audio": {"codec": "opus", "sample_rate": 48000, "channels": 2},
                "container": "mp4 (fragmented)",
                "consent": match self.consent { Consent::Ask => "ask", Consent::Allow => "allow" },
                "consent_handler": self.core.handler.lock().map(|h| h.is_some()).unwrap_or(false),
            })),
            "sources.list" => {
                let s = match &self.sources {
                    Some(list) => list().map_err(app)?,
                    None => {
                        let cast = cast_capture::ScreenCast::connect(self.dbus_address.as_deref()).map_err(|e| app(e.0))?;
                        cast.sources().map_err(|e| app(e.0))?
                    }
                };
                // window titles say what the person is doing: only the app that spawned this daemon (it holds the secret),
                // or a daemon that was told to allow everything, hands them out
                let s = self.filter_sources(params, s);
                serde_json::to_value(s).map_err(|e| app(e.to_string()))
            }
            "consent.approve" => {
                self.may_decide(ctx)?;
                self.approve(params)
            }
            "consent.deny" => {
                self.may_decide(ctx)?;
                self.deny(params)
            }
            "consent.handler.register" => self.register_handler(ctx, params),
            "record.start" => {
                let mut o = parse_start(params)?;
                o.dbus_address = self.dbus_address.clone();
                let window = match &o.source {
                    Source::Window { id } => self.window_info(*id),
                    _ => None,
                };
                let (fp, what) = (fingerprint(&o), describe_with(&o, window.as_ref().map(|(a, t)| (a.as_str(), t.as_str()))));
                // a recording that failed is over: tell, then make room for a new one (stopped outside the lock)
                let failed = {
                    let mut slot = lock(&self.core.slot);
                    match std::mem::take(&mut *slot) {
                        Slot::Idle => None,
                        s @ Slot::Starting { .. } => {
                            *slot = s;
                            return Err(app(tr("A recording is already starting").into()));
                        }
                        s @ Slot::Finishing { .. } => {
                            *slot = s;
                            return Err(app(tr("The recording that failed is still being finished: try again in a moment").into()));
                        }
                        s @ Slot::Stopping { .. } => {
                            *slot = s;
                            return Err(app(tr("The last recording is still being stopped: try again in a moment").into()));
                        }
                        Slot::Running { id, rec, notified } => {
                            if rec.status().error.is_none() {
                                *slot = Slot::Running { id, rec, notified };
                                return Err(app(tr("A recording is already running").into()));
                            }
                            Some((rec, notified))
                        }
                    }
                };
                if let Some((rec, notified)) = failed {
                    let st = rec.status();
                    if !notified {
                        self.emit(Event::RecordingFailed { path: st.path, error: st.error.unwrap_or_default() });
                    }
                    let _ = rec.stop();
                }
                let used = self.check_consent(fp.clone(), what.clone())?;
                // the slow part (the compositor, the encoder, up to 10 s) runs with no lock held
                let (id, cancel) = {
                    let mut slot = lock(&self.core.slot);
                    // checked under the slot's lock, the same one `shutdown` takes: a start cannot slip in after it
                    if self.core.shutting_down.load(Ordering::Acquire) {
                        return Err(app(tr("The service is shutting down").into()));
                    }
                    if !matches!(*slot, Slot::Idle) {
                        drop(slot);
                        let _ = (fp, what, used);
                        return Err(app(tr("A recording is already starting").into()));
                    }
                    let id = self.core.next_id.fetch_add(1, Ordering::Relaxed) + 1;
                    let cancel = Arc::new(AtomicBool::new(false));
                    *slot = Slot::Starting { id, cancel: cancel.clone(), failed: None };
                    (id, cancel)
                };
                let notify: FailNotify = {
                    let core = self.core.clone();
                    Arc::new(move |e| core.recording_failed(id, e))
                };
                let path = o.path.display().to_string();
                // a panic in the start (an encoder, a driver) must not leave the state at Starting for good
                let started = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| match &self.starter {
                    Some(start) => start(o, notify),
                    None => Recorder::start_notify(o, notify).map(|r| Box::new(r) as Box<dyn Running>),
                }))
                .unwrap_or_else(|_| Err(StartError::environment(tr("The start failed unexpectedly"))));
                let mut slot = lock(&self.core.slot);
                let early_failure = match &mut *slot {
                    Slot::Starting { failed, .. } => failed.take(),
                    _ => None,
                };
                let cancelled = cancel.load(Ordering::Acquire);
                let out = match started {
                    Ok(rec) if cancelled => {
                        // the place stays taken while it is undone (the daemon's end waits for it)
                        *slot = Slot::Stopping { id };
                        drop(slot);
                        let back = BackToIdle { core: &self.core, id };
                        rec.cancel();
                        drop(back);
                        Err(app(tr("The start was cancelled").into()))
                    }
                    Ok(rec) => {
                        let status = rec.status();
                        rec.published();
                        *slot = Slot::Running { id, rec, notified: false };
                        drop(slot);
                        self.emit(Event::RecordingStarted { path });
                        if let Some(e) = early_failure {
                            self.core.recording_failed(id, e);
                        }
                        serde_json::to_value(status).map_err(|e| app(e.to_string()))
                    }
                    Err(e) => {
                        *slot = Slot::Idle;
                        drop(slot);
                        // the environment failed (the encoder, the compositor), not the request: the approval stands, so
                        // a retry does not ask the person again
                        if !cancelled && e.environment {
                            self.restore_approval(fp, what, used);
                        }
                        Err(app(e.message))
                    }
                };
                self.core.changed.notify_all();
                out
            }
            "record.mark" => {
                let label = match params.get("label") {
                    None | Some(Value::Null) => tr("Marker").to_string(),
                    Some(Value::String(l)) if !l.trim().is_empty() => {
                        plain_max("label", l, cast_core::markers::MAX_LABEL)?;
                        l.trim().to_string()
                    }
                    Some(_) => return Err((-32602, format!("label: {}", tr("expected text")))),
                };
                let at_s = match params.get("at_s") {
                    None | Some(Value::Null) => None,
                    Some(v) => {
                        Some(v.as_f64().filter(|t| t.is_finite() && *t >= 0.0).ok_or_else(|| (-32602, format!("at_s: {}", tr("expected seconds"))))?)
                    }
                };
                let slot = lock(&self.core.slot);
                match &*slot {
                    Slot::Running { rec, .. } => {
                        meant_for(params, &**rec)?;
                        let m = rec.mark(&label, at_s).map_err(app)?;
                        Ok(json!({"at_s": m.at_s, "label": m.label}))
                    }
                    _ => Err(app(tr("No recording is running").into())),
                }
            }
            "record.unmark" => {
                let at_s = params
                    .get("at_s")
                    .and_then(Value::as_f64)
                    .filter(|t| t.is_finite())
                    .ok_or_else(|| (-32602, format!("at_s: {}", tr("expected seconds"))))?;
                let label = params.get("label").and_then(Value::as_str).ok_or_else(|| (-32602, format!("label: {}", tr("expected text"))))?;
                let slot = lock(&self.core.slot);
                match &*slot {
                    Slot::Running { rec, .. } => {
                        meant_for(params, &**rec)?;
                        Ok(json!({"removed": rec.unmark(at_s, label).map_err(app)?}))
                    }
                    _ => Err(app(tr("No recording is running").into())),
                }
            }
            "record.replay" => {
                // the copy is taken under the lock; the clip is written after it (status and stop keep answering)
                let (config, samples, path) = {
                    let slot = lock(&self.core.slot);
                    match &*slot {
                        Slot::Running { rec, .. } => rec.replay_snapshot().map_err(app)?,
                        _ => return Err(app(tr("No recording is running").into())),
                    }
                };
                let summary =
                    crate::replay::write_clip(&path, &config, &samples).map_err(|e| app(format!("{}: {e}", tr("The clip could not be saved"))))?;
                Ok(json!({"path": path.display().to_string(), "duration_s": summary.duration_ns as f64 / 1e9, "bytes": summary.bytes}))
            }
            "live.start" => {
                // sending the screen off this computer is a decision like capturing again: only the app the person uses
                // (or, under Allow, any client of theirs)
                self.may_resume(ctx)?;
                let bad = || (-32602, tr("destinations: expected a list of {name, url, key}").to_string());
                let list = params.get("destinations").and_then(Value::as_array).ok_or_else(bad)?;
                if list.is_empty() || list.len() > MAX_DESTINATIONS {
                    return Err(bad());
                }
                let mut dests = Vec::new();
                for d in list {
                    let text = |k: &str| d.get(k).and_then(Value::as_str).map(str::to_string).ok_or_else(bad);
                    let (name, url, key) = (text("name")?, text("url")?, text("key")?);
                    plain_max("name", &name, 60)?;
                    plain_max("url", &url, 1024)?;
                    dests.push(crate::live::Destination { name, url, key });
                }
                let slot = lock(&self.core.slot);
                match &*slot {
                    Slot::Running { rec, .. } => {
                        rec.live_start(dests).map_err(app)?;
                        *lock(&self.core.live_seen) = Some(Instant::now());
                        *lock(&self.core.live_ended) = None;
                        self.core.live_by_app.store(self.is_the_persons_app(ctx), Ordering::Release);
                        self.core.watch_live();
                        Ok(json!({"live": rec.live_status()}))
                    }
                    _ => Err(app(tr("No recording is running").into())),
                }
            }
            "live.stop" => {
                let slot = lock(&self.core.slot);
                match &*slot {
                    Slot::Running { rec, .. } => Ok(json!({"live": rec.live_stop().map_err(app)?})),
                    _ => Err(app(tr("No recording is running").into())),
                }
            }
            "live.status" => {
                // the app the person uses asks every second while it shows a live: that it asks is that it is alive
                // (another program asking says nothing of whether the person still sees the live)
                if self.is_the_persons_app(ctx) {
                    *lock(&self.core.live_seen) = Some(Instant::now());
                }
                let ended = lock(&self.core.live_ended).clone();
                let slot = lock(&self.core.slot);
                match &*slot {
                    Slot::Running { rec, .. } => Ok(json!({"live": rec.live_status(), "ended": ended})),
                    _ => Ok(json!({"live": [], "ended": ended})),
                }
            }
            "record.pause" | "record.resume" => {
                // pausing only stops capturing; resuming captures again, so it is a decision like consent's: only
                // the registered handler (the app the person uses) may take it, never another program of the user
                if method == "record.resume" {
                    self.may_resume(ctx)?;
                }
                let slot = lock(&self.core.slot);
                match &*slot {
                    Slot::Running { rec, .. } => {
                        rec.set_paused(method == "record.pause").map_err(app)?;
                        Ok(json!({"paused": method == "record.pause"}))
                    }
                    _ => Err(app(tr("No recording is running").into())),
                }
            }
            "record.status" => {
                let slot = lock(&self.core.slot);
                let mut v = match &*slot {
                    Slot::Idle => json!({"recording": false}),
                    Slot::Starting { .. } => json!({"recording": false, "starting": true}),
                    Slot::Finishing { error, .. } => json!({"recording": false, "finishing": true, "error": error}),
                    Slot::Stopping { .. } => json!({"recording": false, "stopping": true}),
                    Slot::Running { rec, .. } => return serde_json::to_value(rec.status()).map_err(|e| app(e.to_string())),
                };
                if let Some(last) = lock(&self.core.last_recording).clone() {
                    v["last"] = last;
                }
                Ok(v)
            }
            "record.stop" => {
                let (id, rec, notified) = {
                    let mut slot = lock(&self.core.slot);
                    match std::mem::take(&mut *slot) {
                        Slot::Idle => return Err(app(tr("No recording is running").into())),
                        s @ Slot::Stopping { .. } => {
                            // already being stopped (by another call): this one waits for it too
                            *slot = s;
                            let _ = self.core.changed.wait_timeout_while(slot, FINISH_WAIT, |s| matches!(s, Slot::Stopping { .. }));
                            return Err(app(tr("The recording was already being stopped").into()));
                        }
                        s @ Slot::Starting { .. } => {
                            // the start in progress ends when it can (it cannot be interrupted midway); its result is stopped
                            if let Slot::Starting { cancel, .. } = &s {
                                cancel.store(true, Ordering::Release);
                            }
                            *slot = s;
                            return Ok(json!({"cancelled": true}));
                        }
                        s @ Slot::Finishing { .. } => {
                            // already being finished: the stop waits for it and says its final word (where what it
                            // recorded was kept)
                            let (fid, error) = if let Slot::Finishing { id, error } = &s { (*id, error.clone()) } else { (0, String::new()) };
                            *slot = s;
                            drop(self.core.changed.wait_timeout_while(slot, FINISH_WAIT, |s| matches!(s, Slot::Finishing { .. })));
                            let word = lock(&self.core.last_failed).as_ref().filter(|(i, _)| *i == fid).map(|(_, e)| e.clone());
                            return Err(app(word.unwrap_or(error)));
                        }
                        Slot::Running { id, rec, notified } => {
                            *slot = Slot::Stopping { id };
                            (id, rec, notified)
                        }
                    }
                };
                // the place stays taken until the file is finished (the daemon's end waits for it), then is given back
                let back = BackToIdle { core: &self.core, id };
                let before = rec.status();
                let path = before.path.clone();
                // what it covered: its last stretch until now (or until the pause it was in) and its media time then
                *lock(&self.core.last_recording) = Some(json!({
                    "path": before.path,
                    "origin_ns": before.origin_ns,
                    "since_ns": before.stretch_since_ns,
                    "until_ns": before.paused_since_ns.unwrap_or_else(cast_core::clock::monotonic_ns),
                    "media_s": before.duration_s,
                }));
                // (the place is given back when this ends: after the event went out)
                let _back = back;
                let stopped = rec.stop();
                let (summary, status) = match stopped {
                    Ok(x) => x,
                    Err(e) => {
                        if !notified {
                            self.emit(Event::RecordingFailed { path, error: e.clone() });
                        }
                        return Err(app(e));
                    }
                };
                self.emit(Event::RecordingStopped { path });
                Ok(json!({
                    "path": status.path,
                    "duration_s": summary.duration_ns as f64 / 1e9,
                    "video_frames": summary.video_frames,
                    "audio_packets": summary.audio_packets,
                    "fragments": summary.fragments,
                    "bytes": summary.bytes,
                    "status": status,
                }))
            }
            _ => Err((-32601, format!("{}: {method}", tr("Unknown method")))),
        }
    }

    /// Serves connections until the listener fails. Each connection gets a thread, up to the limit.
    pub fn serve(self: Arc<Self>, listener: UnixListener) {
        let me = my_uid();
        for conn in listener.incoming() {
            let Ok(mut conn) = conn else { continue };
            if !peer_allowed(peer_uid(&conn), me) {
                // another user (or unknown): closed without a word
                continue;
            }
            if self.active.fetch_add(1, Ordering::AcqRel) >= self.limits.connections {
                self.active.fetch_sub(1, Ordering::AcqRel);
                let _ = send_line(&mut conn, &error(&Value::Null, -32000, tr("Too many connections")));
                continue;
            }
            let d = self.clone();
            let cred = peer_cred(&conn);
            let spawned = std::thread::Builder::new().name("cast-rpc".into()).spawn(move || {
                // the connection's end is counted whatever happens in it (a panic must not leak the slot)
                let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| d.client(conn, cred)));
                d.active.fetch_sub(1, Ordering::AcqRel);
            });
            if spawned.is_err() {
                self.active.fetch_sub(1, Ordering::AcqRel);
            }
        }
    }

    fn client(&self, conn: UnixStream, cred: Option<(u32, u32)>) {
        let Ok(clone) = conn.try_clone() else { return };
        let out: SharedOut = Arc::new(Mutex::new(clone));
        let ctx = ConnCtx {
            id: self.next_conn.fetch_add(1, Ordering::Relaxed),
            uid: cred.map(|c| c.1),
            process: cred.and_then(|c| process_identity(c.0)),
            out: out.clone(),
        };
        // a panic while serving ends this connection only, and it stops being the handler
        let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| self.serve_connection(conn, &ctx)));
        self.connection_closed(ctx.id);
    }

    fn serve_connection(&self, conn: UnixStream, ctx: &ConnCtx) {
        let mut reader = BufReader::new(conn);
        let mut buf = Vec::new();
        loop {
            buf.clear();
            // at most one byte past the limit is read: a longer line is refused without being buffered
            match (&mut reader).take(self.limits.line as u64 + 1).read_until(b'\n', &mut buf) {
                Ok(0) | Err(_) => break,
                Ok(_) => {}
            }
            let ends = buf.last() == Some(&b'\n');
            if buf.len() - usize::from(ends) > self.limits.line {
                let _ = send_line(&mut *lock(&ctx.out), &error(&Value::Null, -32600, tr("Request too long")));
                break;
            }
            let line = String::from_utf8_lossy(&buf);
            if line.trim().is_empty() {
                continue;
            }
            // counted until its answer is written: the daemon's end waits for it (a stop's answer reaches its caller)
            let _answering = Answering::new(&self.core.answering);
            if let Some(reply) = self.handle_from(Some(ctx), &line) {
                #[cfg(test)]
                std::thread::sleep(self.answer_delay);
                let ok = send_line(&mut *lock(&ctx.out), &reply).is_ok();
                if !ok {
                    break;
                }
            }
        }
    }

    /// Stops a running recording (the daemon is exiting). A start in progress is cancelled and waited for (up to
    /// [`SHUTDOWN_WAIT`]), so the file it opened is closed, or removed when empty, before the process goes.
    pub fn shutdown(&self) {
        let rec = {
            let mut slot = lock(&self.core.slot);
            self.core.shutting_down.store(true, Ordering::Release);
            match std::mem::take(&mut *slot) {
                Slot::Running { rec, .. } => Some(rec),
                s @ Slot::Starting { .. } => {
                    if let Slot::Starting { cancel, .. } = &s {
                        cancel.store(true, Ordering::Release);
                    }
                    *slot = s;
                    let _ = self.core.changed.wait_timeout_while(slot, SHUTDOWN_WAIT, |s| {
                        matches!(s, Slot::Starting { .. } | Slot::Stopping { .. } | Slot::Finishing { .. })
                    });
                    None
                }
                s @ (Slot::Finishing { .. } | Slot::Stopping { .. }) => {
                    // a recording being stopped or finished: the process waits for it (its end, or its hidden copy, would
                    // be lost otherwise)
                    *slot = s;
                    let _ = self.core.changed.wait_timeout_while(slot, SHUTDOWN_WAIT, |s| {
                        matches!(s, Slot::Starting { .. } | Slot::Stopping { .. } | Slot::Finishing { .. })
                    });
                    None
                }
                Slot::Idle => None,
            }
        };
        if let Some(r) = rec {
            let _ = r.stop();
        }
        // the answers of the calls under way go out before the process does (a stop's caller hears how it ended)
        let end = Instant::now() + ANSWERS_WAIT;
        while self.core.answering.load(Ordering::Acquire) > 0 && Instant::now() < end {
            std::thread::sleep(Duration::from_millis(5));
        }
    }
}

/// A mark (or unmark) that names the recording it is meant for is refused when that recording is over: a chapter of one
/// recording never lands in the next one.
fn meant_for(params: &Value, rec: &dyn Running) -> Result<(), (i64, String)> {
    // the recording's start too, when given: a new recording at the same name is another one
    if let Some(o) = params.get("origin_ns").filter(|v| !v.is_null()) {
        if o.as_u64() != Some(rec.status().origin_ns) {
            return Err((-32000, tr("That recording is over: nothing was changed in this one").to_string()));
        }
    }
    match params.get("path") {
        None | Some(Value::Null) => Ok(()),
        Some(Value::String(p)) if *p == rec.status().path => Ok(()),
        Some(Value::String(_)) => Err((-32000, tr("That recording is over: nothing was changed in this one").to_string())),
        Some(_) => Err((-32602, format!("path: {}", tr("expected text")))),
    }
}

/// How long a stop or the daemon's end waits for a failed recording to be finished (closing a long file and keeping it
/// takes a few seconds at most).
pub const FINISH_WAIT: Duration = Duration::from_secs(30);

/// How long `shutdown` waits for a cancelled start to end.
pub const SHUTDOWN_WAIT: Duration = FINISH_WAIT;

/// A one-shot client: sends one request, returns the reply.
pub fn request(socket: &Path, method: &str, params: Value) -> std::io::Result<Value> {
    let mut s = UnixStream::connect(socket)?;
    send_line(&mut s, &json!({"jsonrpc": "2.0", "id": 1, "method": method, "params": params}))?;
    let mut line = String::new();
    BufReader::new(s).read_line(&mut line)?;
    serde_json::from_str(&line).map_err(std::io::Error::other)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scratch(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("kalango-cast-rpc-{}-{name}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn start_params(path: &Path) -> Value {
        json!({"source": {"kind": "monitor", "connector": "DP-1"}, "path": path})
    }

    fn start(d: &Daemon, params: &Value) -> Value {
        d.handle(&json!({"jsonrpc": "2.0", "id": 1, "method": "record.start", "params": params}).to_string()).unwrap()
    }

    fn approve(d: &Daemon, token: &str) -> Value {
        d.handle(&json!({"jsonrpc": "2.0", "id": 2, "method": "consent.approve", "params": {"token": token}}).to_string()).unwrap()
    }

    /// A daemon whose bus does not exist (a start that passes every check fails on the bus, which is not the
    /// consent error) and a log of the events its trusted channel receives.
    fn daemon(consent: Consent) -> (Daemon, Arc<Mutex<Vec<Event>>>) {
        let log = Arc::new(Mutex::new(Vec::new()));
        let l2 = log.clone();
        let d = Daemon::with_bus(Some("unix:path=/nonexistent/kalango-cast-test-bus".into()))
            .with_consent(consent)
            .with_handler_secret(SECRET.into())
            .with_hook(Box::new(move |e| l2.lock().unwrap().push(e.clone())));
        (d, log)
    }

    fn token_of(log: &Mutex<Vec<Event>>) -> String {
        match log.lock().unwrap().last() {
            Some(Event::ConsentRequested { token, .. }) => token.clone(),
            other => panic!("no consent request: {other:?}"),
        }
    }

    /// A recording that is not real: counts what is done to it.
    #[derive(Default)]
    struct Fake {
        path: String,
        error: Arc<Mutex<Option<String>>>,
        halted: Arc<AtomicUsize>,
        stopped: Arc<AtomicUsize>,
        halt_takes: Duration,
        marks: Arc<Mutex<Vec<String>>>,
        paused: Arc<AtomicBool>,
        /// What stop says when it fails (a failed recording's final word), and how long it takes.
        stop_error: Option<String>,
        stop_takes: Duration,
        stop_panics: bool,
        cancels: Arc<AtomicUsize>,
        published: Arc<AtomicUsize>,
        /// The destinations of the lives started (name, url; the key is kept apart to check it never shows).
        lives: Arc<Mutex<Vec<(String, String, String)>>>,
        /// The lives ended, and the chapters undone.
        live_stops: Arc<AtomicUsize>,
        live_on: Arc<AtomicBool>,
        unmarks: Arc<Mutex<Vec<(f64, String)>>>,
    }

    impl Running for Fake {
        fn status(&self) -> Status {
            Status { recording: true, path: self.path.clone(), error: self.error.lock().unwrap().clone(), ..Status::default() }
        }
        fn halt_handle(&self) -> Box<dyn FnOnce() + Send> {
            let (halted, takes) = (self.halted.clone(), self.halt_takes);
            Box::new(move || {
                std::thread::sleep(takes);
                halted.fetch_add(1, Ordering::SeqCst);
            })
        }
        fn published(&self) {
            self.published.fetch_add(1, Ordering::SeqCst);
        }
        fn cancel(self: Box<Self>) {
            std::thread::sleep(self.stop_takes);
            self.cancels.fetch_add(1, Ordering::SeqCst);
        }
        fn stop(self: Box<Self>) -> Result<(cast_mux::Summary, Status), String> {
            std::thread::sleep(self.stop_takes);
            self.stopped.fetch_add(1, Ordering::SeqCst);
            assert!(!self.stop_panics, "the stop panicked");
            if let Some(e) = &self.stop_error {
                return Err(e.clone());
            }
            Ok((cast_mux::Summary::default(), Status { path: self.path.clone(), ..Status::default() }))
        }
        fn set_paused(&self, paused: bool) -> Result<(), String> {
            let was = self.paused.swap(paused, Ordering::SeqCst);
            if was == paused {
                return Err(if paused { "already paused" } else { "not paused" }.into());
            }
            Ok(())
        }
        fn live_start(&self, dests: Vec<crate::live::Destination>) -> Result<(), String> {
            self.live_on.store(true, Ordering::SeqCst);
            self.lives.lock().unwrap().extend(dests.into_iter().map(|d| (d.name, d.url, d.key)));
            Ok(())
        }
        fn live_stop(&self) -> Result<Vec<crate::live::DestStatus>, String> {
            self.live_stops.fetch_add(1, Ordering::SeqCst);
            self.live_on.store(false, Ordering::SeqCst);
            Ok(Vec::new())
        }
        fn live_status(&self) -> Vec<crate::live::DestStatus> {
            if !self.live_on.load(Ordering::SeqCst) {
                return Vec::new();
            }
            vec![crate::live::DestStatus {
                name: "YouTube".into(),
                state: "live",
                error: None,
                sent_bytes: 0,
                kbps: 0,
                dropped: 0,
                reconnects: 0,
                live_s: 0.0,
                warning: None,
            }]
        }
        fn unmark(&self, at_s: f64, label: &str) -> Result<bool, String> {
            self.unmarks.lock().unwrap().push((at_s, label.to_string()));
            Ok(true)
        }
        fn mark(&self, label: &str, at_s: Option<f64>) -> Result<cast_core::markers::Marker, String> {
            if let Some(t) = at_s {
                self.marks.lock().unwrap().push(format!("{label}@{t}"));
                return Ok(cast_core::markers::Marker { at_s: t, label: label.to_string() });
            }
            let mut m = self.marks.lock().unwrap();
            m.push(label.to_string());
            Ok(cast_core::markers::Marker { at_s: m.len() as f64, label: label.to_string() })
        }
    }

    #[test]
    fn pause_and_resume_reach_the_running_recording() {
        let paused = Arc::new(AtomicBool::new(false));
        let fake = Fake { path: "/home/me/Videos/p.mp4".into(), paused: paused.clone(), ..Fake::default() };
        let (d, _log) = slow_daemon(Duration::ZERO, fake, Arc::default());
        assert_eq!(call(&d, "record.pause", json!({}))["error"]["message"], tr("No recording is running"));
        assert!(call(&d, "record.start", start_params(Path::new("/home/me/Videos/p.mp4"))).get("result").is_some());
        assert_eq!(call(&d, "record.pause", json!({}))["result"]["paused"], true);
        assert!(paused.load(Ordering::SeqCst));
        assert!(call(&d, "record.pause", json!({}))["error"].is_object(), "twice is an error");
        assert_eq!(call(&d, "record.resume", json!({}))["result"]["paused"], false);
        assert!(!paused.load(Ordering::SeqCst));
    }

    /// Resuming captures again: with a handler registered, only the handler may; pausing stays open to anyone.
    #[test]
    fn only_the_registered_handler_resumes() {
        let paused = Arc::new(AtomicBool::new(false));
        let d = Daemon::default().with_consent(Consent::Ask).with_handler_secret(SECRET.into());
        let rec = Box::new(Fake { path: "/home/me/Videos/h.mp4".into(), paused: paused.clone(), ..Fake::default() }) as Box<dyn Running>;
        *lock(&d.core.slot) = Slot::Running { id: 1, rec, notified: false };
        let me = my_uid();
        let (ui, _ui_in) = conn(1, me);
        let (other, _other_in) = conn(2, me);
        assert_eq!(call_from(&d, &ui, "consent.handler.register", json!({"secret": SECRET}))["result"]["registered"], true);
        assert_eq!(call_from(&d, &other, "record.pause", json!({}))["result"]["paused"], true, "anyone may stop capturing");
        assert_eq!(call_from(&d, &other, "record.resume", json!({}))["error"]["code"], NOT_HANDLER, "another program may not capture again");
        assert!(paused.load(Ordering::SeqCst), "still paused");
        assert_eq!(call_from(&d, &ui, "record.resume", json!({}))["result"]["paused"], false);
        assert!(!paused.load(Ordering::SeqCst));
    }

    #[test]
    fn without_a_handler_nobody_resumes_where_the_person_approves() {
        let paused = Arc::new(AtomicBool::new(false));
        let fake = Arc::new(Mutex::new(Some(Fake { path: "/home/me/Videos/n.mp4".into(), paused: paused.clone(), ..Fake::default() })));
        let d = Daemon::default().with_consent(Consent::Ask).with_starter(Arc::new(move |_, _| {
            fake.lock().unwrap().take().map(|f| Box::new(f) as Box<dyn Running>).ok_or_else(|| StartError::environment("no encoder"))
        }));
        // the recording runs (put in place as an approved start would)
        let rec = Box::new(Fake { path: "/home/me/Videos/n.mp4".into(), paused: paused.clone(), ..Fake::default() }) as Box<dyn Running>;
        *lock(&d.core.slot) = Slot::Running { id: 1, rec, notified: false };
        let (anyone, _in) = conn(7, my_uid());
        assert_eq!(call_from(&d, &anyone, "record.pause", json!({}))["result"]["paused"], true);
        assert_eq!(call_from(&d, &anyone, "record.resume", json!({}))["error"]["code"], NOT_HANDLER);
        assert_eq!(call(&d, "record.resume", json!({}))["error"]["code"], NOT_HANDLER, "nor without a connection");
        assert!(paused.load(Ordering::SeqCst), "still paused");
    }

    /// Going live sends the screen off the computer: like resuming, only the handler (where the person approves), and
    /// the destinations are checked before they reach the recording.
    #[test]
    fn only_the_handler_goes_live_and_destinations_are_checked() {
        let lives = Arc::new(Mutex::new(Vec::new()));
        let d = Daemon::default().with_consent(Consent::Ask).with_handler_secret(SECRET.into());
        let (ui, _ui_in) = conn(1, my_uid());
        let (other, _other_in) = conn(2, my_uid());
        let dest = json!({"destinations": [{"name": "YouTube", "url": "rtmp://a.example/live2", "key": "k-123"}]});
        assert_eq!(call_from(&d, &ui, "consent.handler.register", json!({"secret": SECRET}))["result"]["registered"], true);
        assert_eq!(call_from(&d, &ui, "live.start", dest.clone())["error"]["message"], tr("No recording is running"));
        assert_eq!(call_from(&d, &ui, "live.status", json!({}))["result"]["live"], json!([]));
        let rec = Box::new(Fake { path: "/home/me/Videos/l.mp4".into(), lives: lives.clone(), ..Fake::default() }) as Box<dyn Running>;
        *lock(&d.core.slot) = Slot::Running { id: 1, rec, notified: false };
        assert_eq!(call_from(&d, &other, "live.start", dest.clone())["error"]["code"], NOT_HANDLER, "another program may not go live");
        assert_eq!(call(&d, "live.start", dest.clone())["error"]["code"], NOT_HANDLER, "nor without a connection");
        for bad in [
            json!({}),
            json!({"destinations": []}),
            json!({"destinations": [{"name": "a", "url": "rtmp://a/b"}]}),
            json!({"destinations": [{"name": "a\u{202e}b", "url": "rtmp://a/b", "key": "k"}]}),
            json!({"destinations": vec![json!({"name": "a", "url": "rtmp://a/b", "key": "k"}); 9]}),
        ] {
            let r = call_from(&d, &ui, "live.start", bad.clone());
            assert_eq!(r["error"]["code"], -32602, "{bad} -> {r}");
            assert!(!r.to_string().contains("k-123"));
        }
        assert!(lives.lock().unwrap().is_empty(), "nothing reached the recording");
        assert!(call_from(&d, &ui, "live.start", dest)["result"].is_object());
        assert_eq!(*lives.lock().unwrap(), vec![("YouTube".to_string(), "rtmp://a.example/live2".to_string(), "k-123".to_string())]);
    }

    #[test]
    fn markers_go_to_the_running_recording_and_are_checked() {
        let marks = Arc::new(Mutex::new(Vec::new()));
        let fake = Fake { path: "/home/me/Videos/m.mp4".into(), marks: marks.clone(), ..Fake::default() };
        let (d, _log) = slow_daemon(Duration::ZERO, fake, Arc::default());
        let idle = call(&d, "record.mark", json!({}));
        assert_eq!(idle["error"]["message"], tr("No recording is running"), "{idle}");
        assert!(call(&d, "record.start", start_params(Path::new("/home/me/Videos/m.mp4"))).get("result").is_some());
        let r = call(&d, "record.mark", json!({"label": "  Abertura "}));
        assert_eq!(r["result"]["label"], "Abertura", "{r}");
        assert_eq!(call(&d, "record.mark", json!({}))["result"]["label"], tr("Marker"));
        assert!(call(&d, "record.mark", json!({"label": "x".repeat(121)}))["error"].is_object());
        assert!(call(&d, "record.mark", json!({"label": "a\u{202e}b"}))["error"].is_object(), "invisible characters");
        assert!(call(&d, "record.mark", json!({"label": 3}))["error"].is_object());
        assert_eq!(*marks.lock().unwrap(), vec!["Abertura".to_string(), tr("Marker").to_string()]);
        // an earlier moment (the Director's chapter); never a negative or broken one
        assert_eq!(call(&d, "record.mark", json!({"label": "Pão", "at_s": 12.5}))["result"]["at_s"], 12.5);
        assert!(call(&d, "record.mark", json!({"label": "x", "at_s": -1.0}))["error"].is_object());
        assert!(call(&d, "record.mark", json!({"label": "x", "at_s": "agora"}))["error"].is_object());
        assert_eq!(marks.lock().unwrap().last().unwrap(), "Pão@12.5");
        // a mark meant for another recording (one that is over) is refused, and changes nothing here
        let other = call(&d, "record.mark", json!({"label": "Velho", "at_s": 36.0, "path": "/home/me/Videos/a.mp4"}));
        assert_eq!(other["error"]["message"], tr("That recording is over: nothing was changed in this one"), "{other}");
        assert!(call(&d, "record.mark", json!({"label": "x", "path": 3}))["error"].is_object());
        let same = call(&d, "record.mark", json!({"label": "Esta", "at_s": 20.0, "path": "/home/me/Videos/m.mp4"}));
        assert_eq!(same["result"]["label"], "Esta", "{same}");
        assert_eq!(marks.lock().unwrap().len(), 4, "nothing else was marked: {:?}", marks.lock().unwrap());
    }

    fn call(d: &Daemon, method: &str, params: Value) -> Value {
        d.handle(&json!({"jsonrpc": "2.0", "id": 1, "method": method, "params": params}).to_string()).unwrap()
    }

    fn slow_daemon(delay: Duration, fake: Fake, notify_out: Arc<Mutex<Option<FailNotify>>>) -> (Arc<Daemon>, Arc<Mutex<Vec<Event>>>) {
        let log = Arc::new(Mutex::new(Vec::new()));
        let l2 = log.clone();
        let fake = Arc::new(Mutex::new(Some(fake)));
        let d = Daemon::default()
            .with_live_watch(Duration::from_millis(50), TEST_UNSEEN)
            .with_consent(Consent::Allow)
            .with_hook(Box::new(move |e| l2.lock().unwrap().push(e.clone())))
            .with_starter(Arc::new(move |_, notify| {
                std::thread::sleep(delay);
                *notify_out.lock().unwrap() = Some(notify);
                fake.lock().unwrap().take().map(|f| Box::new(f) as Box<dyn Running>).ok_or_else(|| StartError::environment("no encoder"))
            }));
        (Arc::new(d), log)
    }

    #[test]
    fn status_and_stop_answer_while_a_start_is_under_way() {
        let (stopped, cancels, published) = (Arc::new(AtomicUsize::new(0)), Arc::new(AtomicUsize::new(0)), Arc::new(AtomicUsize::new(0)));
        let fake = Fake {
            path: "/home/me/Videos/a.mp4".into(),
            stopped: stopped.clone(),
            cancels: cancels.clone(),
            published: published.clone(),
            stop_takes: Duration::from_millis(300),
            ..Fake::default()
        };
        let (d, _log) = slow_daemon(Duration::from_millis(800), fake, Arc::default());
        let d2 = d.clone();
        let starter = std::thread::spawn(move || call(&d2, "record.start", start_params(Path::new("/home/me/Videos/a.mp4"))));
        std::thread::sleep(Duration::from_millis(150));
        let t0 = Instant::now();
        let st = call(&d, "record.status", json!({}));
        assert!(t0.elapsed() < Duration::from_millis(100), "status waited {:?} for the start", t0.elapsed());
        assert_eq!(st["result"]["starting"], true, "{st}");
        let t0 = Instant::now();
        let stop = call(&d, "record.stop", json!({}));
        assert!(t0.elapsed() < Duration::from_millis(100), "stop waited {:?}", t0.elapsed());
        assert_eq!(stop["result"]["cancelled"], true, "{stop}");
        let other = call(&d, "record.start", start_params(Path::new("/home/me/Videos/b.mp4")));
        assert_eq!(other["error"]["message"], tr("A recording is already starting"), "{other}");
        // while it is undone, it still holds the place: no new recording meanwhile
        let (mut saw, end) = (false, Instant::now() + Duration::from_secs(3));
        while !starter.is_finished() && Instant::now() < end {
            if call(&d, "record.status", json!({}))["result"]["stopping"] == true {
                saw = true;
                let again = call(&d, "record.start", start_params(Path::new("/home/me/Videos/c.mp4")));
                assert!(again["error"].is_object(), "{again}");
                break;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        assert!(saw, "the place was held while the start was undone");
        // the cancelled start ends as an error and what it opened is undone (never stopped like a recording: that would
        // finish it and put it in the old one's place)
        let r = starter.join().unwrap();
        assert_eq!(r["error"]["message"], tr("The start was cancelled"), "{r}");
        assert_eq!((cancels.load(Ordering::SeqCst), stopped.load(Ordering::SeqCst)), (1, 0));
        assert_eq!(published.load(Ordering::SeqCst), 0, "a cancelled start is never published (its replacement never in place)");
        assert_eq!(call(&d, "record.status", json!({}))["result"]["recording"], false);
    }

    /// While a failed recording is being finished, it still holds the place: the status says why, a new recording waits,
    /// a stop waits for it, and the event carries the final word (where what was recorded was kept).
    #[test]
    fn a_failed_recording_being_finished_holds_its_place() {
        let error = Arc::new(Mutex::new(None));
        let fake = Fake {
            path: "/home/me/Videos/a.mp4".into(),
            error: error.clone(),
            stop_error: Some("Disco cheio: o que foi gravado ficou em /home/me/Videos/a · incompleta.mp4".into()),
            stop_takes: Duration::from_millis(400),
            ..Fake::default()
        };
        let out: Arc<Mutex<Option<FailNotify>>> = Arc::default();
        let (d, log) = slow_daemon(Duration::ZERO, fake, out.clone());
        assert!(call(&d, "record.start", start_params(Path::new("/home/me/Videos/a.mp4"))).get("error").is_none());
        *error.lock().unwrap() = Some("Disco cheio".into());
        (out.lock().unwrap().clone().unwrap())("Disco cheio".into());
        let st = call(&d, "record.status", json!({}));
        assert_eq!(st["result"]["finishing"], true, "{st}");
        assert_eq!(st["result"]["error"], "Disco cheio", "the reason, not \"it ended elsewhere\"");
        let again = call(&d, "record.start", start_params(Path::new("/home/me/Videos/b.mp4")));
        assert!(again["error"].is_object(), "no new recording while this one is finished: {again}");
        let t0 = Instant::now();
        let stop = call(&d, "record.stop", json!({}));
        assert_eq!(
            stop["error"]["message"], "Disco cheio: o que foi gravado ficou em /home/me/Videos/a · incompleta.mp4",
            "the stop says the final word, not the first reason"
        );
        assert!(t0.elapsed() >= Duration::from_millis(200), "the stop waited for the finish");
        assert!(t0.elapsed() < Duration::from_secs(3), "woken when it was done, not at the end of its wait");
        let end = Instant::now() + Duration::from_secs(5);
        let failed = || {
            log.lock()
                .unwrap()
                .iter()
                .filter_map(|e| if let Event::RecordingFailed { error, .. } = e { Some(error.clone()) } else { None })
                .collect::<Vec<_>>()
        };
        while failed().is_empty() && Instant::now() < end {
            std::thread::sleep(Duration::from_millis(5));
        }
        assert_eq!(failed(), vec!["Disco cheio: o que foi gravado ficou em /home/me/Videos/a · incompleta.mp4".to_string()], "the final word");
        assert_eq!(call(&d, "record.status", json!({}))["result"]["recording"], false);
        assert!(call(&d, "record.status", json!({}))["result"].get("finishing").is_none());
    }

    /// The daemon's end waits for a failed recording being finished (its hidden copy would otherwise stay).
    #[test]
    fn the_end_waits_for_a_failed_recording_being_finished() {
        let stopped = Arc::new(AtomicUsize::new(0));
        let error = Arc::new(Mutex::new(None));
        let fake = Fake {
            path: "/x/a.mp4".into(),
            error: error.clone(),
            stopped: stopped.clone(),
            stop_takes: Duration::from_millis(400),
            ..Fake::default()
        };
        let out: Arc<Mutex<Option<FailNotify>>> = Arc::default();
        let (d, _log) = slow_daemon(Duration::ZERO, fake, out.clone());
        assert!(call(&d, "record.start", start_params(Path::new("/x/a.mp4"))).get("error").is_none());
        *error.lock().unwrap() = Some("Disco cheio".into());
        (out.lock().unwrap().clone().unwrap())("Disco cheio".into());
        let t0 = Instant::now();
        d.shutdown();
        assert_eq!(stopped.load(Ordering::SeqCst), 1, "finished before the process goes");
        assert!(t0.elapsed() < Duration::from_secs(3), "woken when it was done");
    }

    /// A stop in progress holds the place: the daemon's end waits for the file to be finished, the status says it is
    /// being stopped, and a new recording waits.
    #[test]
    fn a_stop_in_progress_holds_its_place() {
        let stopped = Arc::new(AtomicUsize::new(0));
        let fake = Fake { path: "/x/a.mp4".into(), stopped: stopped.clone(), stop_takes: Duration::from_millis(500), ..Fake::default() };
        let (d, _log) = slow_daemon(Duration::ZERO, fake, Arc::default());
        assert!(call(&d, "record.start", start_params(Path::new("/x/a.mp4"))).get("error").is_none());
        let d2 = d.clone();
        let stopper = std::thread::spawn(move || call(&d2, "record.stop", json!({})));
        let end = Instant::now() + Duration::from_secs(2);
        while call(&d, "record.status", json!({}))["result"]["stopping"] != true && Instant::now() < end {
            std::thread::sleep(Duration::from_millis(5));
        }
        assert_eq!(call(&d, "record.status", json!({}))["result"]["stopping"], true);
        assert!(call(&d, "record.start", start_params(Path::new("/x/b.mp4")))["error"].is_object(), "a new one waits");
        let (d3, stopped3) = (d.clone(), stopped.clone());
        let second = std::thread::spawn(move || {
            let r = call(&d3, "record.stop", json!({}));
            (r, stopped3.load(Ordering::SeqCst))
        });
        let t0 = Instant::now();
        d.shutdown();
        assert_eq!(stopped.load(Ordering::SeqCst), 1, "the process waited for the file to be finished");
        assert!(t0.elapsed() < Duration::from_secs(3));
        assert!(stopper.join().unwrap().get("result").is_some(), "the stop itself ended well");
        let (r, at_its_end) = second.join().unwrap();
        assert_eq!(r["error"]["message"], tr("The recording was already being stopped"), "{r}");
        assert_eq!(at_its_end, 1, "the second stop waited for the first");
    }

    /// The event goes out while the place is still taken (a SIGTERM waiting on the place sees it delivered), and the
    /// daemon's end waits for the answers being written.
    #[test]
    fn the_event_goes_out_before_the_place_is_given_back() {
        let seen: Arc<Mutex<Vec<(String, bool)>>> = Arc::default();
        let weak: Arc<std::sync::OnceLock<std::sync::Weak<Daemon>>> = Arc::default();
        let (seen2, weak2) = (seen.clone(), weak.clone());
        let published = Arc::new(AtomicUsize::new(0));
        let fake = Arc::new(Mutex::new(Some(Fake { path: "/x/a.mp4".into(), published: published.clone(), ..Fake::default() })));
        let d = Arc::new(
            Daemon::default()
                .with_consent(Consent::Allow)
                .with_hook(Box::new(move |e| {
                    let held = weak2.get().and_then(std::sync::Weak::upgrade).is_some_and(|d| !matches!(*lock(&d.core.slot), Slot::Idle));
                    let kind = match e {
                        Event::RecordingStopped { .. } => "stopped",
                        Event::RecordingStarted { .. } => "started",
                        _ => "other",
                    };
                    seen2.lock().unwrap().push((kind.to_string(), held));
                }))
                .with_starter(Arc::new(move |_, _| Ok(Box::new(fake.lock().unwrap().take().unwrap()) as Box<dyn Running>))),
        );
        let _ = weak.set(Arc::downgrade(&d));
        assert!(call(&d, "record.start", start_params(Path::new("/x/a.mp4"))).get("error").is_none());
        assert_eq!(published.load(Ordering::SeqCst), 1, "a started recording is published (its replacement may take the place)");
        assert!(call(&d, "record.stop", json!({})).get("result").is_some());
        assert!(seen.lock().unwrap().iter().any(|(k, held)| k == "stopped" && *held), "{:?}", seen.lock().unwrap());
        // an answer being written holds the end
        d.core.answering.fetch_add(1, Ordering::AcqRel);
        let d2 = d.clone();
        let t = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(300));
            d2.core.answering.fetch_sub(1, Ordering::AcqRel);
        });
        let t0 = Instant::now();
        d.shutdown();
        assert!(t0.elapsed() >= Duration::from_millis(250), "it waited for the answer");
        let _ = t.join();
    }

    /// The daemon's end waits for an answer being written over a real connection: the stop's caller hears how it ended
    /// before the process goes. Nothing is timed: the end is asked for once the stop is under way, and when it returns
    /// the answer is in the caller's socket already (read without waiting).
    #[test]
    fn the_end_waits_for_the_answer_on_the_wire() {
        use std::io::Write as _;
        let dir = scratch("answer-on-the-wire");
        let sock = dir.join("cast.sock");
        let stopped = Arc::new(AtomicUsize::new(0));
        let fake = Fake { path: "/x/a.mp4".into(), stopped: stopped.clone(), stop_takes: Duration::from_millis(100), ..Fake::default() };
        let (d, _log) = slow_daemon(Duration::ZERO, fake, Arc::default());
        let mut d = Arc::try_unwrap(d).ok().expect("one owner");
        // the answer goes out well after the stop ended (a slow write): the end waits for it all the same
        d.answer_delay = Duration::from_millis(300);
        let d = Arc::new(d);
        assert!(call(&d, "record.start", start_params(Path::new("/x/a.mp4"))).get("error").is_none());
        let listener = UnixListener::bind(&sock).unwrap();
        let d2 = d.clone();
        std::thread::spawn(move || d2.serve(listener));
        let mut c = UnixStream::connect(&sock).unwrap();
        writeln!(c, "{}", json!({"jsonrpc": "2.0", "id": 1, "method": "record.stop", "params": {}})).unwrap();
        // the stop is under way (being stopped, or stopped with its answer still owed) before the end is asked for
        let until = Instant::now() + Duration::from_secs(20);
        while call(&d, "record.status", json!({}))["result"]["stopping"] != json!(true) && stopped.load(Ordering::SeqCst) == 0 {
            assert!(Instant::now() < until, "the stop began");
            std::thread::sleep(Duration::from_millis(1));
        }
        d.shutdown();
        c.set_nonblocking(true).unwrap();
        let mut got = Vec::new();
        // what is in the socket now (then WouldBlock: the connection stays open)
        let _ = c.read_to_end(&mut got);
        let got = String::from_utf8_lossy(&got);
        assert!(got.ends_with('\n') && got.contains(r#""id":1"#), "the answer was out when the end returned: {got:?}");
        assert_eq!(d.core.answering.load(Ordering::SeqCst), 0);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A panic while a failed recording is finished gives the place back and still tells the person.
    #[test]
    fn a_panic_while_finishing_gives_the_place_back() {
        let error = Arc::new(Mutex::new(None));
        let fake = Fake { path: "/x/a.mp4".into(), error: error.clone(), stop_panics: true, ..Fake::default() };
        let out: Arc<Mutex<Option<FailNotify>>> = Arc::default();
        let (d, log) = slow_daemon(Duration::ZERO, fake, out.clone());
        assert!(call(&d, "record.start", start_params(Path::new("/x/a.mp4"))).get("error").is_none());
        *error.lock().unwrap() = Some("Disco cheio".into());
        (out.lock().unwrap().clone().unwrap())("Disco cheio".into());
        let end = Instant::now() + Duration::from_secs(3);
        while call(&d, "record.status", json!({}))["result"].get("finishing").is_some() && Instant::now() < end {
            std::thread::sleep(Duration::from_millis(5));
        }
        assert!(call(&d, "record.status", json!({}))["result"].get("finishing").is_none(), "the place was given back");
        let told = log.lock().unwrap().iter().any(|e| matches!(e, Event::RecordingFailed { error, .. } if error == "Disco cheio"));
        assert!(told, "the person was told");
    }

    #[test]
    fn a_recording_that_fails_midway_is_announced_at_once_and_its_capture_stops() {
        let stopped = Arc::new(AtomicUsize::new(0));
        let error = Arc::new(Mutex::new(None));
        let fake = Fake { path: "/home/me/Videos/a.mp4".into(), stopped: stopped.clone(), error: error.clone(), ..Fake::default() };
        let out: Arc<Mutex<Option<FailNotify>>> = Arc::default();
        let (d, log) = slow_daemon(Duration::ZERO, fake, out.clone());
        let r = call(&d, "record.start", start_params(Path::new("/home/me/Videos/a.mp4")));
        assert!(r.get("error").is_none(), "{r}");
        // the writer thread says the disk is full; nobody calls record.stop
        *error.lock().unwrap() = Some("No space left on device".into());
        (out.lock().unwrap().clone().unwrap())("No space left on device".into());
        let end = Instant::now() + Duration::from_secs(5);
        let failed = || log.lock().unwrap().iter().filter(|e| matches!(e, Event::RecordingFailed { .. })).cloned().collect::<Vec<_>>();
        while failed().is_empty() && Instant::now() < end {
            std::thread::sleep(Duration::from_millis(5));
        }
        assert_eq!(failed(), vec![Event::RecordingFailed { path: "/home/me/Videos/a.mp4".into(), error: "No space left on device".into() }]);
        assert_eq!(stopped.load(Ordering::SeqCst), 1, "the recording is finished on the spot (what it recorded closed and kept)");
        assert_eq!(call(&d, "record.status", json!({}))["result"]["recording"], false);
        // a second report and a stop do not announce it again
        (out.lock().unwrap().clone().unwrap())("again".into());
        let _ = call(&d, "record.stop", json!({}));
        std::thread::sleep(Duration::from_millis(100));
        let n = log.lock().unwrap().iter().filter(|e| matches!(e, Event::RecordingFailed { .. })).count();
        assert_eq!(n, 1);
    }

    #[test]
    fn discarding_a_failed_recording_at_the_next_start_tells_the_person_once() {
        let error = Arc::new(Mutex::new(Some("I/O error".to_string())));
        let fake = Fake { path: "/home/me/Videos/a.mp4".into(), error, ..Fake::default() };
        let (d, log) = slow_daemon(Duration::ZERO, fake, Arc::default());
        let _ = call(&d, "record.start", start_params(Path::new("/home/me/Videos/a.mp4")));
        // the next start: the failed one is discarded (and the starter, now empty, fails: no matter here)
        let _ = call(&d, "record.start", start_params(Path::new("/home/me/Videos/b.mp4")));
        let n = log.lock().unwrap().iter().filter(|e| matches!(e, Event::RecordingFailed { error, .. } if error == "I/O error")).count();
        assert_eq!(n, 1, "{:?}", log.lock().unwrap());
    }

    /// An approved request whose start fails with `error` after `delay`; returns the daemon and its params.
    fn approved_start(ttl: Duration, delay: Duration, error: StartError, name: &str) -> (Daemon, Value) {
        let (d, log) = daemon(Consent::Ask);
        let d = d.with_limits(Limits { ttl, ..Limits::default() }).with_starter(Arc::new(move |_, _| {
            std::thread::sleep(delay);
            Err(error.clone())
        }));
        let params = start_params(&scratch(name).join("a.mp4"));
        assert_eq!(start(&d, &params)["error"]["code"], CONSENT_REQUIRED);
        assert_eq!(approve(&d, &token_of(&log))["result"]["approved"], true);
        (d, params)
    }

    fn message(r: &Value) -> String {
        r["error"]["message"].as_str().unwrap_or_default().to_string()
    }

    #[test]
    fn an_environment_failure_gives_the_approval_back_once() {
        let (d, params) = approved_start(Duration::from_secs(60), Duration::ZERO, StartError::environment("no encoder"), "env-once");
        assert_eq!(message(&start(&d, &params)), "no encoder");
        assert_eq!(message(&start(&d, &params)), "no encoder", "the restored approval is used: no new question");
        assert_eq!(start(&d, &params)["error"]["code"], CONSENT_REQUIRED, "a second failure is not given back again");
        // a different request is never covered by it
        let other = start_params(&scratch("env-once").join("b.mp4"));
        assert_eq!(start(&d, &other)["error"]["code"], CONSENT_REQUIRED);
    }

    #[test]
    fn a_failure_of_the_request_or_the_file_does_not_give_the_approval_back() {
        let (d, params) = approved_start(Duration::from_secs(60), Duration::ZERO, StartError::request("The file already exists"), "request");
        assert_eq!(message(&start(&d, &params)), "The file already exists");
        assert_eq!(start(&d, &params)["error"]["code"], CONSENT_REQUIRED, "asks again");
    }

    #[test]
    fn a_restored_approval_keeps_the_first_deadline() {
        let ttl = Duration::from_millis(700);
        let (d, params) = approved_start(ttl, Duration::from_millis(400), StartError::environment("no encoder"), "deadline");
        assert_eq!(message(&start(&d, &params)), "no encoder");
        // 400 ms in the first start, 400 ms here: past the first approval's 700 ms, though not past 700 ms from the restore
        std::thread::sleep(Duration::from_millis(400));
        assert_eq!(start(&d, &params)["error"]["code"], CONSENT_REQUIRED, "the clock was not reset by the restore");
    }

    #[test]
    fn an_approval_that_expired_during_the_start_is_not_restored() {
        let ttl = Duration::from_millis(300);
        let (d, params) = approved_start(ttl, Duration::from_millis(600), StartError::environment("timeout"), "expired");
        assert_eq!(message(&start(&d, &params)), "timeout");
        assert_eq!(start(&d, &params)["error"]["code"], CONSENT_REQUIRED);
    }

    #[test]
    fn window_titles_only_go_to_the_app_that_holds_the_secret() {
        let mut s = cast_capture::Sources {
            monitors: vec![],
            windows: vec![cast_capture::screencast::Window { id: 3, title: "Bank - Firefox".into(), app_id: "firefox".into() }],
        };
        redact_titles(&mut s);
        assert_eq!((s.windows[0].id, s.windows[0].title.as_str(), s.windows[0].app_id.as_str()), (3, "", ""));
    }

    #[test]
    fn the_description_is_words_not_debug_output() {
        let t = describe(&opts(json!({})));
        assert!(!t.contains("Monitor {") && !t.contains("connector:"), "{t}");
        assert!(t.contains(&trf("monitor {name}", &[("name", "\"DP-1\"".into())])), "{t}");
        let t = describe(&opts(json!({"source": {"kind": "area", "connector": "DP-1", "x": 1, "y": 2, "width": 30, "height": 40}})));
        assert!(t.contains("30×40") && t.contains("1,2") && !t.contains("Area {"), "{t}");
        assert!(describe(&opts(json!({"source": {"kind": "window", "id": 9}}))).contains(&trf("window {id}", &[("id", "9".into())])));
    }

    #[test]
    fn a_panic_in_the_start_does_not_leave_the_daemon_starting_for_ever() {
        let calls = Arc::new(AtomicUsize::new(0));
        let c2 = calls.clone();
        let d = Daemon::default().with_consent(Consent::Allow).with_starter(Arc::new(move |_, _| {
            if c2.fetch_add(1, Ordering::SeqCst) == 0 {
                panic!("the encoder blew up");
            }
            Ok(Box::new(Fake { path: "/home/me/Videos/a.mp4".into(), ..Fake::default() }) as Box<dyn Running>)
        }));
        let r = call(&d, "record.start", start_params(Path::new("/home/me/Videos/a.mp4")));
        assert_eq!(r["error"]["message"], tr("The start failed unexpectedly"), "{r}");
        assert_eq!(call(&d, "record.status", json!({}))["result"], json!({"recording": false}));
        let r = call(&d, "record.start", start_params(Path::new("/home/me/Videos/a.mp4")));
        assert!(r.get("error").is_none(), "a new start is accepted: {r}");
    }

    #[test]
    fn shutdown_waits_for_a_cancelled_start() {
        let dir = scratch("shutdown");
        let file = dir.join("a.mp4");
        let (stopped, cancels) = (Arc::new(AtomicUsize::new(0)), Arc::new(AtomicUsize::new(0)));
        let (s2, c2) = (stopped.clone(), cancels.clone());
        let d = Arc::new(Daemon::default().with_consent(Consent::Allow).with_starter(Arc::new(move |o, _| {
            std::thread::sleep(Duration::from_millis(400));
            let fake = Fake {
                path: o.path.display().to_string(),
                stopped: s2.clone(),
                cancels: c2.clone(),
                stop_takes: Duration::from_millis(300),
                ..Fake::default()
            };
            Ok(Box::new(fake) as Box<dyn Running>)
        })));
        let d2 = d.clone();
        let params = start_params(&file);
        let h = std::thread::spawn(move || call(&d2, "record.start", params));
        std::thread::sleep(Duration::from_millis(100));
        d.shutdown();
        assert_eq!(cancels.load(Ordering::SeqCst), 1, "shutdown returned before the start was undone");
        assert_eq!(stopped.load(Ordering::SeqCst), 0, "a cancelled start is undone, never stopped like a recording (that would put it in place)");
        let r = h.join().unwrap();
        assert_eq!(r["error"]["message"], tr("The start was cancelled"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn titles_go_only_to_the_secret_or_an_allowing_daemon() {
        let list = || cast_capture::Sources {
            monitors: vec![],
            windows: vec![cast_capture::screencast::Window { id: 3, title: "Bank".into(), app_id: "firefox".into() }],
        };
        let shown = |consent: Consent, secret: Option<&str>| {
            let d = Daemon::default().with_consent(consent).with_handler_secret(SECRET.into());
            let params = secret.map_or(json!({}), |s| json!({"secret": s}));
            d.filter_sources(&params, list()).windows[0].title == "Bank"
        };
        assert!(shown(Consent::Ask, Some(SECRET)));
        assert!(!shown(Consent::Ask, None));
        assert!(!shown(Consent::Ask, Some("wrong")));
        assert!(shown(Consent::Allow, None));
        assert!(shown(Consent::Allow, Some(SECRET)));
    }

    #[test]
    fn status_answers_while_a_failed_recordings_capture_is_stopping() {
        let halted = Arc::new(AtomicUsize::new(0));
        let fake = Fake { path: "/x/a.mp4".into(), halted: halted.clone(), halt_takes: Duration::from_millis(600), ..Fake::default() };
        let out: Arc<Mutex<Option<FailNotify>>> = Arc::default();
        let (d, _log) = slow_daemon(Duration::ZERO, fake, out.clone());
        let _ = call(&d, "record.start", start_params(Path::new("/x/a.mp4")));
        (out.lock().unwrap().clone().unwrap())("disk full".into());
        std::thread::sleep(Duration::from_millis(100));
        let t0 = Instant::now();
        let st = call(&d, "record.status", json!({}));
        assert!(t0.elapsed() < Duration::from_millis(100), "status waited {:?} for the capture to stop", t0.elapsed());
        assert!(st.get("result").is_some());
        let t0 = Instant::now();
        let _ = call(&d, "record.stop", json!({}));
        assert!(t0.elapsed() < Duration::from_millis(100), "stop waited {:?}", t0.elapsed());
    }

    #[test]
    fn the_description_names_the_window_and_quotes_names_without_debug() {
        let o = opts(json!({"source": {"kind": "window", "id": 3}}));
        let t = describe_with(&o, Some(("org.mozilla.firefox", "Bank \"login\"\u{202e}")));
        assert!(t.contains("org.mozilla.firefox") && t.contains("Bank \\\"login\\\"\\u{202e}"), "{t}");
        assert!(!t.contains('\u{202e}'));
        let mut o = opts(json!({}));
        o.source = Source::Monitor { connector: "DP-1\u{1b}[31m".into() };
        o.path = PathBuf::from("/tmp/a\nb/ç.mp4");
        let t = describe(&o);
        assert!(t.contains("\"DP-1\\u{1b}[31m\"") && t.contains("\"/tmp/a\\u{a}b\"") && t.contains("\"ç.mp4\""), "{t}");
        assert!(!t.contains("\\n"), "{t}");
    }

    #[test]
    fn a_panic_in_the_capture_is_a_failed_recording_and_the_daemon_carries_on() {
        let stopped = Arc::new(AtomicUsize::new(0));
        let error = Arc::new(Mutex::new(None));
        let fake = Fake { path: "/x/a.mp4".into(), stopped: stopped.clone(), error: error.clone(), ..Fake::default() };
        let out: Arc<Mutex<Option<FailNotify>>> = Arc::default();
        let (d, log) = slow_daemon(Duration::ZERO, fake, out.clone());
        assert!(call(&d, "record.start", start_params(Path::new("/x/a.mp4"))).get("error").is_none());
        // what the recorder reports when a capture callback panicked
        let why = format!("{}: encoder exploded", tr("The capture crashed"));
        *error.lock().unwrap() = Some(why.clone());
        (out.lock().unwrap().clone().unwrap())(why.clone());
        // announced once the recording is finished (what it recorded closed and kept)
        let end = Instant::now() + Duration::from_secs(5);
        let announced = || log.lock().unwrap().iter().any(|e| matches!(e, Event::RecordingFailed { error, .. } if *error == why));
        while !announced() && Instant::now() < end {
            std::thread::sleep(Duration::from_millis(5));
        }
        assert!(announced());
        assert_eq!(stopped.load(Ordering::SeqCst), 1);
        // the daemon answers and takes a new recording
        assert!(call(&d, "record.status", json!({})).get("result").is_some());
        let again = call(&d, "record.start", start_params(Path::new("/x/b.mp4")));
        assert!(
            again["error"]["message"].as_str().is_some_and(|m| m == "no encoder"),
            "the failed one was discarded and the starter ran again: {again}"
        );
    }

    fn poison<T: Send>(m: &Mutex<T>) {
        std::thread::scope(|s| {
            let _ = s
                .spawn(|| {
                    let _g = m.lock().unwrap();
                    panic!("a holder died");
                })
                .join();
        });
        assert!(m.is_poisoned());
    }

    #[test]
    fn a_poisoned_lock_does_not_make_the_daemon_useless_and_shutdown_still_stops_the_recording() {
        let stopped = Arc::new(AtomicUsize::new(0));
        let fake = Fake { path: "/x/a.mp4".into(), stopped: stopped.clone(), ..Fake::default() };
        let (d, _log) = slow_daemon(Duration::ZERO, fake, Arc::default());
        assert!(call(&d, "record.start", start_params(Path::new("/x/a.mp4"))).get("error").is_none());
        poison(&d.core.slot);
        poison(&d.core.handler);
        poison(&d.pending);
        let st = call(&d, "record.status", json!({}));
        assert!(st.get("result").is_some(), "{st}");
        d.shutdown();
        assert_eq!(stopped.load(Ordering::SeqCst), 1, "the recording in progress is stopped even after a lock was poisoned");
    }

    #[test]
    fn a_poisoned_consent_lock_still_asks() {
        let (d, _log) = daemon(Consent::Ask);
        poison(&d.pending);
        let r = start(&d, &start_params(&scratch("poison").join("a.mp4")));
        assert_eq!(r["error"]["code"], CONSENT_REQUIRED, "{r}");
    }

    #[test]
    fn the_hook_runs_with_no_consent_lock_held() {
        let d = Arc::new(Daemon::default().with_consent(Consent::Ask).with_hook(Box::new(|e| {
            if matches!(e, Event::ConsentRequested { .. }) {
                std::thread::sleep(Duration::from_millis(500));
            }
        })));
        let d2 = d.clone();
        let params = start_params(&scratch("hooklock").join("a.mp4"));
        let h = std::thread::spawn(move || start(&d2, &params));
        std::thread::sleep(Duration::from_millis(150));
        let t0 = Instant::now();
        let r = approve(&d, "0000");
        assert!(t0.elapsed() < Duration::from_millis(150), "the approval waited {:?} on a hook", t0.elapsed());
        assert_eq!(r["error"]["code"], -32002);
        let _ = h.join();
    }

    #[test]
    fn a_panic_while_serving_a_connection_does_not_leak_its_slot() {
        let dir = scratch("leak");
        let sock = dir.join("kalango").join("cast.sock");
        let listener = bind(&sock).unwrap();
        let d = Arc::new(
            Daemon::default()
                .with_limits(Limits { connections: 1, ..Limits::default() })
                .with_consent(Consent::Ask)
                .with_hook(Box::new(|_| panic!("the terminal broke"))),
        );
        std::thread::spawn(move || d.serve(listener));
        let mut c = UnixStream::connect(&sock).unwrap();
        writeln!(c, "{}", json!({"jsonrpc": "2.0", "id": 1, "method": "record.start", "params": start_params(&dir.join("a.mp4"))})).unwrap();
        let mut rest = String::new();
        let _ = c.read_to_string(&mut rest);
        // the connection died with the panic; its slot is free for the next one (once the dying thread let go of it:
        // a moment after the socket closed)
        let end = Instant::now() + Duration::from_secs(5);
        loop {
            let mut c = UnixStream::connect(&sock).unwrap();
            let _ = writeln!(c, r#"{{"jsonrpc":"2.0","id":1,"method":"record.status"}}"#);
            let r = read_reply(&c);
            if r.get("result").is_some() {
                assert_eq!(r["result"]["recording"], false);
                break;
            }
            assert!(Instant::now() < end, "the slot was never freed: {r}");
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    #[test]
    fn no_recording_starts_after_shutdown() {
        let calls = Arc::new(AtomicUsize::new(0));
        let c2 = calls.clone();
        let d = Daemon::default().with_consent(Consent::Allow).with_starter(Arc::new(move |_, _| {
            c2.fetch_add(1, Ordering::SeqCst);
            Ok(Box::new(Fake { path: "/x/a.mp4".into(), ..Fake::default() }) as Box<dyn Running>)
        }));
        d.shutdown();
        let r = call(&d, "record.start", start_params(Path::new("/x/a.mp4")));
        assert_eq!(r["error"]["message"], tr("The service is shutting down"), "{r}");
        assert_eq!(calls.load(Ordering::SeqCst), 0, "nothing was opened");
        assert_eq!(call(&d, "record.status", json!({}))["result"]["recording"], false);
    }

    #[test]
    fn text_that_hides_other_text_is_refused_and_quoted_away() {
        for hidden in ["a\u{061C}b", "a\u{2060}b", "a\u{00AD}b", "a\u{034F}b", "a\u{3164}b", "a\u{E0041}b", "a\u{2063}b"] {
            assert!(plain("x", hidden).is_err(), "{hidden:?}");
            assert!(!quote(hidden).chars().any(is_unsafe_char), "{hidden:?}");
        }
        assert!(plain("x", "Café 日本").is_ok());
    }

    #[test]
    fn sources_list_end_to_end_hides_titles_from_whoever_lacks_the_secret() {
        let list: SourceList = Arc::new(|| {
            Ok(cast_capture::Sources {
                monitors: vec![],
                windows: vec![cast_capture::screencast::Window { id: 3, title: "Bank".into(), app_id: "firefox".into() }],
            })
        });
        let title = |d: &Daemon, params: Value| call(d, "sources.list", params)["result"]["windows"][0]["title"].clone();
        let ask = Daemon::default().with_consent(Consent::Ask).with_handler_secret(SECRET.into()).with_sources(list.clone());
        assert_eq!(title(&ask, json!({})), "");
        assert_eq!(title(&ask, json!({"secret": "wrong"})), "");
        assert_eq!(title(&ask, json!({"secret": SECRET})), "Bank");
        let allow = Daemon::default().with_consent(Consent::Allow).with_sources(list);
        assert_eq!(title(&allow, json!({})), "Bank");
    }

    #[test]
    fn a_megabyte_of_text_cannot_push_the_decision_off_the_screen() {
        let huge = "x".repeat(1 << 20);
        // refused at the door: names and paths have limits
        for field in [json!({"source": {"kind": "monitor", "connector": huge}}), json!({"mic": huge}), json!({"desktop_audio": huge})] {
            let mut v = start_params(Path::new("/home/me/Videos/a.mp4"));
            for (k, val) in field.as_object().unwrap() {
                v[k] = val.clone();
            }
            assert_eq!(parse_start(&v).unwrap_err().0, -32602);
        }
        let mut v = start_params(Path::new("/home/me/Videos/a.mp4"));
        v["path"] = json!(format!("/home/me/{huge}.mp4"));
        assert_eq!(parse_start(&v).unwrap_err().0, -32602);
        // and whatever got past (a title from the compositor) is cut to a few lines of bounded length
        let mut o = opts(json!({"source": {"kind": "window", "id": 3}}));
        o.mic = Some(AudioChoice::Named(huge.clone()));
        let text = describe_with(&o, Some((&huge, &huge)));
        assert!(text.len() < 4096, "{} bytes", text.len());
        let mode = text.lines().next().unwrap();
        assert!(mode.starts_with(&format!("{}: ", tr("Mode"))));
        let file_at = text.find(&format!("{}: ", tr("File"))).unwrap();
        assert!(file_at < 200, "the file is shown at byte {file_at}");
        assert!(text.contains("1048576"), "the real size is said");
        assert_eq!(text.lines().count(), 7);
    }

    #[test]
    fn errors_follow_json_rpc() {
        let d = Daemon::default();
        let r = d.handle(r#"{"jsonrpc":"2.0","id":3,"method":"nope"}"#).unwrap();
        assert_eq!(r["error"]["code"], -32601);
        assert_eq!(r["id"], 3);
        let r = d.handle("{not json").unwrap();
        assert_eq!(r["error"]["code"], -32700);
        assert!(d.handle(r#"{"jsonrpc":"2.0","method":"record.status"}"#).is_none(), "notifications get no reply");
        let r = d.handle(r#"{"jsonrpc":"2.0","id":1,"method":"record.status"}"#).unwrap();
        assert_eq!(r["result"]["recording"], false);
        let r = d.handle(r#"{"jsonrpc":"2.0","id":1,"method":"record.stop"}"#).unwrap();
        assert_eq!(r["error"]["code"], -32000);
        let r = d.handle(r#"{"jsonrpc":"2.0","id":1,"method":"record.start","params":{"source":{"kind":"tv"},"path":"/tmp/x.mp4"}}"#).unwrap();
        assert_eq!(r["error"]["code"], -32602, "{r}");
    }

    #[test]
    fn start_parameters_are_validated_and_clamped() {
        let p = |extra: Value| {
            let mut v = start_params(Path::new("/home/me/Videos/a.mp4"));
            for (k, val) in extra.as_object().unwrap() {
                v[k] = val.clone();
            }
            parse_start(&v)
        };
        let o = p(json!({})).unwrap();
        assert_eq!((o.fps, o.bitrate_kbps, o.overwrite), (60, 0, false));
        assert_eq!(p(json!({"fps": 0})).unwrap().fps, 1);
        assert_eq!(p(json!({"fps": 1})).unwrap().fps, 1);
        assert_eq!(p(json!({"fps": 240})).unwrap().fps, 240);
        assert_eq!(p(json!({"fps": 241})).unwrap().fps, 240);
        assert_eq!(p(json!({"fps": 100_000})).unwrap().fps, 240);
        assert_eq!(p(json!({"bitrate_kbps": 500_000})).unwrap().bitrate_kbps, 500_000);
        assert_eq!(p(json!({"bitrate_kbps": 500_001})).unwrap().bitrate_kbps, 500_000);
        assert!(p(json!({"overwrite": true})).unwrap().overwrite);
        assert_eq!(p(json!({"overwrite": "yes"})).unwrap_err().0, -32602, "only a real boolean overwrites");
        for wrong in [
            json!({"fps": "30"}),
            json!({"fps": 29.5}),
            json!({"fps": -1}),
            json!({"bitrate_kbps": "8000"}),
            json!({"encoder": 5}),
            json!({"cursor": "no"}),
        ] {
            assert_eq!(p(wrong.clone()).unwrap_err().0, -32602, "{wrong}: a field of the wrong type is refused, not defaulted");
        }
        assert!(!p(json!({"cursor": false})).unwrap().cursor);
        assert!(p(json!({})).unwrap().cursor);
        assert_eq!(p(json!({"encoder": "nvenc"})).unwrap().encoder, Some(cast_core::EncoderKind::Nvenc));
        assert_eq!(p(json!({"desktop_audio": false})).unwrap().desktop_audio, Some(AudioChoice::Off));
        assert_eq!(p(json!({"mic": "usb"})).unwrap().mic, Some(AudioChoice::Named("usb".into())));
        assert_eq!(p(json!({"mic": 5})).unwrap_err().0, -32602);
        assert_eq!(p(json!({"encoder": "toaster"})).unwrap_err().0, -32602);
    }

    #[test]
    fn paths_must_be_absolute_plain_mp4_files() {
        let with = |path: &str| parse_start(&json!({"source": {"kind": "window", "id": 3}, "path": path}));
        assert!(with("/home/me/a.mp4").is_ok());
        assert!(with("/home/me/A.MP4").is_ok());
        for bad in
            ["a.mp4", "Videos/a.mp4", "./a.mp4", "/home/me/../../etc/a.mp4", "/home/me/.bashrc", "/home/me/a.mp4.sh", "/home/me/mp4", "/home/me/a"]
        {
            assert_eq!(with(bad).unwrap_err().0, -32602, "{bad}");
        }
    }

    fn opts(extra: Value) -> RecordOptions {
        let mut v = start_params(Path::new("/home/me/Videos/a.mp4"));
        for (k, val) in extra.as_object().unwrap() {
            v[k] = val.clone();
        }
        parse_start(&v).unwrap()
    }

    #[test]
    fn text_that_could_fake_the_consent_line_is_refused() {
        for evil in [
            "/tmp/\u{1b}[2K\rapproved.mp4",
            "/tmp/a\rb.mp4",
            "/tmp/a\nb.mp4",
            "/tmp/a\u{202e}4pm.mp4",
            "/tmp/a\u{9b}2K.mp4",
            "/tmp/a\u{200b}.mp4",
            "/tmp/a\u{7f}.mp4",
            "/tmp/a\u{2028}.mp4",
            "/tmp/a\0.mp4",
        ] {
            assert_eq!(parse_start(&json!({"source": {"kind": "window", "id": 3}, "path": evil})).unwrap_err().0, -32602, "{evil:?}");
        }
        let src = |c: &str| parse_start(&json!({"source": {"kind": "monitor", "connector": c}, "path": "/tmp/a.mp4"}));
        assert!(src("DP-1").is_ok());
        assert_eq!(src("DP-1\u{1b}[2K").unwrap_err().0, -32602);
        let named = |m: &str| parse_start(&json!({"source": {"kind": "window", "id": 3}, "path": "/tmp/a.mp4", "mic": m}));
        assert!(named("usb mic").is_ok());
        assert_eq!(named("x\u{202e}y").unwrap_err().0, -32602);
    }

    /// The folder and the file are never cut in the approved text, and the path recorded is the path shown.
    #[test]
    fn the_approved_path_is_whole_and_is_the_one_recorded() {
        let deep = format!("/home/me/{}Vídeos", "pasta-muito-longa/".repeat(20));
        let o = parse_start(&json!({"source": {"kind": "monitor", "connector": "DP-1"}, "path": format!("{deep}//./a.mp4")})).unwrap();
        assert_eq!(o.path, PathBuf::from(format!("{deep}/a.mp4")), "normalized once");
        let text = describe(&o);
        assert!(text.contains(&quote(&deep)), "the whole folder: {text}");
        assert!(text.contains("\"a.mp4\""));
        assert!(!text.lines().take(3).any(|l| l.contains('…')), "nothing cut in mode, file or folder");
    }

    #[test]
    fn the_description_says_when_each_sound_also_gets_its_own_file() {
        let mut o = opts(json!({}));
        assert!(!describe(&o).contains(tr("ISO sound files")));
        o.iso_audio = true;
        assert!(describe(&o).lines().any(|l| l.starts_with(tr("ISO sound files"))), "{}", describe(&o));
        assert!(!describe(&o).contains(tr("Replay buffer")));
        o.overwrite = true;
        assert!(
            describe(&o).contains(tr("one per sound, next to the file (replacing the ones of the same name)")),
            "the approval says the ISO files are replaced"
        );
        o.overwrite = false;
        o.replay_s = 120;
        assert!(describe(&o).lines().any(|l| l.starts_with(tr("Replay buffer")) && l.contains("120")), "the approval says the replay buffer");
        assert!(parse_start(&json!({"source": {"kind": "monitor", "connector": "DP-1"}, "path": "/tmp/a.mp4", "iso_audio": "yes"})).is_err());
        let paths = o.iso_paths(&["Microphone".into(), "Desktop".into()]);
        assert_eq!(paths.len(), 2);
        assert!(paths[0].to_string_lossy().ends_with(" · ISO microphone.mp4"), "{paths:?}");
    }

    #[test]
    fn the_description_escapes_what_the_client_chose_and_puts_the_path_last() {
        // even if a hostile value got past parsing, nothing raw reaches the terminal
        let mut o = opts(json!({}));
        o.path = PathBuf::from("/tmp/\u{1b}[2K\rAPPROVED\n\u{202e}.mp4");
        o.source = Source::Monitor { connector: "DP-1\u{1b}[31m".into() };
        o.mic = Some(AudioChoice::Named("m\u{9b}".into()));
        let text = describe(&o);
        assert!(!text.chars().any(|c| is_unsafe_char(c) && c != '\n'), "{text:?}");
        assert_eq!(text.lines().count(), 7, "one line per fact, the client's text cannot add lines: {text:?}");
        assert!(text.lines().nth(1).unwrap().starts_with(&format!("{}: ", tr("File"))));
        assert!(text.lines().next().unwrap().starts_with(&format!("{}: ", tr("Mode"))));
    }

    #[test]
    fn the_description_says_whether_it_replaces_a_recording() {
        let dir = scratch("describe");
        let existing = dir.join("old.mp4");
        std::fs::write(&existing, b"").unwrap();
        let on = |path: &Path, over: bool| {
            let mut v = start_params(path);
            v["overwrite"] = json!(over);
            describe(&parse_start(&v).unwrap())
        };
        assert!(on(&existing, true).contains(&format!("{}: {}", tr("Mode"), tr("REPLACES an existing recording"))));
        assert!(on(&existing, false).contains(tr("refused: the file already exists")));
        assert!(on(&dir.join("new.mp4"), false).contains(&format!("{}: {}", tr("Mode"), tr("new file"))));
        assert!(!on(&dir.join("new.mp4"), false).contains("REPLACES"));
        let t = describe(&opts(json!({"fps": 30, "bitrate_kbps": 8000, "codec": "hevc", "mic": false})));
        let line = |label: &str, value: String| format!("{}: {value}", tr(label));
        for part in [
            "30".to_string(),
            "8000".to_string(),
            "HEVC".to_string(),
            line("Microphone", tr("off").into()),
            line("Desktop sound", tr("default device").into()),
            line("Folder", "\"/home/me/Videos\"".into()),
            line("File", "\"a.mp4\"".into()),
        ] {
            assert!(t.contains(&part), "{part} in {t}");
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn the_description_says_the_encoder_and_the_cursor() {
        let t = describe(&opts(json!({"encoder": "nvenc", "cursor": false})));
        assert!(t.contains("nvenc") && t.contains(tr("hidden")), "{t}");
        let t = describe(&opts(json!({})));
        assert!(t.contains(tr("automatic")) && t.contains(tr("shown")), "{t}");
    }

    #[test]
    fn changing_any_field_changes_what_is_approved() {
        let base = fingerprint(&opts(json!({})));
        assert_eq!(base, fingerprint(&opts(json!({}))), "the same request, the same fingerprint");
        assert_eq!(base, fingerprint(&opts(json!({"fps": 60}))), "an explicit default is the same request");
        for (name, extra) in [
            ("overwrite", json!({"overwrite": true})),
            ("fps", json!({"fps": 30})),
            ("bitrate", json!({"bitrate_kbps": 1000})),
            ("codec", json!({"codec": "hevc"})),
            ("encoder", json!({"encoder": "openh264"})),
            ("mic", json!({"mic": false})),
            ("mic device", json!({"mic": "usb"})),
            ("desktop", json!({"desktop_audio": false})),
            ("desktop device", json!({"desktop_audio": "hdmi"})),
            ("path", json!({"path": "/home/me/Videos/b.mp4"})),
            ("folder", json!({"path": "/home/me/Other/a.mp4"})),
            ("source", json!({"source": {"kind": "window", "id": 9}})),
        ] {
            assert_ne!(base, fingerprint(&opts(extra)), "{name} must change the fingerprint");
        }
    }

    #[test]
    fn peers_of_other_users_are_not_served() {
        assert!(peer_allowed(Some(1000), 1000));
        assert!(!peer_allowed(Some(0), 1000));
        assert!(!peer_allowed(Some(1001), 1000));
        assert!(!peer_allowed(None, 1000));
    }

    #[test]
    fn a_recording_needs_the_persons_approval() {
        let dir = scratch("consent");
        let path = dir.join("a.mp4");
        let (d, log) = daemon(Consent::Ask);
        let d = d.with_starter(Arc::new(|_, _| Ok(Box::new(Fake { path: "/x/a.mp4".into(), ..Fake::default() }) as Box<dyn Running>)));
        let params = start_params(&path);
        let r = start(&d, &params);
        assert_eq!(r["error"]["code"], CONSENT_REQUIRED, "{r}");
        assert!(r["error"]["message"].as_str().unwrap().starts_with("consent_required"));
        let token = token_of(&log);
        assert!(!r.to_string().contains(&token), "the code goes to the trusted channel only, never to the client");
        assert!(!path.exists(), "nothing was started or created");
        // asking again does not produce a new code or a new notice
        assert_eq!(start(&d, &params)["error"]["code"], CONSENT_REQUIRED);
        assert_eq!(log.lock().unwrap().len(), 1);
        // a wrong code is refused; the right one is accepted
        assert_eq!(approve(&d, "0000")["error"]["code"], -32002);
        assert_eq!(approve(&d, &token)["result"]["approved"], true);
        // the approved request goes through the consent step and starts
        let r = start(&d, &params);
        assert!(r.get("error").is_none(), "{r}");
        // and the approval was for one start only
        assert_eq!(call(&d, "record.stop", json!({}))["result"]["path"], "/x/a.mp4");
        assert_eq!(start(&d, &params)["error"]["code"], CONSENT_REQUIRED);
        assert_ne!(token_of(&log), token, "a fresh code");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn an_approval_is_for_that_request_only() {
        let dir = scratch("fingerprint");
        let (d, log) = daemon(Consent::Ask);
        let a = start_params(&dir.join("a.mp4"));
        assert_eq!(start(&d, &a)["error"]["code"], CONSENT_REQUIRED);
        let token = token_of(&log);
        assert_eq!(approve(&d, &token)["result"]["approved"], true);
        // a different request (another file) is held, not let through on the first one's approval
        let b = start_params(&dir.join("b.mp4"));
        assert_eq!(start(&d, &b)["error"]["code"], CONSENT_REQUIRED);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn guessing_the_code_cancels_the_request() {
        let dir = scratch("guess");
        let (d, log) = daemon(Consent::Ask);
        let params = start_params(&dir.join("a.mp4"));
        start(&d, &params);
        let token = token_of(&log);
        for _ in 0..MAX_WRONG_CODES {
            assert_eq!(approve(&d, "guess")["error"]["code"], -32002);
        }
        assert_eq!(approve(&d, &token)["error"]["code"], -32002, "even the right code is too late");
        assert_eq!(approve(&Daemon::default(), "x")["error"]["code"], -32002, "nothing pending");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn an_expired_code_cannot_approve_and_an_expired_approval_is_not_used() {
        let dir = scratch("ttl");
        let params = start_params(&dir.join("a.mp4"));
        let limits = Limits { ttl: Duration::from_millis(150), ..Limits::default() };
        // the code expires before it is used
        let (d, log) = daemon(Consent::Ask);
        let d = d.with_limits(limits);
        assert_eq!(start(&d, &params)["error"]["code"], CONSENT_REQUIRED);
        let token = token_of(&log);
        std::thread::sleep(Duration::from_millis(300));
        assert_eq!(approve(&d, &token)["error"]["code"], -32002, "the right code, too late");
        // the approval expires before the request is repeated: held again, with a new code
        let (d, log) = daemon(Consent::Ask);
        let d = d.with_limits(limits);
        assert_eq!(start(&d, &params)["error"]["code"], CONSENT_REQUIRED);
        let token = token_of(&log);
        assert_eq!(approve(&d, &token)["result"]["approved"], true);
        std::thread::sleep(Duration::from_millis(300));
        assert_eq!(start(&d, &params)["error"]["code"], CONSENT_REQUIRED);
        assert_eq!(log.lock().unwrap().len(), 2, "a second request went to the person");
        assert_ne!(token_of(&log), token);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_refused_folder_says_why_in_the_response() {
        // the folder of the output must be the user's own (unless the tests run as root)
        // SAFETY: geteuid has no preconditions.
        if unsafe { libc::geteuid() } == 0 {
            return;
        }
        let (d, _) = daemon(Consent::Allow);
        let r = start(&d, &start_params(Path::new("/usr/kalango-cast-test.mp4")));
        assert_eq!(r["error"]["code"], -32000, "{r}");
        let msg = r["error"]["message"].as_str().unwrap();
        assert!(msg.contains("/usr") && msg.contains("not yours"), "{msg}");
        assert!(!Path::new("/usr/kalango-cast-test.mp4").exists());
    }

    #[test]
    fn with_consent_allowed_no_approval_is_asked() {
        let dir = scratch("allow");
        let (d, log) = daemon(Consent::Allow);
        let r = start(&d, &start_params(&dir.join("a.mp4")));
        assert_ne!(r["error"]["code"], CONSENT_REQUIRED, "{r}");
        assert!(log.lock().unwrap().is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn the_config_chooses_the_consent_mode() {
        assert_eq!(consent_from_config(""), Consent::Ask);
        assert_eq!(consent_from_config("consent = \"allow\"\n"), Consent::Allow);
        assert_eq!(consent_from_config("# c\n  consent=\"allow\"  # ok\n"), Consent::Allow);
        assert_eq!(consent_from_config("consent = \"ask\""), Consent::Ask);
        assert_eq!(consent_from_config("consent = \"whatever\""), Consent::Ask);
        assert_eq!(consent_from_config("other = \"allow\""), Consent::Ask);
    }

    #[test]
    fn the_socket_is_private_and_checks_the_peer() {
        let dir = scratch("sock");
        let sock = dir.join("kalango").join("cast.sock");
        let listener = bind(&sock).unwrap();
        assert_eq!(std::fs::metadata(&sock).unwrap().mode() & 0o777, 0o600);
        assert_eq!(std::fs::metadata(sock.parent().unwrap()).unwrap().mode() & 0o777, 0o700);
        let d = Arc::new(Daemon::default());
        std::thread::spawn(move || d.serve(listener));
        let reply = request(&sock, "record.status", json!({})).unwrap();
        assert_eq!(reply["result"]["recording"], false);
        let c = UnixStream::connect(&sock).unwrap();
        assert_eq!(peer_uid(&c), Some(my_uid()));
        // a second daemon on the same socket is refused while the first answers
        assert!(bind(&sock).is_err());
        // a folder open to others is refused
        let open = dir.join("open");
        std::fs::create_dir_all(&open).unwrap();
        std::fs::set_permissions(&open, std::fs::Permissions::from_mode(0o755)).unwrap();
        assert!(bind(&open.join("cast.sock")).is_err());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn only_stale_sockets_are_removed() {
        let dir = scratch("stale");
        let folder = dir.join("kalango");
        std::fs::create_dir_all(&folder).unwrap();
        std::fs::set_permissions(&folder, std::fs::Permissions::from_mode(0o700)).unwrap();
        // a file that is not a socket is never deleted
        let path = folder.join("cast.sock");
        std::fs::write(&path, b"my notes").unwrap();
        assert!(bind(&path).is_err());
        assert_eq!(std::fs::read(&path).unwrap(), b"my notes");
        // neither is what a link points to
        std::fs::remove_file(&path).unwrap();
        let target = dir.join("precious");
        std::fs::write(&target, b"x").unwrap();
        std::os::unix::fs::symlink(&target, &path).unwrap();
        assert!(bind(&path).is_err());
        assert!(target.exists());
        std::fs::remove_file(&path).unwrap();
        // a socket nobody listens on is stale: replaced
        drop(UnixListener::bind(&path).unwrap());
        assert!(path.exists());
        assert!(bind(&path).is_ok());
        let _ = std::fs::remove_dir_all(&dir);
    }

    fn serve_with(limits: Limits, name: &str) -> (PathBuf, PathBuf) {
        let dir = scratch(name);
        let sock = dir.join("kalango").join("cast.sock");
        let listener = bind(&sock).unwrap();
        let d = Arc::new(Daemon::default().with_limits(limits));
        std::thread::spawn(move || d.serve(listener));
        (dir, sock)
    }

    fn read_reply(c: &UnixStream) -> Value {
        // a daemon that does not answer fails the test instead of hanging it
        c.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        let mut line = String::new();
        BufReader::new(c.try_clone().unwrap()).read_line(&mut line).unwrap();
        serde_json::from_str(&line).unwrap_or_else(|e| panic!("{e}: {line:?}"))
    }

    #[test]
    fn a_line_over_the_limit_is_refused_and_the_connection_closed() {
        let (dir, sock) = serve_with(Limits { line: 64, connections: 4, ..Limits::default() }, "line");
        // exactly at the limit is served (the content, without the newline)
        let ok = format!("{{\"id\":1,\"method\":\"record.status\"{}}}", " ".repeat(64 - 33));
        assert_eq!(ok.len(), 64);
        let mut c = UnixStream::connect(&sock).unwrap();
        writeln!(c, "{ok}").unwrap();
        assert_eq!(read_reply(&c)["result"]["recording"], false);
        // one byte more is refused
        let long = format!("{{\"id\":1,\"method\":\"record.status\"{}}}", " ".repeat(64 - 32));
        assert_eq!(long.len(), 65);
        // (one write: the server may refuse and close after the limit, before a newline written apart arrives; a
        // broken pipe on the bytes past the limit is that, as expected)
        let sent = c.write_all(format!("{long}\n").as_bytes());
        assert!(sent.as_ref().map_or_else(|e| e.kind() == std::io::ErrorKind::BrokenPipe, |_| true), "{sent:?}");
        assert_eq!(read_reply(&c)["error"]["code"], -32600);
        let mut rest = String::new();
        // closed: a clean end, or a reset when the server closes with the rest of the line unread
        assert!(c.read_to_string(&mut rest).map_or_else(|e| e.kind() == std::io::ErrorKind::ConnectionReset, |n| n == 0), "closed");
        // a line that never ends is cut at the limit, not buffered
        let mut c = UnixStream::connect(&sock).unwrap();
        let sent = c.write_all(&[b'a'; 4096]);
        assert!(sent.as_ref().map_or_else(|e| e.kind() == std::io::ErrorKind::BrokenPipe, |_| true), "{sent:?}");
        assert_eq!(read_reply(&c)["error"]["code"], -32600);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn connections_are_capped_and_freed() {
        let (dir, sock) = serve_with(Limits { connections: 2, ..Limits::default() }, "conns");
        let ping = |c: &mut UnixStream| {
            writeln!(c, r#"{{"id":1,"method":"record.status"}}"#).unwrap();
            read_reply(c)
        };
        let mut a = UnixStream::connect(&sock).unwrap();
        let mut b = UnixStream::connect(&sock).unwrap();
        assert_eq!(ping(&mut a)["result"]["recording"], false);
        assert_eq!(ping(&mut b)["result"]["recording"], false);
        // the third is told why and closed
        let mut c = UnixStream::connect(&sock).unwrap();
        let r = read_reply(&c);
        assert_eq!(r["error"]["code"], -32000, "{r}");
        let mut rest = String::new();
        assert_eq!(c.read_to_string(&mut rest).unwrap(), 0);
        // a slot is freed when a client leaves
        drop(a);
        let end = Instant::now() + Duration::from_secs(5);
        loop {
            let mut d = UnixStream::connect(&sock).unwrap();
            // still full: the daemon answers with the error and closes, maybe before this is written (EPIPE)
            let _ = writeln!(d, r#"{{"id":1,"method":"record.status"}}"#);
            if read_reply(&d).get("result").is_some() {
                break;
            }
            assert!(Instant::now() < end, "the slot was never freed");
            std::thread::sleep(Duration::from_millis(20));
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A fake connection: its context and the peer end where pushed events can be read.
    /// A process is its pid and its start time, read from the kernel; a name with spaces and parentheses does not
    /// confuse the reading.
    #[test]
    fn a_process_is_its_pid_and_start_time() {
        let me = process_identity(std::process::id()).expect("this process");
        assert_eq!(me.0, std::process::id());
        assert!(me.1 > 0);
        assert_eq!(process_identity(std::process::id()), Some(me), "the same every time");
        assert_eq!(process_identity(0), None);
        assert_eq!(process_identity(u32::MAX), None, "no such process");
        let stat = "4242 (a (b) c) S 1 2 3 4 5 6 7 8 9 10 11 12 13 14 15 16 17 18 777 19 20";
        assert_eq!(start_of(stat), Some(777));
        assert_eq!(start_of("4242 (x) S 1"), None, "cut short");
    }

    /// A connection `id` from a process of its own (pid 1000 + id).
    fn conn(id: u64, uid: u32) -> (ConnCtx, BufReader<UnixStream>) {
        conn_of(id, uid, Some((1000 + id as u32, 7)))
    }

    fn conn_of(id: u64, uid: u32, process: Option<(u32, u64)>) -> (ConnCtx, BufReader<UnixStream>) {
        let (a, b) = UnixStream::pair().unwrap();
        b.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        (ConnCtx { id, uid: Some(uid), process, out: Arc::new(Mutex::new(a)) }, BufReader::new(b))
    }

    /// The live's watcher in tests: it looks every 50 ms, and the app may go 400 ms without asking.
    const TEST_UNSEEN: Duration = Duration::from_millis(400);

    fn call_from(d: &Daemon, c: &ConnCtx, method: &str, params: Value) -> Value {
        d.handle_from(Some(c), &json!({"jsonrpc": "2.0", "id": 9, "method": method, "params": params}).to_string()).unwrap()
    }

    fn next_event(r: &mut BufReader<UnixStream>) -> Value {
        let mut line = String::new();
        r.read_line(&mut line).unwrap();
        let v: Value = serde_json::from_str(&line).unwrap_or_else(|e| panic!("{e}: {line:?}"));
        assert_eq!(v["method"], "event");
        assert!(v.get("id").is_none(), "events are notifications");
        v["params"].clone()
    }

    #[test]
    fn a_registered_handler_gets_the_code_and_the_terminal_stays_quiet() {
        let dir = scratch("handler");
        let (d, log) = daemon(Consent::Ask);
        let me = my_uid();
        let (ui, mut ui_in) = conn(1, me);
        let (other, _other_in) = conn(2, me);
        assert_eq!(call_from(&d, &ui, "consent.handler.register", json!({"secret": SECRET}))["result"]["registered"], true);
        assert_eq!(call_from(&d, &ui, "capabilities", json!({}))["result"]["consent_handler"], true);
        let params = start_params(&dir.join("a.mp4"));
        let r = d.handle_from(Some(&other), &json!({"jsonrpc": "2.0", "id": 1, "method": "record.start", "params": params}).to_string()).unwrap();
        assert_eq!(r["error"]["code"], CONSENT_REQUIRED, "{r}");
        let ev = next_event(&mut ui_in);
        assert_eq!(ev["type"], "consent_requested");
        let token = ev["token"].as_str().unwrap().to_string();
        assert!(ev["what"].as_str().unwrap().contains("\"a.mp4\""), "the exact description, escaped, reaches the UI");
        assert_eq!(ev["ttl_s"], 120);
        assert!(!r.to_string().contains(&token), "never to the client that asked");
        assert!(log.lock().unwrap().is_empty(), "the code is not printed on the terminal while a UI handles consent");
        // a client that is not the handler cannot approve or deny, even holding the code
        assert_eq!(call_from(&d, &other, "consent.approve", json!({"token": token}))["error"]["code"], NOT_HANDLER);
        assert_eq!(call_from(&d, &other, "consent.deny", json!({"token": token}))["error"]["code"], NOT_HANDLER);
        assert_eq!(approve(&d, &token)["error"]["code"], NOT_HANDLER, "nor can a request without a connection");
        // the handler can
        assert_eq!(call_from(&d, &ui, "consent.approve", json!({"token": token}))["result"]["approved"], true);
        let r = d.handle_from(Some(&other), &json!({"jsonrpc": "2.0", "id": 1, "method": "record.start", "params": params}).to_string()).unwrap();
        assert_ne!(r["error"]["code"], CONSENT_REQUIRED, "{r}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn denying_drops_the_request_and_the_next_start_asks_again() {
        let dir = scratch("deny");
        let (d, _log) = daemon(Consent::Ask);
        let (ui, mut ui_in) = conn(1, my_uid());
        call_from(&d, &ui, "consent.handler.register", json!({"secret": SECRET}));
        let params = start_params(&dir.join("a.mp4"));
        assert_eq!(start(&d, &params)["error"]["code"], CONSENT_REQUIRED);
        let token = next_event(&mut ui_in)["token"].as_str().unwrap().to_string();
        assert_eq!(call_from(&d, &ui, "consent.deny", json!({"token": token}))["result"]["denied"], true);
        assert_eq!(call_from(&d, &ui, "consent.approve", json!({"token": token}))["error"]["code"], -32002, "the denied code is dead");
        assert_eq!(start(&d, &params)["error"]["code"], CONSENT_REQUIRED);
        let again = next_event(&mut ui_in)["token"].as_str().unwrap().to_string();
        assert_ne!(again, token, "a fresh code");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn only_the_daemons_own_user_can_register_and_only_one_handler_at_a_time() {
        let (d, _log) = daemon(Consent::Ask);
        let me = my_uid();
        let (stranger, _s) = conn(1, me.wrapping_add(1));
        assert_eq!(call_from(&d, &stranger, "consent.handler.register", json!({"secret": SECRET}))["error"]["code"], NOT_HANDLER);
        let unknown = ConnCtx { uid: None, ..conn(3, me).0 };
        assert_eq!(call_from(&d, &unknown, "consent.handler.register", json!({"secret": SECRET}))["error"]["code"], NOT_HANDLER);
        assert_eq!(d.handle(r#"{"jsonrpc":"2.0","id":1,"method":"consent.handler.register"}"#).unwrap()["error"]["code"], NOT_HANDLER);
        assert_eq!(call_from(&d, &stranger, "capabilities", json!({}))["result"]["consent_handler"], false, "nothing registered");
        let (first, _f) = conn(4, me);
        let (second, _g) = conn(5, me);
        assert_eq!(call_from(&d, &first, "consent.handler.register", json!({"secret": SECRET}))["result"]["registered"], true);
        assert_eq!(
            call_from(&d, &second, "consent.handler.register", json!({"secret": SECRET}))["error"]["code"],
            NOT_HANDLER,
            "no hijacking a live handler"
        );
        assert_eq!(
            call_from(&d, &first, "consent.handler.register", json!({"secret": SECRET}))["result"]["registered"],
            true,
            "the same one may repeat"
        );
    }

    /// The app the person uses goes away (its connection closes: it was closed, crashed or killed): the live ends, since
    /// nothing shows it any more; another program's connection closing does not end it.
    /// A live the app stopped by hand is over: the watcher leaves it be (no second stop, no reason that it froze), however
    /// long nothing asks about it afterwards.
    #[test]
    fn a_live_stopped_by_hand_is_not_ended_again() {
        let live_stops = Arc::new(AtomicUsize::new(0));
        let fake = Fake { path: "/home/me/Videos/l.mp4".into(), live_stops: live_stops.clone(), ..Fake::default() };
        let (d, _log) = slow_daemon(Duration::ZERO, fake, Arc::default());
        let d = Arc::new(Arc::try_unwrap(d).ok().expect("one owner").with_handler_secret(SECRET.into()));
        let (ui, _ui_in) = conn(1, my_uid());
        assert!(call_from(&d, &ui, "consent.handler.register", json!({"secret": SECRET})).get("error").is_none());
        assert!(call(&d, "record.start", start_params(Path::new("/home/me/Videos/l.mp4"))).get("error").is_none());
        let dest = json!({"destinations": [{"name": "YouTube", "url": "rtmp://a.example/live2", "key": "k"}]});
        assert!(call_from(&d, &ui, "live.start", dest).get("error").is_none());
        assert!(call_from(&d, &ui, "live.stop", json!({})).get("error").is_none());
        assert_eq!(live_stops.load(Ordering::SeqCst), 1);
        std::thread::sleep(TEST_UNSEEN * 3);
        assert_eq!(live_stops.load(Ordering::SeqCst), 1, "not stopped again");
        assert!(call(&d, "live.status", json!({}))["result"]["ended"].is_null(), "no reason: it was stopped by hand");
    }

    /// After a stop, the status says what the last recording covered (its file, who it is, its last stretch until the
    /// stop and its media time then): the captions place what was said up to the stop in it.
    #[test]
    fn the_status_after_a_stop_says_what_the_last_recording_covered() {
        let fake = Fake { path: "/home/me/Videos/l.mp4".into(), ..Fake::default() };
        let (d, _log) = slow_daemon(Duration::ZERO, fake, Arc::default());
        assert!(call(&d, "record.status", json!({}))["result"].get("last").is_none(), "nothing recorded yet");
        assert!(call(&d, "record.start", start_params(Path::new("/home/me/Videos/l.mp4"))).get("error").is_none());
        assert!(call(&d, "record.status", json!({}))["result"].get("last").is_none(), "recording: its own status");
        let before = cast_core::clock::monotonic_ns();
        assert!(call(&d, "record.stop", json!({})).get("error").is_none());
        let last = call(&d, "record.status", json!({}))["result"]["last"].clone();
        assert_eq!(last["path"], "/home/me/Videos/l.mp4");
        let until = last["until_ns"].as_u64().unwrap();
        assert!(until >= before && until <= cast_core::clock::monotonic_ns(), "the stop's moment");
        assert!(last["media_s"].is_number() && last["since_ns"].is_number() && last["origin_ns"].is_number(), "{last}");
    }

    #[test]
    fn the_live_ends_when_the_persons_app_goes_away() {
        let live_stops = Arc::new(AtomicUsize::new(0));
        let fake = Fake { path: "/home/me/Videos/l.mp4".into(), live_stops: live_stops.clone(), ..Fake::default() };
        let (d, _log) = slow_daemon(Duration::ZERO, fake, Arc::default());
        let d = Arc::try_unwrap(d).ok().expect("one owner").with_handler_secret(SECRET.into());
        let (ui, _ui_in) = conn(1, my_uid());
        assert!(call_from(&d, &ui, "consent.handler.register", json!({"secret": SECRET})).get("error").is_none());
        assert!(call(&d, "record.start", start_params(Path::new("/home/me/Videos/l.mp4"))).get("error").is_none());
        let dest = json!({"destinations": [{"name": "YouTube", "url": "rtmp://a.example/live2", "key": "k"}]});
        assert!(call_from(&d, &ui, "live.start", dest).get("error").is_none());
        d.connection_closed(9);
        assert_eq!(live_stops.load(Ordering::SeqCst), 0, "another connection");
        assert!(call(&d, "live.status", json!({}))["result"]["ended"].is_null());
        d.connection_closed(1);
        assert_eq!(live_stops.load(Ordering::SeqCst), 1, "the person's app is gone: the live ends");
        assert_eq!(
            call(&d, "live.status", json!({}))["result"]["ended"],
            tr("The live ended: Kalango Cast closed, so nothing showed it any more"),
            "and says why"
        );
    }

    /// The person's app lost as the consent handler in any way — an event it could not take (its socket broken) as well
    /// as its connection closing — is the app gone for the live it started: the live ends and its status says why.
    #[test]
    fn a_handler_that_cannot_take_an_event_is_the_app_gone() {
        let live_stops = Arc::new(AtomicUsize::new(0));
        let fake = Fake { path: "/home/me/Videos/l.mp4".into(), live_stops: live_stops.clone(), ..Fake::default() };
        let (d, _log) = slow_daemon(Duration::ZERO, fake, Arc::default());
        let d = Arc::new(Arc::try_unwrap(d).ok().expect("one owner").with_handler_secret(SECRET.into()));
        let (ui, ui_in) = conn(1, my_uid());
        assert!(call_from(&d, &ui, "consent.handler.register", json!({"secret": SECRET})).get("error").is_none());
        assert!(call(&d, "record.start", start_params(Path::new("/home/me/Videos/l.mp4"))).get("error").is_none());
        let dest = json!({"destinations": [{"name": "YouTube", "url": "rtmp://a.example/live2", "key": "k"}]});
        assert!(call_from(&d, &ui, "live.start", dest).get("error").is_none());
        // the app's end of its connection goes away: the next event cannot be sent, and the handler is dropped
        drop(ui_in);
        d.core.emit(Event::RecordingStarted { path: "/home/me/Videos/l.mp4".into() });
        assert!(lock(&d.core.handler).is_none(), "(the handler is dropped, as before)");
        // then its connection closes: the live it started ends now (it used to go on: the handler was already gone)
        d.connection_closed(1);
        let end = Instant::now() + Duration::from_secs(3);
        while live_stops.load(Ordering::SeqCst) == 0 && Instant::now() < end {
            std::thread::sleep(Duration::from_millis(20));
        }
        assert_eq!(live_stops.load(Ordering::SeqCst), 1, "the person's app is gone: the live ends");
        assert!(call(&d, "live.status", json!({}))["result"]["ended"].is_string(), "and says why");
    }

    /// A handler dropped for an event it could not take, whose connection never closes and which stops asking: the
    /// watcher still ends the live it started (it used to need a registered handler).
    #[test]
    fn a_lost_handler_that_goes_silent_ends_its_live() {
        let live_stops = Arc::new(AtomicUsize::new(0));
        let fake = Fake { path: "/home/me/Videos/l.mp4".into(), live_stops: live_stops.clone(), ..Fake::default() };
        let (d, _log) = slow_daemon(Duration::ZERO, fake, Arc::default());
        let d = Arc::new(Arc::try_unwrap(d).ok().expect("one owner").with_handler_secret(SECRET.into()));
        let (ui, ui_in) = conn(1, my_uid());
        assert!(call_from(&d, &ui, "consent.handler.register", json!({"secret": SECRET})).get("error").is_none());
        assert!(call(&d, "record.start", start_params(Path::new("/home/me/Videos/l.mp4"))).get("error").is_none());
        let dest = json!({"destinations": [{"name": "YouTube", "url": "rtmp://a.example/live2", "key": "k"}]});
        assert!(call_from(&d, &ui, "live.start", dest).get("error").is_none());
        drop(ui_in);
        d.core.emit(Event::RecordingStarted { path: "/home/me/Videos/l.mp4".into() });
        assert!(lock(&d.core.handler).is_none());
        let end = Instant::now() + Duration::from_secs(5);
        while live_stops.load(Ordering::SeqCst) == 0 && Instant::now() < end {
            std::thread::sleep(Duration::from_millis(50));
        }
        assert_eq!(live_stops.load(Ordering::SeqCst), 1, "nothing shows it: it ended");
        assert!(call(&d, "live.status", json!({}))["result"]["ended"].is_string());
    }

    /// A live the person's app stops asking about (it froze, its connections still open) ends and its status says why,
    /// even while another program keeps asking (that says nothing of what the person sees). The app asks each question
    /// on a connection of its own: any connection of its process (the kernel's pid and the process's start time)
    /// keeps the live on; the same pid in another process (used again later) does not.
    #[test]
    fn a_live_nothing_shows_ends() {
        let live_stops = Arc::new(AtomicUsize::new(0));
        let fake = Fake { path: "/home/me/Videos/l.mp4".into(), live_stops: live_stops.clone(), ..Fake::default() };
        let (d, log) = slow_daemon(Duration::ZERO, fake, Arc::default());
        let d = Arc::new(Arc::try_unwrap(d).ok().expect("one owner").with_handler_secret(SECRET.into()));
        let app = Some((4242, 99));
        let (ui, _ui_in) = conn_of(1, my_uid(), app);
        let (question, _q) = conn_of(5, my_uid(), app);
        let (other, _other_in) = conn(2, my_uid());
        let (same_pid_later, _l) = conn_of(6, my_uid(), Some((4242, 100)));
        assert!(call_from(&d, &ui, "consent.handler.register", json!({"secret": SECRET})).get("error").is_none());
        assert!(call(&d, "record.start", start_params(Path::new("/home/me/Videos/l.mp4"))).get("error").is_none());
        let dest = json!({"destinations": [{"name": "YouTube", "url": "rtmp://a.example/live2", "key": "k"}]});
        assert!(call_from(&d, &ui, "live.start", dest.clone()).get("error").is_none());
        // the app asks every 100 ms, each time on a new connection: it goes on
        for _ in 0..10 {
            std::thread::sleep(Duration::from_millis(100));
            call_from(&d, &question, "live.status", json!({}));
        }
        assert_eq!(live_stops.load(Ordering::SeqCst), 0, "the app is alive: the live goes on");
        assert!(call_from(&d, &question, "live.status", json!({}))["result"]["ended"].is_null());
        // the app stops asking; another program, a call with no connection and the same pid in another process ask
        // every 100 ms: it ends
        let end = Instant::now() + Duration::from_secs(3);
        while live_stops.load(Ordering::SeqCst) == 0 && Instant::now() < end {
            std::thread::sleep(Duration::from_millis(100));
            call_from(&d, &other, "live.status", json!({}));
            call_from(&d, &same_pid_later, "live.status", json!({}));
            call(&d, "live.status", json!({}));
        }
        assert_eq!(live_stops.load(Ordering::SeqCst), 1, "nothing shows it: it ended");
        let why = trf(
            "The live ended: Kalango Cast stopped showing it (it did not ask about it for {s} s; it may have frozen)",
            &[("s", TEST_UNSEEN.as_secs().to_string())],
        );
        assert_eq!(call(&d, "live.status", json!({}))["result"]["ended"], why, "its status says why");
        let told = log.lock().unwrap().iter().any(|e| matches!(e, Event::LiveEnded { why: w } if *w == why));
        assert!(told, "and the terminal and the app are told");
        // a new live is not explained by the last one's end
        assert!(call_from(&d, &ui, "live.start", dest).get("error").is_none());
        assert!(call(&d, "live.status", json!({}))["result"]["ended"].is_null());
    }

    /// A live a script started (under Allow) while the person's app is open is the script's: the app does not show
    /// it (it did not start it), so neither its silence nor its closing ends it.
    #[test]
    fn a_live_a_script_started_goes_on_with_the_app_open() {
        let live_stops = Arc::new(AtomicUsize::new(0));
        let fake = Fake { path: "/home/me/Videos/l.mp4".into(), live_stops: live_stops.clone(), ..Fake::default() };
        let (d, _log) = slow_daemon(Duration::ZERO, fake, Arc::default());
        let d = Arc::new(Arc::try_unwrap(d).ok().expect("one owner").with_handler_secret(SECRET.into()));
        let (ui, _ui_in) = conn(1, my_uid());
        let (script, _s) = conn(2, my_uid());
        assert!(call_from(&d, &ui, "consent.handler.register", json!({"secret": SECRET})).get("error").is_none());
        assert!(call_from(&d, &script, "record.start", start_params(Path::new("/home/me/Videos/l.mp4"))).get("error").is_none());
        let dest = json!({"destinations": [{"name": "YouTube", "url": "rtmp://a.example/live2", "key": "k"}]});
        assert!(call_from(&d, &script, "live.start", dest.clone()).get("error").is_none());
        std::thread::sleep(TEST_UNSEEN * 3);
        assert_eq!(live_stops.load(Ordering::SeqCst), 0, "the app never asked about it: the script's live goes on");
        d.connection_closed(1);
        assert_eq!(live_stops.load(Ordering::SeqCst), 0, "the app closing does not end it either");
        // the app starting one itself makes it the app's again
        assert!(call_from(&d, &script, "live.stop", json!({})).get("error").is_none());
        let (ui2, _u2) = conn(3, my_uid());
        assert!(call_from(&d, &ui2, "consent.handler.register", json!({"secret": SECRET})).get("error").is_none());
        assert!(call_from(&d, &ui2, "live.start", dest).get("error").is_none());
        let end = Instant::now() + Duration::from_secs(3);
        while live_stops.load(Ordering::SeqCst) < 2 && Instant::now() < end {
            std::thread::sleep(Duration::from_millis(20));
        }
        assert_eq!(live_stops.load(Ordering::SeqCst), 2, "the app's own live, never asked about, ends");
    }

    /// A process the kernel did not name (no pid) is nobody: it never renews the app's live, even when the app's own
    /// process is unknown too. The watcher's times are 2 s and 15 s unless changed.
    #[test]
    fn an_unknown_process_never_renews_the_live_and_its_watch_times_are_set() {
        assert_eq!(Daemon::default().core.live_watch, (Duration::from_secs(2), Duration::from_secs(15)));
        let live_stops = Arc::new(AtomicUsize::new(0));
        let fake = Fake { path: "/home/me/Videos/l.mp4".into(), live_stops: live_stops.clone(), ..Fake::default() };
        let (d, _log) = slow_daemon(Duration::ZERO, fake, Arc::default());
        let d = Arc::new(Arc::try_unwrap(d).ok().expect("one owner").with_handler_secret(SECRET.into()));
        let (ui, _ui_in) = conn_of(1, my_uid(), None);
        let (nobody, _n) = conn_of(2, my_uid(), None);
        assert!(call_from(&d, &ui, "consent.handler.register", json!({"secret": SECRET})).get("error").is_none());
        assert!(call(&d, "record.start", start_params(Path::new("/home/me/Videos/l.mp4"))).get("error").is_none());
        let dest = json!({"destinations": [{"name": "YouTube", "url": "rtmp://a.example/live2", "key": "k"}]});
        assert!(call_from(&d, &ui, "live.start", dest).get("error").is_none());
        // it ends once the app went the unseen time without asking (400 ms here), not much later
        let (t0, end) = (Instant::now(), Instant::now() + TEST_UNSEEN * 4);
        while live_stops.load(Ordering::SeqCst) == 0 && Instant::now() < end {
            std::thread::sleep(Duration::from_millis(100));
            call_from(&d, &nobody, "live.status", json!({}));
        }
        assert_eq!(live_stops.load(Ordering::SeqCst), 1, "an unknown process asking keeps nothing on ({:?})", t0.elapsed());
    }

    /// Without the person's app (the terminal, or a script the person allowed), nothing is expected to ask about the
    /// live: it goes on however long nobody asks.
    #[test]
    fn without_the_persons_app_a_live_goes_on() {
        let live_stops = Arc::new(AtomicUsize::new(0));
        let fake = Fake { path: "/home/me/Videos/l.mp4".into(), live_stops: live_stops.clone(), ..Fake::default() };
        let (d, _log) = slow_daemon(Duration::ZERO, fake, Arc::default());
        assert!(call(&d, "record.start", start_params(Path::new("/home/me/Videos/l.mp4"))).get("error").is_none());
        let dest = json!({"destinations": [{"name": "YouTube", "url": "rtmp://a.example/live2", "key": "k"}]});
        assert!(call(&d, "live.start", dest).get("error").is_none());
        assert!(d.core.watching.load(Ordering::Acquire), "watched all the same");
        // three times as long as the app may go without asking, many looks of the watcher
        std::thread::sleep(TEST_UNSEEN * 3);
        assert_eq!(live_stops.load(Ordering::SeqCst), 0, "no app: the live goes on");
        assert_eq!(call(&d, "live.status", json!({}))["result"]["live"][0]["state"], "live");
    }

    /// A live started just as the watcher of the one before ends (it saw that live over) is watched all the same: the
    /// watcher is off before a start can find it on, or the start comes first and the watcher sees the new live.
    #[test]
    fn a_live_started_as_the_last_watcher_ends_is_watched() {
        let live_stops = Arc::new(AtomicUsize::new(0));
        let fake = Fake { path: "/home/me/Videos/l.mp4".into(), live_stops: live_stops.clone(), ..Fake::default() };
        let (d, _log) = slow_daemon(Duration::ZERO, fake, Arc::default());
        let d = Arc::new(Arc::try_unwrap(d).ok().expect("one owner").with_handler_secret(SECRET.into()));
        let (ui, _ui_in) = conn(1, my_uid());
        assert!(call_from(&d, &ui, "consent.handler.register", json!({"secret": SECRET})).get("error").is_none());
        assert!(call(&d, "record.start", start_params(Path::new("/home/me/Videos/l.mp4"))).get("error").is_none());
        let dest = json!({"destinations": [{"name": "YouTube", "url": "rtmp://a.example/live2", "key": "k"}]});
        assert!(call_from(&d, &ui, "live.start", dest.clone()).get("error").is_none());
        // the first watcher, ending, says so and lingers there: the new live's start comes right then
        let (ending_tx, ending_rx) = std::sync::mpsc::channel();
        let first = AtomicBool::new(true);
        *lock(&d.core.watch_exit) = Some(Box::new(move || {
            if first.swap(false, Ordering::SeqCst) {
                let _ = ending_tx.send(());
                std::thread::sleep(Duration::from_millis(300));
            }
        }));
        assert!(call_from(&d, &ui, "live.stop", json!({})).get("error").is_none());
        ending_rx.recv_timeout(Duration::from_secs(3)).expect("the first watcher saw its live over");
        let (d2, ui2) = (d.clone(), conn(1, my_uid()).0);
        let started = std::thread::spawn(move || call_from(&d2, &ui2, "live.start", dest));
        assert!(started.join().unwrap().get("error").is_none());
        // the app no longer asks: the new live, watched, ends
        let end = Instant::now() + Duration::from_secs(3);
        while live_stops.load(Ordering::SeqCst) < 2 && Instant::now() < end {
            std::thread::sleep(Duration::from_millis(20));
        }
        assert_eq!(live_stops.load(Ordering::SeqCst), 2, "the first stopped by hand, the second by its watcher");
    }

    /// A mark that names the recording's start is refused for a new recording at the same name.
    #[test]
    fn a_mark_for_an_earlier_recording_at_the_same_name_is_refused() {
        let marks = Arc::new(Mutex::new(Vec::new()));
        let fake = Fake { path: "/home/me/Videos/m.mp4".into(), marks: marks.clone(), ..Fake::default() };
        let (d, _log) = slow_daemon(Duration::ZERO, fake, Arc::default());
        assert!(call(&d, "record.start", start_params(Path::new("/home/me/Videos/m.mp4"))).get("error").is_none());
        let old = call(&d, "record.mark", json!({"label": "Velho", "at_s": 1.0, "path": "/home/me/Videos/m.mp4", "origin_ns": 12345}));
        assert!(old["error"].is_object(), "{old}");
        assert!(marks.lock().unwrap().is_empty());
        let now = call(&d, "record.mark", json!({"label": "Agora", "at_s": 1.0, "path": "/home/me/Videos/m.mp4", "origin_ns": 0}));
        assert!(now.get("result").is_some(), "the recording's own start: {now}");
    }

    /// Undoing a chapter that names another recording (one that is over) is refused and undoes nothing here.
    #[test]
    fn undoing_a_chapter_of_another_recording_is_refused() {
        let unmarks = Arc::new(Mutex::new(Vec::new()));
        let fake = Fake { path: "/home/me/Videos/b.mp4".into(), unmarks: unmarks.clone(), ..Fake::default() };
        let (d, _log) = slow_daemon(Duration::ZERO, fake, Arc::default());
        assert!(call(&d, "record.start", start_params(Path::new("/home/me/Videos/b.mp4"))).get("error").is_none());
        let other = call(&d, "record.unmark", json!({"at_s": 12.5, "label": "Pão", "path": "/home/me/Videos/a.mp4"}));
        assert_eq!(other["error"]["message"], tr("That recording is over: nothing was changed in this one"), "{other}");
        assert!(unmarks.lock().unwrap().is_empty(), "nothing undone");
        let same = call(&d, "record.unmark", json!({"at_s": 12.5, "label": "Pão", "path": "/home/me/Videos/b.mp4"}));
        assert_eq!(same["result"]["removed"], true, "{same}");
        assert_eq!(*unmarks.lock().unwrap(), vec![(12.5, "Pão".to_string())]);
    }

    #[test]
    fn without_a_handler_or_after_it_leaves_the_terminal_gets_the_code() {
        let dir = scratch("fallback");
        let (d, log) = daemon(Consent::Ask);
        let params = start_params(&dir.join("a.mp4"));
        assert_eq!(start(&d, &params)["error"]["code"], CONSENT_REQUIRED);
        let t1 = token_of(&log);
        assert_eq!(approve(&d, &t1)["result"]["approved"], true, "terminal flow unchanged: whoever holds the code");
        // a handler that registers and then goes away (its connection closes): back to the terminal
        let (ui, ui_in) = conn(1, my_uid());
        call_from(&d, &ui, "consent.handler.register", json!({"secret": SECRET}));
        d.connection_closed(1);
        drop(ui_in);
        let b = start_params(&dir.join("b.mp4"));
        assert_eq!(start(&d, &b)["error"]["code"], CONSENT_REQUIRED);
        assert_eq!(log.lock().unwrap().len(), 2);
        assert_ne!(token_of(&log), t1);
        // a handler whose connection is dead without being closed is dropped on the first push
        let (ui2, ui2_in) = conn(2, my_uid());
        call_from(&d, &ui2, "consent.handler.register", json!({"secret": SECRET}));
        drop(ui2_in);
        let c = start_params(&dir.join("c.mp4"));
        assert_eq!(start(&d, &c)["error"]["code"], CONSENT_REQUIRED);
        assert_eq!(log.lock().unwrap().len(), 4, "the dead handler did not swallow the code (the replaced request b is announced too)");
        assert!(matches!(log.lock().unwrap().last(), Some(Event::ConsentRequested { .. })));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_request_held_before_the_ui_registered_is_handed_over() {
        let dir = scratch("late");
        let (d, log) = daemon(Consent::Ask);
        assert_eq!(start(&d, &start_params(&dir.join("a.mp4")))["error"]["code"], CONSENT_REQUIRED);
        let token = token_of(&log);
        let (ui, mut ui_in) = conn(1, my_uid());
        call_from(&d, &ui, "consent.handler.register", json!({"secret": SECRET}));
        let ev = next_event(&mut ui_in);
        assert_eq!(ev["token"], token.as_str());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn the_handler_works_over_the_real_socket_and_lifecycle_events_follow() {
        let dir = scratch("handler-sock");
        let sock = dir.join("kalango").join("cast.sock");
        let listener = bind(&sock).unwrap();
        let d = Arc::new(daemon(Consent::Ask).0);
        let d2 = d.clone();
        std::thread::spawn(move || d2.serve(listener));
        let mut ui = UnixStream::connect(&sock).unwrap();
        ui.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        let mut ui_in = BufReader::new(ui.try_clone().unwrap());
        writeln!(ui, "{}", json!({"jsonrpc":"2.0","id":1,"method":"consent.handler.register","params":{"secret": SECRET}})).unwrap();
        let mut line = String::new();
        ui_in.read_line(&mut line).unwrap();
        assert!(line.contains("registered"), "{line}");
        let params = start_params(&dir.join("a.mp4"));
        let r = request(&sock, "record.start", params.clone()).unwrap();
        assert_eq!(r["error"]["code"], CONSENT_REQUIRED);
        let ev = next_event(&mut ui_in);
        let token = ev["token"].as_str().unwrap().to_string();
        // another connection of the same user holding the code still cannot approve
        let r = request(&sock, "consent.approve", json!({"token": token})).unwrap();
        assert_eq!(r["error"]["code"], NOT_HANDLER, "{r}");
        writeln!(ui, "{}", json!({"jsonrpc":"2.0","id":2,"method":"consent.approve","params":{"token":token}})).unwrap();
        line.clear();
        ui_in.read_line(&mut line).unwrap();
        assert!(line.contains("approved"), "{line}");
        // the approved start reaches the engine (and fails on the missing bus: a failed start is no event)
        let r = request(&sock, "record.start", params).unwrap();
        assert_ne!(r["error"]["code"], CONSENT_REQUIRED, "{r}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    // ---- authenticated registration -------------------------------------------------------------------------

    const SECRET: &str = "0123456789abcdef0123456789abcdef";

    /// A daemon the app spawned: it holds a secret, and no development mode.
    fn spawned_daemon() -> (Daemon, Arc<Mutex<Vec<Event>>>) {
        let log = Arc::new(Mutex::new(Vec::new()));
        let l2 = log.clone();
        let d = Daemon::with_bus(Some("unix:path=/nonexistent/kalango-cast-test-bus".into()))
            .with_handler_secret(SECRET.into())
            .with_hook(Box::new(move |e| l2.lock().unwrap().push(e.clone())));
        (d, log)
    }

    fn reg(d: &Daemon, c: &ConnCtx, secret: Option<&str>) -> Value {
        let params = secret.map(|s| json!({"secret": s})).unwrap_or(json!({}));
        call_from(d, c, "consent.handler.register", params)
    }

    #[test]
    fn a_rogue_client_that_registers_first_gets_nothing_and_cannot_approve() {
        let dir = scratch("rogue");
        let (d, log) = spawned_daemon();
        let me = my_uid();
        let (rogue, mut rogue_in) = conn(1, me);
        // no secret, a wrong secret, an empty one: all refused, and the daemon is not a "handler" afterwards
        assert_eq!(reg(&d, &rogue, None)["error"]["code"], NOT_HANDLER);
        assert_eq!(reg(&d, &rogue, Some("wrong"))["error"]["code"], NOT_HANDLER);
        assert_eq!(reg(&d, &rogue, Some(""))["error"]["code"], NOT_HANDLER);
        assert_eq!(reg(&d, &rogue, Some("0123456789abcdef0123456789abcdeX"))["error"]["code"], NOT_HANDLER, "one wrong byte");
        assert_eq!(call_from(&d, &rogue, "capabilities", json!({}))["result"]["consent_handler"], false);
        // a request is held: the code goes to the terminal (not silenced), never to the rogue
        let params = start_params(&dir.join("a.mp4"));
        assert_eq!(start(&d, &params)["error"]["code"], CONSENT_REQUIRED);
        let token = token_of(&log);
        rogue.out.lock().unwrap().set_nonblocking(true).unwrap();
        rogue_in.get_ref().set_nonblocking(true).unwrap();
        let mut line = String::new();
        assert!(rogue_in.read_line(&mut line).is_err() || line.is_empty(), "nothing was pushed to the rogue: {line:?}");
        // the rogue cannot approve or deny with the code it somehow got; the terminal flow still works
        assert!(
            call_from(&d, &rogue, "consent.approve", json!({"token": token}))["result"]["approved"] == true,
            "no handler: the code is the credential, as on the terminal"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn the_app_with_the_secret_registers_and_a_rogue_cannot_take_over_afterwards() {
        let (d, _log) = spawned_daemon();
        let me = my_uid();
        let (rogue, _r) = conn(1, me);
        let (app, mut app_in) = conn(2, me);
        // the rogue came first and failed; the app then registers with the secret
        assert_eq!(reg(&d, &rogue, Some("nope"))["error"]["code"], NOT_HANDLER);
        assert_eq!(reg(&d, &app, Some(SECRET))["result"]["registered"], true);
        // a second registration is refused even with the right secret (one handler at a time)
        assert_eq!(reg(&d, &rogue, Some(SECRET))["error"]["code"], NOT_HANDLER);
        let dir = scratch("secret-app");
        assert_eq!(start(&d, &start_params(&dir.join("a.mp4")))["error"]["code"], CONSENT_REQUIRED);
        let ev = next_event(&mut app_in);
        let token = ev["token"].as_str().unwrap().to_string();
        assert_eq!(call_from(&d, &rogue, "consent.approve", json!({"token": token}))["error"]["code"], NOT_HANDLER);
        assert_eq!(call_from(&d, &app, "consent.approve", json!({"token": token}))["result"]["approved"], true);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn the_secret_is_never_in_replies_or_events() {
        let (d, _log) = spawned_daemon();
        let (app, _a) = conn(1, my_uid());
        let r = reg(&d, &app, Some(SECRET));
        assert!(!r.to_string().contains(SECRET));
        assert!(!call_from(&d, &app, "capabilities", json!({})).to_string().contains(SECRET));
        let (bad, _b) = conn(2, my_uid());
        assert!(!reg(&d, &bad, Some("x")).to_string().contains(SECRET));
    }

    #[test]
    fn a_daemon_without_a_secret_has_no_handler_whatever_the_peer_presents_or_runs() {
        let log = Arc::new(Mutex::new(Vec::new()));
        let l2 = log.clone();
        // started by systemd or by hand: nobody gave it a secret, so nobody can be its handler
        let d = Daemon::with_bus(Some("unix:path=/nonexistent/kalango-cast-test-bus".into()))
            .with_hook(Box::new(move |e| l2.lock().unwrap().push(e.clone())));
        let (c, _c_in) = conn(1, my_uid());
        assert_eq!(reg(&d, &c, None)["error"]["code"], NOT_HANDLER);
        assert_eq!(reg(&d, &c, Some(SECRET))["error"]["code"], NOT_HANDLER);
        let dir = scratch("unspawned");
        assert_eq!(start(&d, &start_params(&dir.join("a.mp4")))["error"]["code"], CONSENT_REQUIRED);
        assert_eq!(log.lock().unwrap().len(), 1, "the terminal notice stands");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn the_daemon_says_ready_first_and_the_secret_is_read_after_it() {
        use std::os::fd::IntoRawFd;
        let (daemon_end, app_end) = UnixStream::pair().unwrap();
        let fd = daemon_end.into_raw_fd();
        let t = std::thread::spawn(move || receive_secret(fd, Duration::from_secs(5)));
        let mut app_end = app_end;
        app_end.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        // the app waits for the ready byte; only then does the secret exist on the wire
        let mut b = [0u8; 1];
        app_end.read_exact(&mut b).unwrap();
        assert_eq!(b[0], READY);
        app_end.write_all(SECRET.as_bytes()).unwrap();
        app_end.shutdown(std::net::Shutdown::Write).unwrap();
        assert_eq!(t.join().unwrap().unwrap(), SECRET);
    }

    #[test]
    fn a_missing_short_or_endless_secret_is_an_error_and_the_wait_is_bounded() {
        use std::os::fd::IntoRawFd;
        // the app never answers: the daemon gives up
        let (d, _app) = UnixStream::pair().unwrap();
        let start = Instant::now();
        assert!(receive_secret(d.into_raw_fd(), Duration::from_millis(200)).is_err());
        assert!(start.elapsed() < Duration::from_secs(3));
        // too short
        let (d, mut app) = UnixStream::pair().unwrap();
        app.write_all(b"short").unwrap();
        drop(app);
        assert!(receive_secret(d.into_raw_fd(), Duration::from_secs(1)).is_err());
        // too long (never ends)
        let (d, mut app) = UnixStream::pair().unwrap();
        app.write_all(&[b'a'; 300]).unwrap();
        assert!(receive_secret(d.into_raw_fd(), Duration::from_secs(1)).is_err());
        let mut buf = *b"secret!!";
        zeroize(&mut buf);
        assert_eq!(buf, [0u8; 8]);
        assert!(ct_eq(b"abc", b"abc"));
        assert!(!ct_eq(b"abc", b"abd"));
        assert!(!ct_eq(b"abc", b"ab"));
    }

    #[test]
    fn a_handler_that_dies_falls_back_to_the_terminal_even_with_a_secret() {
        let dir = scratch("secret-death");
        let (d, log) = spawned_daemon();
        let (app, app_in) = conn(1, my_uid());
        assert_eq!(reg(&d, &app, Some(SECRET))["result"]["registered"], true);
        d.connection_closed(1);
        drop(app_in);
        assert_eq!(start(&d, &start_params(&dir.join("a.mp4")))["error"]["code"], CONSENT_REQUIRED);
        assert_eq!(log.lock().unwrap().len(), 1, "the terminal has the code again");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn the_error_and_the_pushed_request_carry_the_same_id_so_a_ui_can_tell_whose_it_is() {
        let dir = scratch("request-id");
        let (d, _log) = daemon(Consent::Ask);
        let (ui, mut ui_in) = conn(1, my_uid());
        call_from(&d, &ui, "consent.handler.register", json!({"secret": SECRET}));
        let r = start(&d, &start_params(&dir.join("a.mp4")));
        let ev = next_event(&mut ui_in);
        assert_eq!(r["error"]["code"], CONSENT_REQUIRED);
        assert_eq!(r["error"]["message"], "consent_required");
        let id = r["error"]["data"]["request_id"].as_str().unwrap();
        assert_eq!(id.len(), 16);
        assert_eq!(ev["request_id"], id);
        assert!(!r.to_string().contains(ev["token"].as_str().unwrap()), "the id is not the code");
        // asking again for the same thing: same id, no new event
        let again = start(&d, &start_params(&dir.join("a.mp4")));
        assert_eq!(again["error"]["data"]["request_id"], id);
        // a different request has a different id
        let other = start(&d, &start_params(&dir.join("b.mp4")));
        assert_ne!(other["error"]["data"]["request_id"], id);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn replacing_a_held_request_is_announced_not_silent() {
        let dir = scratch("superseded");
        let (d, log) = daemon(Consent::Ask);
        let (ui, mut ui_in) = conn(1, my_uid());
        call_from(&d, &ui, "consent.handler.register", json!({"secret": SECRET}));
        start(&d, &start_params(&dir.join("a.mp4")));
        let first = next_event(&mut ui_in);
        let r = start(&d, &start_params(&dir.join("b.mp4")));
        let gone = next_event(&mut ui_in);
        assert_eq!(gone["type"], "consent_superseded");
        assert_eq!(gone["request_id"], first["request_id"]);
        let second = next_event(&mut ui_in);
        assert_eq!(second["type"], "consent_requested");
        assert_eq!(second["request_id"], r["error"]["data"]["request_id"]);
        // the dead request's code no longer approves
        let old = first["token"].as_str().unwrap();
        assert_eq!(call_from(&d, &ui, "consent.approve", json!({"token": old}))["error"]["code"], -32002);
        assert!(log.lock().unwrap().is_empty(), "with a handler the terminal hears nothing");
        // without a handler the terminal is told too
        let (d2, log2) = daemon(Consent::Ask);
        start(&d2, &start_params(&dir.join("a.mp4")));
        start(&d2, &start_params(&dir.join("b.mp4")));
        let l = log2.lock().unwrap();
        assert!(matches!(l[1], Event::ConsentSuperseded { .. }), "{l:?}");
        assert_eq!(l.len(), 3);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
