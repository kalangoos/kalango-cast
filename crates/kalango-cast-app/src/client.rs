//! The app's side of `kalango-castd`'s JSON-RPC socket: one-shot calls (a connection each, with time limits) and the
//! long-lived event connection, which registers the app as the daemon's consent handler and turns the daemon's
//! pushed notifications into model messages.

use std::io::{BufRead, BufReader, Write};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Condvar, Mutex, OnceLock};
use std::time::{Duration, Instant};

use async_channel::Sender;
use serde_json::{json, Value};

use cast_core::tr;

use crate::model::{ConsentRequest, Msg, RequestFacts};

/// Why a call failed.
#[derive(Clone, Debug, PartialEq)]
pub enum CallError {
    /// The socket could not be reached, or the connection broke (the service is not there).
    Transport(String),
    /// The service is there (it took the connection) but did not answer in time: frozen or very slow, never taken for
    /// a service that stopped (a recording it holds goes on).
    Silent(String),
    /// The service answered with a JSON-RPC error (a request held for the person names itself and says how long it
    /// stays valid).
    Rpc { code: i64, message: String, request_id: Option<String>, expires_in: Option<Duration>, clip: Option<u64> },
    /// Another process is at the socket, not the service the app talks to: nothing was sent to it, and nothing it
    /// would say is believed.
    Impostor(String),
}

impl CallError {
    pub fn message(&self) -> String {
        match self {
            CallError::Transport(m) | CallError::Silent(m) | CallError::Impostor(m) => m.clone(),
            CallError::Rpc { message, .. } => message.clone(),
        }
    }
}

/// The session's runtime folder (`$XDG_RUNTIME_DIR`; None when it is not set).
pub fn runtime_dir() -> Option<PathBuf> {
    std::env::var_os("XDG_RUNTIME_DIR").filter(|d| !d.is_empty()).map(PathBuf::from)
}

/// The socket's default path (`$XDG_RUNTIME_DIR/kalango/cast.sock`), as the daemon uses.
pub fn default_socket() -> Option<PathBuf> {
    Some(runtime_dir()?.join("kalango").join("cast.sock"))
}

/// The window's credential, for the calls made from anywhere in it ([`call`]): set once when the window starts.
static WINDOW: OnceLock<Credential> = OnceLock::new();

/// Makes `cred` the one every [`call`] of this process checks the service against (the window does this once).
pub fn install(cred: &Credential) {
    let _ = WINDOW.set(cred.clone());
}

/// One request on its own connection, with `timeout` for connecting-to-answer, to the service the window knows (see
/// [`install`]): a connection whose other end is another process is refused before anything is sent.
pub fn call(socket: &Path, method: &str, params: Value, timeout: Duration) -> Result<Value, CallError> {
    let cred = WINDOW.get().cloned().unwrap_or_default();
    request(socket, method, params, &cred, false, timeout)
}

/// Who the recording service is, as the app knows it once it found or started it.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Trust {
    /// The service's process: its pid and when it started (clock ticks since boot). Every connection's other end must
    /// be this process, or nothing is sent on it and nothing it says is believed: a program that took the socket's
    /// place (renamed it and listens at its path) is not the service.
    pub daemon: Option<(u32, u64)>,
    /// The handler secret, when the app started the service.
    pub secret: Option<String>,
}

/// What the app knows of its service ([`Trust`]), and whether it knows it yet. The event connection waits for that,
/// then registers at once and with the secret: a daemon the app started holds every recording request until the app
/// registers, so the app must not be late.
#[derive(Clone, Default)]
pub struct Credential(Arc<(Mutex<CredentialState>, Condvar)>);

#[derive(Default)]
struct CredentialState {
    /// The window's own: without a service it trusts, it talks to nobody (see [`Credential::for_window`]).
    strict: bool,
    /// The service was found, started, or could not be: the event connection may go.
    known: bool,
    trust: Trust,
    /// Counts the changes, so a waiter sees a new one.
    version: u64,
}

impl Credential {
    /// The window's credential: until the window knows its service, and for good if it could not start or find one,
    /// every connection is refused before anything is sent (a program at the socket is never talked to, nor believed).
    pub fn for_window() -> Self {
        let c = Self::default();
        if let Ok(mut s) = c.0 .0.lock() {
            s.strict = true;
        }
        c
    }

    fn strict(&self) -> bool {
        self.0 .0.lock().map(|s| s.strict).unwrap_or(true)
    }

    /// A credential the app already knows.
    #[cfg(test)]
    pub fn known(trust: Trust) -> Self {
        let c = Self::default();
        c.set(trust);
        c
    }

    /// The service is known now (its process, and its secret if the app started it): the event connection goes at once.
    pub fn set(&self, trust: Trust) {
        let (state, changed) = &*self.0;
        if let Ok(mut s) = state.lock() {
            s.known = true;
            s.trust = trust;
            s.version += 1;
        }
        changed.notify_all();
    }

    pub fn trust(&self) -> Trust {
        self.0 .0.lock().map(|s| s.trust.clone()).unwrap_or_default()
    }

    /// Waits until the service is known and the credential is not version `seen` any more, or `timeout` passes (no
    /// limit: `None`); returns the version then.
    fn wait_past(&self, seen: u64, timeout: Option<Duration>) -> u64 {
        let (state, changed) = &*self.0;
        let Ok(s) = state.lock() else { return seen };
        let pending = |s: &mut CredentialState| !s.known || s.version == seen;
        match timeout {
            Some(t) => changed.wait_timeout_while(s, t, pending).map(|(s, _)| s.version).unwrap_or(seen),
            None => changed.wait_while(s, pending).map(|s| s.version).unwrap_or(seen),
        }
    }
}

/// When process `pid` started (clock ticks since boot, `/proc/<pid>/stat`'s 22nd field).
pub fn process_start(pid: u32) -> Option<u64> {
    let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    // after the name in parentheses (which may hold spaces), the 3rd field on
    stat.rsplit_once(')')?.1.split_whitespace().nth(19)?.parse().ok()
}

/// The process at the other end of `stream`: its pid (`SO_PEERCRED`) and when it started.
pub fn peer_process(stream: &UnixStream) -> Option<(u32, u64)> {
    use std::os::fd::AsRawFd;
    let mut cred = libc::ucred { pid: 0, uid: 0, gid: 0 };
    let mut len = std::mem::size_of::<libc::ucred>() as libc::socklen_t;
    // SAFETY: a valid socket descriptor, and `cred`/`len` point to a ucred and its size, which SO_PEERCRED fills
    let r = unsafe { libc::getsockopt(stream.as_raw_fd(), libc::SOL_SOCKET, libc::SO_PEERCRED, (&mut cred as *mut libc::ucred).cast(), &mut len) };
    let pid = (r == 0 && cred.pid > 0).then_some(cred.pid as u32)?;
    Some((pid, process_start(pid)?))
}

/// What the app says when another process is at the service's socket.
pub fn impostor() -> CallError {
    CallError::Impostor(
        cast_core::tr("Another program is at the recording service's socket, not the service Kalango Cast uses: Kalango Cast does not talk to it (close that program, or restart Kalango Cast)")
            .to_string(),
    )
}

/// What the window says when it has no service it can trust.
pub fn untrusted() -> CallError {
    CallError::Impostor(
        cast_core::tr("Kalango Cast has no recording service it can trust (it could not start its own): it talks to no program at the socket")
            .to_string(),
    )
}

/// Whether `stream`'s other end is the service `cred` knows. Without one: the window's credential trusts nobody
/// ([`Credential::for_window`]); any other (a test's, or a one-off tool's) takes whoever is there.
pub fn verify(stream: &UnixStream, cred: &Credential) -> Result<(), CallError> {
    match cred.trust().daemon {
        None if cred.strict() => Err(untrusted()),
        None => Ok(()),
        Some(id) if peer_process(stream) == Some(id) => Ok(()),
        Some(_) => Err(impostor()),
    }
}

/// `params` with the secret added when `stream`'s other end is the daemon it belongs to (pid and start).
pub fn with_secret(stream: &UnixStream, cred: &Credential, mut params: Value) -> Value {
    let trust = cred.trust();
    if let (Some(secret), Some(id)) = (trust.secret, trust.daemon) {
        if peer_process(stream) == Some(id) {
            params["secret"] = json!(secret);
        }
    }
    params
}

/// [`call`] against `cred`, with its secret (only ever to the daemon it belongs to).
pub fn call_with(socket: &Path, method: &str, params: Value, cred: &Credential, timeout: Duration) -> Result<Value, CallError> {
    request(socket, method, params, cred, true, timeout)
}

/// Writes `v` and a newline in one write (a peer that reads a line at a time never sees half of it, and nothing is split
/// into many small writes).
fn send_line(out: &mut UnixStream, v: &Value) -> std::io::Result<()> {
    let mut line = v.to_string();
    line.push('\n');
    out.write_all(line.as_bytes())
}

/// What went wrong reaching the service, in plain words (never the system's "os error N").
pub fn plain_io(e: &std::io::Error) -> String {
    use std::io::ErrorKind::*;
    match e.kind() {
        ConnectionRefused | NotFound => cast_core::tr("the recording service is not running"),
        PermissionDenied => cast_core::tr("the recording service's socket cannot be opened (no permission)"),
        WouldBlock | TimedOut => cast_core::tr("the recording service did not answer in time"),
        BrokenPipe | ConnectionReset | ConnectionAborted | UnexpectedEof => cast_core::tr("the connection to the recording service was cut"),
        _ => cast_core::tr("the connection to the recording service failed"),
    }
    .to_string()
}

/// One request on its own connection: refused before anything is sent when the other end is not the service `cred`
/// knows.
fn request(socket: &Path, method: &str, params: Value, cred: &Credential, secret: bool, timeout: Duration) -> Result<Value, CallError> {
    let transport = |e: std::io::Error| match e.kind() {
        std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut => {
            CallError::Silent(cast_core::tr("the recording service did not answer in time").into())
        }
        _ => CallError::Transport(plain_io(&e)),
    };
    let mut s = UnixStream::connect(socket).map_err(|e| CallError::Transport(plain_io(&e)))?;
    verify(&s, cred)?;
    let params = if secret { with_secret(&s, cred, params) } else { params };
    s.set_read_timeout(Some(timeout)).map_err(transport)?;
    s.set_write_timeout(Some(timeout)).map_err(transport)?;
    send_line(&mut s, &json!({"jsonrpc": "2.0", "id": 1, "method": method, "params": params})).map_err(transport)?;
    let mut line = String::new();
    let n = BufReader::new(s).read_line(&mut line).map_err(transport)?;
    if n == 0 {
        return Err(CallError::Transport(cast_core::tr("the connection to the recording service was cut").into()));
    }
    parse_reply(&line)
}

/// The service at `socket`, if one answers: the process that answered (pid and start). With `expect` (the pid of the
/// daemon the app just started), another process at the socket is named without a word sent to it.
pub fn probe(socket: &Path, expect: Option<u32>, timeout: Duration) -> Option<(u32, u64)> {
    let mut s = UnixStream::connect(socket).ok()?;
    let who = peer_process(&s)?;
    if expect.is_some_and(|pid| pid != who.0) {
        return Some(who);
    }
    s.set_read_timeout(Some(timeout)).ok()?;
    s.set_write_timeout(Some(timeout)).ok()?;
    send_line(&mut s, &json!({"jsonrpc": "2.0", "id": 1, "method": "record.status", "params": {}})).ok()?;
    let mut line = String::new();
    BufReader::new(s).read_line(&mut line).ok()?;
    parse_reply(&line).ok().map(|_| who)
}

/// Splits a JSON-RPC reply line into its result or its error.
pub fn parse_reply(line: &str) -> Result<Value, CallError> {
    let v: Value = serde_json::from_str(line).map_err(|e| CallError::Transport(format!("invalid reply: {e}")))?;
    if let Some(err) = v.get("error") {
        return Err(CallError::Rpc {
            code: err["code"].as_i64().unwrap_or(-32000),
            message: err["message"].as_str().unwrap_or("error").to_string(),
            request_id: err["data"]["request_id"].as_str().map(str::to_string),
            expires_in: err["data"]["ttl_s"].as_u64().map(Duration::from_secs),
            // (a clip that could not be saved: its id, which its `replay_failed` names too)
            clip: err["data"]["id"].as_u64(),
        });
    }
    Ok(v.get("result").cloned().unwrap_or(Value::Null))
}

/// Turns a line the daemon pushed (or a reply on the event connection) into a model message.
/// `Some(msg)` for the ones the model cares about.
pub fn event_to_msg(line: &str, now: Instant) -> Option<Msg> {
    let v: Value = serde_json::from_str(line).ok()?;
    if v["method"] == "event" {
        let p = &v["params"];
        return match p["type"].as_str()? {
            "consent_superseded" => Some(Msg::ConsentSuperseded { request_id: p["request_id"].as_str()?.to_string(), at: now }),
            "consent_requested" => Some(Msg::ConsentRequested(ConsentRequest {
                request_id: p["request_id"].as_str()?.to_string(),
                what: p["what"].as_str()?.to_string(),
                facts: p["facts"].is_object().then(|| RequestFacts {
                    program: p["facts"]["program"].as_str().unwrap_or_default().to_string(),
                    source: p["facts"]["source"].as_str().unwrap_or_default().to_string(),
                    desktop_audio: p["facts"]["desktop_audio"].as_str().unwrap_or_default().to_string(),
                    mic: p["facts"]["mic"].as_str().unwrap_or_default().to_string(),
                    app_audio: p["facts"]["app_audio"].as_str().unwrap_or_default().to_string(),
                    media_audio: match &p["facts"]["media_audio"] {
                        Value::Array(files) => files.iter().filter_map(|f| f.as_str().map(str::to_string)).collect(),
                        other => other.as_str().filter(|f| !f.is_empty()).map(str::to_string).into_iter().collect(),
                    },
                    file: p["facts"]["file"].as_str().unwrap_or_default().to_string(),
                    iso_audio: p["facts"]["iso_audio"].as_str().unwrap_or_default().to_string(),
                    replay: p["facts"]["replay"].as_str().unwrap_or_default().to_string(),
                    window: p["facts"]["window"].as_bool().unwrap_or(false),
                    scopes: p["facts"]["scopes"]
                        .as_array()
                        .map(|a| {
                            a.iter()
                                .filter_map(|s| match s.as_str()? {
                                    "session" => Some(crate::model::Scope::Session),
                                    "always" => Some(crate::model::Scope::Always),
                                    _ => None,
                                })
                                .collect()
                        })
                        .unwrap_or_default(),
                    grant_note: p["facts"]["grant_note"].as_str().unwrap_or_default().to_string(),
                }),
                token: p["token"].as_str()?.to_string(),
                received: now,
                ttl: Duration::from_secs(p["ttl_s"].as_u64().unwrap_or(120)),
            })),
            "recording_failed" => Some(Msg::RecordingFailed {
                path: p["path"].as_str().unwrap_or("").to_string(),
                error: p["error"].as_str().unwrap_or("").to_string(),
            }),
            "source_lost" => Some(Msg::SourceLost { source: p["source"].clone(), what: p["what"].as_str().unwrap_or("").to_string() }),
            // the service's own word, on the connection checked to be it: the indicator follows it
            "recording_started" => Some(Msg::ServiceRecording { path: p["path"].as_str().unwrap_or("").to_string(), at: now }),
            "recording_stopped" => {
                Some(Msg::ServiceStopped { path: p["path"].as_str().unwrap_or("").to_string(), duration_s: p["duration_s"].as_f64() })
            }
            // how a clip ended, in the service's word (round 36: the window judged the file instead)
            "replay_saved" => {
                Some(Msg::ClipEnded { id: p["id"].as_u64(), path: p["path"].as_str()?.to_string(), said: Ok(p["duration_s"].as_f64()) })
            }
            "consent_auto_approved" => Some(Msg::AutoApproved {
                program: p["program"].as_str().unwrap_or_default().to_string(),
                scope: p["scope"].as_str().unwrap_or_default().to_string(),
            }),
            "replay_failed" => Some(Msg::ClipEnded {
                id: p["id"].as_u64(),
                path: p["path"].as_str()?.to_string(),
                said: Err(p["error"].as_str().unwrap_or("").to_string()),
            }),
            _ => None,
        };
    }
    match v["id"].as_u64()? {
        REGISTER_ID => Some(match parse_reply(line) {
            Ok(_) => Msg::HandlerRegistered,
            // another window is the service's handler: our requests go to its dialog
            Err(e @ CallError::Rpc { code: HANDLER_TAKEN, .. }) => Msg::HandlerElsewhere(e.message()),
            Err(e) => Msg::HandlerUnavailable(e.message()),
        }),
        APPROVE_ID => Some(match parse_reply(line) {
            Ok(_) => Msg::Approved,
            Err(e) => Msg::ApproveFailed(e.message()),
        }),
        STOP_ID => Some(match parse_reply(line) {
            Ok(v) => crate::model::stopped(&v),
            Err(e) => Msg::StopFailed(e.message()),
        }),
        GRANTS_ID => Some(Msg::GrantsListed(parse_reply(line).map(|v| grant_rows(&v)).map_err(|e| e.message()))),
        REVOKE_ID => Some(Msg::Revoked(parse_reply(line).map(|_| ()).map_err(|e| e.message()))),
        _ => None,
    }
}

/// The service's error for a registration while another window is its handler (`cast_engine::rpc::HANDLER_TAKEN`).
const HANDLER_TAKEN: i64 = -32007;

const REGISTER_ID: u64 = 1;
const APPROVE_ID: u64 = 2;
const DENY_ID: u64 = 3;
const RESUME_ID: u64 = 4;
const STOP_ID: u64 = 5;
const GRANTS_ID: u64 = 6;
const REVOKE_ID: u64 = 7;
const LIVE_ID: u64 = 8;
const SWITCH_ID: u64 = 9;
const RELINK_ID: u64 = 10;
const MUTE_ID: u64 = 11;
const PRIVACY_ID: u64 = 12;

/// Where the reply to `live.start` goes (one at a time).
type LiveReply = Arc<Mutex<Option<async_channel::Sender<Result<Value, String>>>>>;

/// The programs allowed for longer, from the service's `consent.grants` answer.
pub fn grant_rows(v: &Value) -> Vec<crate::model::GrantRow> {
    let empty = Vec::new();
    v["grants"]
        .as_array()
        .unwrap_or(&empty)
        .iter()
        .filter_map(|g| {
            Some(crate::model::GrantRow {
                key: g["key"].as_str()?.to_string(),
                scope: g["scope"].as_str()?.to_string(),
                window: g["who"] == "window",
                levels: g["who"] == "levels",
                pid: g["who"]["pid"].as_u64().and_then(|p| u32::try_from(p).ok()),
                path: g["who"]["path"].as_str().unwrap_or_default().to_string(),
                mic: g["mic"].as_bool().unwrap_or(false),
                sound: g["sound"].as_bool().unwrap_or(false),
                others: g["others"].as_array().map(|a| a.iter().filter_map(|o| o.as_str().map(str::to_string)).collect()).unwrap_or_default(),
            })
        })
        .collect()
}

/// The registered connection: approvals and denials go out on it (the daemon accepts them from it only).
#[derive(Clone)]
pub struct EventLink {
    out: Arc<Mutex<Option<UnixStream>>>,
    live_reply: LiveReply,
}

impl EventLink {
    fn send(&self, id: u64, method: &str, token: &str) -> Result<(), String> {
        self.send_params(id, method, json!({"token": token}))
    }

    fn send_params(&self, id: u64, method: &str, params: Value) -> Result<(), String> {
        let mut slot = self.out.lock().map_err(|_| "lock".to_string())?;
        let s = slot.as_mut().ok_or_else(|| cast_core::tr("not connected to the service").to_string())?;
        send_line(s, &json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params})).map_err(|e| e.to_string())
    }

    pub fn approve(&self, token: &str) -> Result<(), String> {
        self.send(APPROVE_ID, "consent.approve", token)
    }

    /// Approves, and asks the service to allow that program for longer (`scope`: "session" or "always").
    pub fn approve_for(&self, token: &str, scope: crate::model::Scope) -> Result<(), String> {
        self.send_params(APPROVE_ID, "consent.approve", json!({"token": token, "scope": scope.word()}))
    }

    /// Asks for the programs allowed for longer; the answer comes back as [`Msg::GrantsListed`].
    pub fn list_grants(&self) -> Result<(), String> {
        self.send_params(GRANTS_ID, "consent.grants", json!({}))
    }

    /// Removes a grant; the answer comes back as [`Msg::Revoked`].
    pub fn revoke(&self, key: &str) -> Result<(), String> {
        self.send_params(REVOKE_ID, "consent.revoke", json!({"key": key}))
    }

    pub fn deny(&self, token: &str) -> Result<(), String> {
        self.send(DENY_ID, "consent.deny", token)
    }

    /// Denies, and asks the service not to put that program's questions to the person again while it runs.
    pub fn deny_and_block(&self, token: &str) -> Result<(), String> {
        self.send_params(DENY_ID, "consent.deny", json!({"token": token, "again": false}))
    }

    /// Stops the recording, on this connection (checked to be the service when it was made: a program that took the
    /// socket's place since cannot answer it); the reply comes back as [`Msg::Stopped`] or [`Msg::StopFailed`].
    pub fn stop(&self) -> Result<(), String> {
        let mut slot = self.out.lock().map_err(|_| "lock".to_string())?;
        let s = slot.as_mut().ok_or_else(|| cast_core::tr("not connected to the service").to_string())?;
        send_line(s, &json!({"jsonrpc": "2.0", "id": STOP_ID, "method": "record.stop", "params": {}})).map_err(|e| e.to_string())
    }

    /// Resumes a paused recording: on this connection, since the daemon takes resuming (capturing again) only from
    /// the registered handler.
    pub fn resume(&self) -> Result<(), String> {
        let mut slot = self.out.lock().map_err(|_| "lock".to_string())?;
        let s = slot.as_mut().ok_or_else(|| cast_core::tr("not connected to the service").to_string())?;
        send_line(s, &json!({"jsonrpc": "2.0", "id": RESUME_ID, "method": "record.resume", "params": {}})).map_err(|e| e.to_string())
    }

    /// Puts scene `index` of the recording on the air with `transition`: on this connection (the daemon takes what
    /// is captured from the handler only); the answer comes as `Msg::SceneSwitched`.
    pub fn switch_scene(&self, index: usize, transition: Value) -> Result<(), String> {
        let mut slot = self.out.lock().map_err(|_| "lock".to_string())?;
        let s = slot.as_mut().ok_or_else(|| cast_core::tr("not connected to the service").to_string())?;
        send_line(s, &json!({"jsonrpc": "2.0", "id": SWITCH_ID, "method": "scene.switch", "params": {"index": index, "transition": transition}}))
            .map_err(|e| e.to_string())
    }

    /// Captures again the sources the recording lost that are back now: on this connection (what is captured is the
    /// handler's to ask); the answer comes as `Msg::Relinked`.
    pub fn relink(&self) -> Result<(), String> {
        let mut slot = self.out.lock().map_err(|_| "lock".to_string())?;
        let s = slot.as_mut().ok_or_else(|| cast_core::tr("not connected to the service").to_string())?;
        send_line(s, &json!({"jsonrpc": "2.0", "id": RELINK_ID, "method": "scene.relink", "params": {}})).map_err(|e| e.to_string())
    }

    /// Mutes or unmutes the recording's computer sound and microphone (`None`: as it is): on this connection (the daemon
    /// takes it from the handler only: unmuting captures again); the answer comes as `Msg::Muted`.
    pub fn mute(&self, desktop: Option<bool>, mic: Option<bool>) -> Result<(), String> {
        self.send_params(MUTE_ID, "audio.mute", json!({"desktop": desktop, "mic": mic}))
    }

    /// A call about what is hidden of the screens (`privacy.set`, `privacy.now`, `privacy.status`): on this connection (the
    /// daemon takes it from the handler only); the answer comes as `Msg::Privacy`.
    pub fn privacy(&self, method: &str, params: Value) -> Result<(), String> {
        self.send_params(PRIVACY_ID, method, params)
    }

    /// Goes live: on this connection too (sending the screen out is the person's decision, taken in this app); the
    /// reply comes back on `reply` (dropped, unanswered, if the connection goes).
    pub fn live_start(
        &self,
        destinations: Value,
        governor: Option<Value>,
        reply: async_channel::Sender<Result<Value, String>>,
    ) -> Result<(), String> {
        let mut slot = self.out.lock().map_err(|_| "lock".to_string())?;
        let s = slot.as_mut().ok_or_else(|| cast_core::tr("not connected to the service").to_string())?;
        if let Ok(mut r) = self.live_reply.lock() {
            *r = Some(reply);
        }
        send_line(
            s,
            &json!({"jsonrpc": "2.0", "id": LIVE_ID, "method": "live.start", "params": {"destinations": destinations, "governor": governor}}),
        )
        .map_err(|e| e.to_string())
    }
}

/// The reply to `live.start` on the event connection, if `line` is it.
fn live_reply_of(line: &str) -> Option<Result<Value, String>> {
    reply_of(line, LIVE_ID)
}

/// The reply to the call `id` on the event connection, if `line` is it.
fn reply_of(line: &str, id: u64) -> Option<Result<Value, String>> {
    let v: Value = serde_json::from_str(line).ok()?;
    (v["id"].as_u64() == Some(id) && v.get("method").is_none()).then(|| parse_reply(line).map_err(|e| e.message()))
}

/// How long the event connection waits before it tries again (sooner when the credential changes).
const RETRY: Duration = Duration::from_millis(700);

/// Starts the event connection thread: once the service is known (see [`Credential`]), connects, registers as the
/// consent handler, forwards what the daemon pushes; tries again when the connection drops or the registration is
/// refused, after [`RETRY`] or as soon as the credential changes. Messages go to `tx` (the main loop).
pub fn spawn_events(socket: PathBuf, tx: Sender<Msg>, secret: Credential) -> EventLink {
    let link = EventLink { out: Arc::new(Mutex::new(None)), live_reply: Arc::new(Mutex::new(None)) };
    let shared = link.out.clone();
    let live_reply = link.live_reply.clone();
    let _ = std::thread::Builder::new().name("cast-events".into()).spawn(move || {
        // never a first registration without the secret: it waits until the app knows which daemon it talks to
        let mut seen = secret.wait_past(0, None);
        loop {
            events_once(&socket, &tx, &secret, &shared, &live_reply);
            if tx.is_closed() {
                return;
            }
            seen = secret.wait_past(seen, Some(RETRY));
        }
    });
    link
}

/// One event connection: connects, registers, forwards until it ends.
fn events_once(socket: &Path, tx: &Sender<Msg>, secret: &Credential, shared: &Mutex<Option<UnixStream>>, live_reply: &LiveReply) {
    let Ok(s) = UnixStream::connect(socket) else { return };
    // never a word with a program that took the service's place: nothing is registered, nothing it pushes is shown
    if let Err(e) = verify(&s, secret) {
        let _ = tx.send_blocking(Msg::HandlerUnavailable(e.message()));
        return;
    }
    let Ok(mut w) = s.try_clone() else { return };
    // the secret of the daemon this app spawned (memory only), and only to it; none for a daemon someone else started,
    // nor for a program that took the socket's place
    let params = with_secret(&s, secret, json!({}));
    let registered = send_line(&mut w, &json!({"jsonrpc": "2.0", "id": REGISTER_ID, "method": "consent.handler.register", "params": params})).is_ok();
    if let Ok(mut slot) = shared.lock() {
        *slot = Some(w);
    }
    if registered {
        for line in BufReader::new(s).lines() {
            let Ok(line) = line else { break };
            if let Some(r) = reply_of(&line, SWITCH_ID) {
                let _ = tx.send_blocking(Msg::SceneSwitched(r.map(|_| ())));
                continue;
            }
            if let Some(r) = reply_of(&line, RELINK_ID) {
                let _ = tx.send_blocking(Msg::Relinked(r));
                continue;
            }
            if let Some(r) = reply_of(&line, MUTE_ID) {
                let muted = r.map(|v| (v["muted_desktop"].as_bool().unwrap_or(false), v["muted_mic"].as_bool().unwrap_or(false)));
                let _ = tx.send_blocking(Msg::Muted { at: Instant::now(), muted });
                continue;
            }
            if let Some(r) = reply_of(&line, PRIVACY_ID) {
                let _ = tx.send_blocking(Msg::Privacy(r));
                continue;
            }
            if let Some(r) = live_reply_of(&line) {
                if let Some(tx) = live_reply.lock().ok().and_then(|mut s| s.take()) {
                    let _ = tx.send_blocking(r);
                }
                continue;
            }
            if let Some(m) = event_to_msg(&line, Instant::now()) {
                // a refused registration ends this connection (it is tried again, with the secret if it came late)
                let refused = matches!(m, Msg::HandlerUnavailable(_) | Msg::HandlerElsewhere(_));
                if tx.send_blocking(m).is_err() {
                    return;
                }
                if refused {
                    break;
                }
            }
        }
    }
    if let Ok(mut slot) = shared.lock() {
        *slot = None;
    }
    // a live.start still waiting gets no answer: its page sees the reply channel close
    if let Ok(mut r) = live_reply.lock() {
        *r = None;
    }
    let _ = tx.send_blocking(Msg::HandlerUnavailable(cast_core::tr("not connected to the service").to_string()));
}

/// The live picture's region from the daemon (only the person's app gets it: `secret` is the daemon's handler secret):
/// the request on a connection of its own, the region's descriptor with the answer (SCM_RIGHTS).
pub fn open_preview(socket: &Path, cred: &Credential) -> Result<cast_core::preview::Shared, String> {
    use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
    let mut s = UnixStream::connect(socket).map_err(|e| plain_io(&e))?;
    // never a word with a program that took the service's place (nor the secret, nor its descriptor taken)
    verify(&s, cred).map_err(|e| e.message())?;
    s.set_read_timeout(Some(Duration::from_secs(5))).map_err(|e| plain_io(&e))?;
    let params = with_secret(&s, cred, json!({}));
    send_line(&mut s, &json!({"jsonrpc": "2.0", "id": 1, "method": "preview.open", "params": params})).map_err(|e| plain_io(&e))?;
    let mut buf = vec![0u8; 4096];
    let mut iov = libc::iovec { iov_base: buf.as_mut_ptr().cast(), iov_len: buf.len() };
    // SAFETY: CMSG_SPACE only computes a size
    let space = unsafe { libc::CMSG_SPACE(std::mem::size_of::<libc::c_int>() as u32) } as usize;
    let mut control = vec![0u8; space];
    // SAFETY: a zeroed msghdr over local buffers; recvmsg fills them; a descriptor read from the control message is owned
    // from here on (closed if it is not the one wanted)
    let (n, fd) = unsafe {
        let mut msg: libc::msghdr = std::mem::zeroed();
        msg.msg_iov = &mut iov;
        msg.msg_iovlen = 1;
        msg.msg_control = control.as_mut_ptr().cast();
        msg.msg_controllen = space as _;
        let n = libc::recvmsg(s.as_raw_fd(), &mut msg, libc::MSG_CMSG_CLOEXEC);
        if n <= 0 {
            return Err(tr("The live picture could not be opened").to_string());
        }
        let c = libc::CMSG_FIRSTHDR(&msg);
        let fd = (!c.is_null() && (*c).cmsg_level == libc::SOL_SOCKET && (*c).cmsg_type == libc::SCM_RIGHTS)
            .then(|| OwnedFd::from_raw_fd(std::ptr::read_unaligned(libc::CMSG_DATA(c).cast::<libc::c_int>())));
        (n as usize, fd)
    };
    let line = String::from_utf8_lossy(&buf[..n]);
    match (parse_reply(line.trim_end()), fd) {
        (Ok(_), Some(fd)) => cast_core::preview::Shared::from_fd(fd).map_err(|e| e.to_string()),
        (Err(e), _) => Err(e.message()),
        (Ok(_), None) => Err(tr("The live picture could not be opened").to_string()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use cast_engine::rpc::{self, Consent, Daemon};
    use std::sync::Arc;

    const SECRET: &str = "0123456789abcdef0123456789abcdef";

    /// This test process (the daemon of these tests runs in it): pid and start.
    fn me() -> (u32, u64) {
        let pid = std::process::id();
        (pid, process_start(pid).unwrap())
    }

    /// A credential for the daemon these tests run in this very process, with `secret`.
    fn ours(secret: &str) -> Credential {
        Credential::known(Trust { daemon: Some(me()), secret: Some(secret.into()) })
    }

    fn serve(name: &str, hook_log: Arc<Mutex<Vec<String>>>) -> (PathBuf, PathBuf) {
        let dir = cast_core::testing::path(&format!("kalango-cast-app-{name}"));
        let _ = std::fs::remove_dir_all(&dir);
        let sock = dir.join("kalango").join("cast.sock");
        let listener = rpc::bind(&sock).unwrap();
        let d = Arc::new(
            Daemon::with_bus(Some("unix:path=/nonexistent/kalango-cast-app-bus".into()))
                .with_consent(Consent::Ask)
                .with_handler_secret(SECRET.into())
                .with_hook(Box::new(move |e| hook_log.lock().unwrap().push(format!("{e:?}")))),
        );
        std::thread::spawn(move || d.serve(listener));
        (dir, sock)
    }

    fn start_params(dir: &Path) -> Value {
        json!({"source": {"kind": "monitor", "connector": "DP-1"}, "path": dir.join("a.mp4")})
    }

    #[test]
    fn replies_are_split_into_results_and_errors() {
        assert_eq!(parse_reply(r#"{"jsonrpc":"2.0","id":1,"result":{"a":1}}"#).unwrap()["a"], 1);
        assert_eq!(
            parse_reply(r#"{"jsonrpc":"2.0","id":1,"error":{"code":-32001,"message":"consent_required","data":{"request_id":"abc123"}}}"#),
            Err(CallError::Rpc { code: -32001, message: "consent_required".into(), request_id: Some("abc123".into()), expires_in: None, clip: None })
        );
        assert_eq!(
            parse_reply(r#"{"jsonrpc":"2.0","id":1,"error":{"code":-32001,"message":"consent_required","data":{"request_id":"r","ttl_s":97}}}"#),
            Err(CallError::Rpc {
                code: -32001,
                message: "consent_required".into(),
                request_id: Some("r".into()),
                expires_in: Some(Duration::from_secs(97)),
                clip: None
            })
        );
        // a clip that could not be saved names its id
        assert!(matches!(
            parse_reply(r#"{"jsonrpc":"2.0","id":1,"error":{"code":-32000,"message":"no","data":{"id":4294967303}}}"#),
            Err(CallError::Rpc { clip: Some(4294967303), .. })
        ));
        assert!(matches!(parse_reply("not json"), Err(CallError::Transport(_))));
    }

    #[test]
    fn pushed_lines_become_model_messages() {
        let now = Instant::now();
        let line = r#"{"jsonrpc":"2.0","method":"event","params":{"type":"consent_requested","request_id":"rid","what":"source: x","token":"abc","ttl_s":90}}"#;
        match event_to_msg(line, now) {
            Some(Msg::ConsentRequested(r)) => assert_eq!((r.what.as_str(), r.token.as_str(), r.ttl), ("source: x", "abc", Duration::from_secs(90))),
            other => panic!("{other:?}"),
        }
        assert!(matches!(
            event_to_msg(r#"{"method":"event","params":{"type":"recording_failed","path":"/a","error":"e"}}"#, now),
            Some(Msg::RecordingFailed { .. })
        ));
        // the service's own word on what records: the indicator follows it
        assert!(matches!(
            event_to_msg(r#"{"method":"event","params":{"type":"recording_started","path":"/a"}}"#, now),
            Some(Msg::ServiceRecording { path, .. }) if path == "/a"
        ));
        assert!(matches!(
            event_to_msg(r#"{"method":"event","params":{"type":"recording_stopped","path":"/a"}}"#, now),
            Some(Msg::ServiceStopped { path, .. }) if path == "/a"
        ));
        // a clip's end, in the service's word
        assert!(matches!(
            event_to_msg(r#"{"method":"event","params":{"type":"replay_saved","id":7,"path":"/a · replay.mp4","duration_s":6.0}}"#, now),
            Some(Msg::ClipEnded { id: Some(7), path, said: Ok(Some(d)) }) if path == "/a · replay.mp4" && d == 6.0
        ));
        assert!(matches!(
            event_to_msg(r#"{"method":"event","params":{"type":"replay_failed","path":"/a · replay.mp4","error":"Sem espaço"}}"#, now),
            Some(Msg::ClipEnded { id: None, path, said: Err(e) }) if path == "/a · replay.mp4" && e == "Sem espaço"
        ));
        assert!(matches!(event_to_msg(r#"{"id":5,"result":{"path":"/a","duration_s":2.0,"status":{}}}"#, now), Some(Msg::Stopped { .. })));
        assert!(matches!(event_to_msg(r#"{"id":5,"error":{"code":-32000,"message":"no"}}"#, now), Some(Msg::StopFailed(m)) if m == "no"));
        let lost = event_to_msg(
            r#"{"method":"event","params":{"type":"source_lost","path":"/v/c.mp4","source":{"kind":"window","id":7},"what":"janela 7","error":"gone"}}"#,
            now,
        );
        assert!(
            matches!(&lost, Some(Msg::SourceLost { source, what }) if source == &json!({"kind": "window", "id": 7}) && what == "janela 7"),
            "{lost:?}"
        );
        assert!(matches!(event_to_msg(r#"{"id":1,"result":{"registered":true}}"#, now), Some(Msg::HandlerRegistered)));
        assert!(
            matches!(event_to_msg(r#"{"id":1,"error":{"code":-32003,"message":"taken"}}"#, now), Some(Msg::HandlerUnavailable(m)) if m == "taken")
        );
        assert!(matches!(event_to_msg(r#"{"id":2,"result":{"approved":true}}"#, now), Some(Msg::Approved)));
        assert!(matches!(event_to_msg(r#"{"id":2,"error":{"code":-32002,"message":"late"}}"#, now), Some(Msg::ApproveFailed(m)) if m == "late"));
        assert!(event_to_msg(r#"{"id":3,"result":{"denied":true}}"#, now).is_none());
        assert!(event_to_msg("garbage", now).is_none());
    }

    #[test]
    fn a_missing_service_is_a_transport_error() {
        let r = call(Path::new("/nonexistent/kalango/cast.sock"), "capabilities", json!({}), Duration::from_secs(1));
        assert!(matches!(r, Err(CallError::Transport(_))), "{r:?}");
    }

    /// The whole consent loop against the real daemon code: the UI registers, a start is held, the code reaches the
    /// UI only (not the terminal hook), the UI approves, and the same start then passes the consent step.
    #[test]
    fn the_app_registers_receives_the_code_and_approves() {
        let log = Arc::new(Mutex::new(Vec::new()));
        let (dir, sock) = serve("consent", log.clone());
        let (tx, rx) = async_channel::unbounded();
        let link = spawn_events(sock.clone(), tx, ours(SECRET));
        let next = || {
            let end = Instant::now() + Duration::from_secs(5);
            loop {
                if let Ok(m) = rx.try_recv() {
                    return m;
                }
                assert!(Instant::now() < end, "no message from the daemon");
                std::thread::sleep(Duration::from_millis(10));
            }
        };
        assert!(matches!(next(), Msg::HandlerRegistered));
        let params = start_params(&dir);
        let r = call(&sock, "record.start", params.clone(), Duration::from_secs(5));
        assert!(matches!(r, Err(CallError::Rpc { code: -32001, .. })), "{r:?}");
        let Msg::ConsentRequested(req) = next() else { panic!("expected the consent request") };
        assert!(req.what.contains("\"a.mp4\""), "{}", req.what);
        assert!(log.lock().unwrap().is_empty(), "the code stayed off the terminal");
        // another client cannot approve with the code; we can
        let other = call(&sock, "consent.approve", json!({"token": req.token}), Duration::from_secs(5));
        assert!(matches!(other, Err(CallError::Rpc { code: -32003, .. })), "{other:?}");
        link.approve(&req.token).unwrap();
        assert!(matches!(next(), Msg::Approved));
        let r = call(&sock, "record.start", params, Duration::from_secs(5));
        assert!(!matches!(r, Err(CallError::Rpc { code: -32001, .. })), "approved: {r:?}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Going live goes out on the registered connection, and its reply comes back to whoever asked (here the daemon
    /// has no recording to send, so it says so: the request reached it as the handler's, not as another program's).
    #[test]
    fn going_live_goes_out_on_the_registered_connection() {
        let (dir, sock) = serve("live", Arc::default());
        let (tx, rx) = async_channel::unbounded();
        let link = spawn_events(sock.clone(), tx, ours(SECRET));
        let end = Instant::now() + Duration::from_secs(5);
        while !matches!(rx.try_recv(), Ok(Msg::HandlerRegistered)) {
            assert!(Instant::now() < end, "not registered");
            std::thread::sleep(Duration::from_millis(10));
        }
        let dests = json!([{"name": "Local", "url": "rtmp://127.0.0.1:1/live", "key": "k"}]);
        // another connection is refused as not the handler
        let other = call(&sock, "live.start", json!({"destinations": dests}), Duration::from_secs(5));
        assert!(matches!(other, Err(CallError::Rpc { code: -32003, .. })), "{other:?}");
        let (reply_tx, reply_rx) = async_channel::bounded(1);
        link.live_start(dests, None, reply_tx).unwrap();
        let r = reply_rx.recv_blocking().expect("a reply");
        assert_eq!(r.unwrap_err(), cast_core::tr("No recording is running"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A recording for the daemon that only keeps whether its live is on (what is tested is the app's way of asking).
    #[derive(Clone)]
    struct LiveOnly(Arc<std::sync::atomic::AtomicBool>);

    impl rpc::Running for LiveOnly {
        fn live(&self) -> Arc<dyn rpc::Live> {
            Arc::new(self.clone())
        }
        fn halt_handle(&self) -> Box<dyn FnOnce() + Send> {
            Box::new(|| {})
        }
        fn stop(self: Box<Self>) -> Result<(cast_mux::Summary, cast_engine::stats::Status), String> {
            Ok((cast_mux::Summary::default(), rpc::Live::status(&*self)))
        }
    }

    impl rpc::Live for LiveOnly {
        fn set_muted(&self, _desktop: Option<bool>, _mic: Option<bool>) -> (bool, bool) {
            (false, false)
        }
        fn status(&self) -> cast_engine::stats::Status {
            cast_engine::stats::Status { recording: true, ..Default::default() }
        }
        fn live_start(
            &self,
            _dests: Vec<cast_engine::live::Destination>,
            _governor: Option<cast_engine::governor::GovernorAsk>,
        ) -> Result<(), String> {
            self.0.store(true, std::sync::atomic::Ordering::SeqCst);
            Ok(())
        }
        fn live_stop(&self) -> Result<Vec<cast_engine::live::DestStatus>, String> {
            self.0.store(false, std::sync::atomic::Ordering::SeqCst);
            Ok(Vec::new())
        }
        fn live_status(&self) -> Vec<cast_engine::live::DestStatus> {
            if !self.0.load(std::sync::atomic::Ordering::SeqCst) {
                return Vec::new();
            }
            vec![cast_engine::live::DestStatus {
                name: "Local".into(),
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
    }

    /// The live stays on while the page asks about it the way it does (`call`: each question on a new connection of
    /// this process, not on the registered one), and ends, saying why, when the asking stops (the app froze). The
    /// daemon waits 2 s for a question and the page asks every 100 ms: a busy machine that holds this thread for half
    /// a second (seen with load 17: 600 ms used to end the live while the page asked) is not a frozen app.
    #[test]
    fn the_live_stays_on_while_the_page_asks_and_ends_when_it_stops() {
        let dir = cast_core::testing::path("kalango-cast-app-live-asked");
        let _ = std::fs::remove_dir_all(&dir);
        let sock = dir.join("kalango").join("cast.sock");
        let listener = rpc::bind(&sock).unwrap();
        let on = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let live = on.clone();
        let d = Arc::new(
            Daemon::with_bus(Some("unix:path=/nonexistent/kalango-cast-app-bus".into()))
                .with_live_watch(Duration::from_millis(50), Duration::from_secs(2))
                .with_consent(Consent::Allow)
                .with_handler_secret(SECRET.into())
                .with_starter(Arc::new(move |_, _| Ok(Box::new(LiveOnly(live.clone())) as Box<dyn rpc::Running>))),
        );
        std::thread::spawn(move || d.serve(listener));
        let (tx, rx) = async_channel::unbounded();
        let link = spawn_events(sock.clone(), tx, ours(SECRET));
        assert!(matches!(rx.recv_blocking().unwrap(), Msg::HandlerRegistered));
        call(&sock, "record.start", start_params(&dir), Duration::from_secs(5)).unwrap();
        let (reply_tx, reply_rx) = async_channel::bounded(1);
        link.live_start(json!([{"name": "Local", "url": "rtmp://127.0.0.1:1/live", "key": "k"}]), None, reply_tx).unwrap();
        reply_rx.recv_blocking().unwrap().unwrap();
        // the page asks every 100 ms for twice as long as the daemon waits for it: the live goes on
        let until = Instant::now() + Duration::from_secs(4);
        while Instant::now() < until {
            let v = call(&sock, "live.status", json!({}), Duration::from_secs(2)).unwrap();
            assert_eq!(v["live"][0]["state"], "live", "it went off while the page asked: {v}");
            std::thread::sleep(Duration::from_millis(100));
        }
        // the page stops asking (the app froze): the live ends, and the status says why
        let end = Instant::now() + Duration::from_secs(10);
        while on.load(std::sync::atomic::Ordering::SeqCst) {
            assert!(Instant::now() < end, "the live did not end");
            std::thread::sleep(Duration::from_millis(20));
        }
        let v = call(&sock, "live.status", json!({}), Duration::from_secs(2)).unwrap();
        assert!(v["ended"].as_str().is_some_and(|w| !w.is_empty()), "{v}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_daemon_with_a_secret_only_accepts_the_app_that_holds_it() {
        let dir = cast_core::testing::path("kalango-cast-app-secret");
        let _ = std::fs::remove_dir_all(&dir);
        let sock = dir.join("kalango").join("cast.sock");
        let listener = rpc::bind(&sock).unwrap();
        let d = Arc::new(
            Daemon::with_bus(Some("unix:path=/nonexistent/kalango-cast-app-bus".into()))
                .with_handler_secret(SECRET.into())
                .with_handler_secret("s3cret-s3cret-s3cret-s3cret".into()),
        );
        std::thread::spawn(move || d.serve(listener));
        // an app without the secret (a rogue, or a daemon the app did not start) is refused
        let (tx, rx) = async_channel::unbounded();
        let cred = Credential::known(Trust::default());
        let _link = spawn_events(sock.clone(), tx, cred.clone());
        assert!(matches!(rx.recv_blocking().unwrap(), Msg::HandlerUnavailable(_)));
        // the secret arrives: the next attempt registers at once (not after the retry's pause)
        let t0 = Instant::now();
        cred.set(ours("s3cret-s3cret-s3cret-s3cret").trust());
        loop {
            match rx.recv_blocking().unwrap() {
                Msg::HandlerRegistered => break,
                Msg::HandlerUnavailable(_) => continue,
                other => panic!("{other:?}"),
            }
        }
        assert!(t0.elapsed() < RETRY / 2, "registered {:?} after the secret came", t0.elapsed());
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The app's event connection never registers before the app knows which daemon it talks to (a first attempt
    /// without the secret would be refused, and the retry would come late): it waits, then registers once, with the
    /// secret, as soon as the credential is set.
    #[test]
    fn the_event_connection_waits_for_the_credential_and_registers_at_once() {
        let log = Arc::new(Mutex::new(Vec::new()));
        let (dir, sock) = serve("wait-cred", log);
        let (tx, rx) = async_channel::unbounded();
        let cred = Credential::default();
        let _link = spawn_events(sock.clone(), tx, cred.clone());
        std::thread::sleep(Duration::from_millis(300));
        assert!(rx.try_recv().is_err(), "nothing was tried before the service was known");
        let t0 = Instant::now();
        cred.set(ours(SECRET).trust());
        assert!(matches!(rx.recv_blocking().unwrap(), Msg::HandlerRegistered), "the first attempt registers");
        assert!(t0.elapsed() < RETRY / 2, "at once: {:?}", t0.elapsed());
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A program that took the service's place at the socket (any process but the one the app found or started) gets
    /// nothing: no request is written to it, nothing it answers is read, and the event connection neither registers
    /// with it nor shows anything it pushes. The same socket, when its process is the service, is served as usual.
    #[test]
    fn a_program_at_the_socket_that_is_not_the_service_gets_nothing() {
        use std::io::Read;
        let dir = cast_core::testing::path("kalango-cast-app-impostor");
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let sock = dir.join("cast.sock");
        let listener = std::os::unix::net::UnixListener::bind(&sock).unwrap();
        let got = Arc::new(Mutex::new(Vec::new()));
        {
            let got = got.clone();
            std::thread::spawn(move || {
                for c in listener.incoming() {
                    let Ok(mut c) = c else { continue };
                    let got = got.clone();
                    std::thread::spawn(move || {
                        let _ = c.set_read_timeout(Some(Duration::from_secs(2)));
                        let mut buf = [0u8; 4096];
                        let n = c.read(&mut buf).unwrap_or(0);
                        got.lock().unwrap().extend_from_slice(&buf[..n]);
                        if n > 0 {
                            // what a forger answers: a request of its own, labelled as the app's
                            let _ = c.write_all(b"{\"jsonrpc\":\"2.0\",\"id\":1,\"error\":{\"code\":-32001,\"message\":\"consent_required\",\"data\":{\"request_id\":\"0123456789abcdef\",\"ttl_s\":120}}}\n");
                        }
                    });
                }
            });
        }
        // the app knows its service as another process than the one at the socket now
        let other = Credential::known(Trust { daemon: Some((me().0 + 1, me().1)), secret: Some(SECRET.into()) });
        let r = call_with(&sock, "record.start", json!({"source": {"kind": "monitor", "connector": "DP-1"}}), &other, Duration::from_secs(2));
        assert!(matches!(r, Err(CallError::Impostor(_))), "{r:?}");
        // the same pid but another start: another process that got the pid since, not the service
        let reused = Credential::known(Trust { daemon: Some((me().0, me().1 + 1)), secret: None });
        let r = call_with(&sock, "record.status", json!({}), &reused, Duration::from_secs(2));
        assert!(matches!(r, Err(CallError::Impostor(_))), "{r:?}");
        let (tx, rx) = async_channel::unbounded();
        let _link = spawn_events(sock.clone(), tx, other);
        match rx.recv_blocking().unwrap() {
            Msg::HandlerUnavailable(why) => assert_eq!(why, impostor().message()),
            m => panic!("{m:?}"),
        }
        std::thread::sleep(Duration::from_millis(400));
        assert!(got.lock().unwrap().is_empty(), "nothing was written to it: {:?}", String::from_utf8_lossy(&got.lock().unwrap()));
        // the same socket when its process is the service: the request goes, the answer is read
        let ours = Credential::known(Trust { daemon: Some(me()), secret: None });
        let r = call_with(&sock, "record.start", json!({}), &ours, Duration::from_secs(2));
        assert!(matches!(r, Err(CallError::Rpc { code: -32001, .. })), "{r:?}");
        assert!(String::from_utf8_lossy(&got.lock().unwrap()).contains("record.start"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A window that could not start (or find) a service it trusts talks to nobody: not before it knows its service, and
    /// not after starting one failed (a program that sat at the socket while the window's own daemon could not bind).
    /// Nothing is written to whoever is there, no registration, no answer read.
    #[test]
    fn a_window_without_a_service_it_trusts_talks_to_nobody() {
        use std::io::Read;
        let dir = cast_core::testing::path("kalango-cast-app-untrusted");
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let sock = dir.join("cast.sock");
        let listener = std::os::unix::net::UnixListener::bind(&sock).unwrap();
        let got = Arc::new(Mutex::new(Vec::new()));
        {
            let got = got.clone();
            std::thread::spawn(move || {
                for c in listener.incoming() {
                    let Ok(mut c) = c else { continue };
                    let got = got.clone();
                    std::thread::spawn(move || {
                        let _ = c.set_read_timeout(Some(Duration::from_secs(2)));
                        let mut buf = [0u8; 4096];
                        let n = c.read(&mut buf).unwrap_or(0);
                        got.lock().unwrap().extend_from_slice(&buf[..n]);
                    });
                }
            });
        }
        let window = Credential::for_window();
        // not known yet
        assert_eq!(call_with(&sock, "record.status", json!({}), &window, Duration::from_secs(2)), Err(untrusted()));
        // starting its own failed: known, with no service
        window.set(Trust::default());
        assert_eq!(call_with(&sock, "record.start", json!({}), &window, Duration::from_secs(2)), Err(untrusted()));
        let (tx, rx) = async_channel::unbounded();
        let _link = spawn_events(sock.clone(), tx, window);
        match rx.recv_blocking().unwrap() {
            Msg::HandlerUnavailable(why) => assert_eq!(why, untrusted().message()),
            m => panic!("{m:?}"),
        }
        std::thread::sleep(Duration::from_millis(300));
        assert!(got.lock().unwrap().is_empty(), "nothing was written: {:?}", String::from_utf8_lossy(&got.lock().unwrap()));
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The secret goes only to the daemon it belongs to: on a connection whose other end is another process (one that
    /// took the socket's place), it is not sent.
    #[test]
    fn the_secret_goes_only_to_our_own_daemon() {
        let (a, _b) = UnixStream::pair().unwrap();
        let ours = ours(SECRET);
        assert_eq!(with_secret(&a, &ours, json!({}))["secret"], SECRET, "the other end is this very process");
        let other = Credential::known(Trust { daemon: Some((std::process::id() + 1, me().1)), secret: Some(SECRET.into()) });
        assert!(with_secret(&a, &other, json!({})).get("secret").is_none(), "another process at the socket");
        assert!(with_secret(&a, &Credential::default(), json!({"x": 1})).get("secret").is_none());
    }

    /// Another window is the service's handler: told apart from a service that asks on its terminal (the codes agree).
    #[test]
    fn another_window_as_handler_is_told_apart() {
        assert_eq!(HANDLER_TAKEN, rpc::HANDLER_TAKEN);
        let now = Instant::now();
        let line = format!(r#"{{"id":1,"error":{{"code":{HANDLER_TAKEN},"message":"taken"}}}}"#);
        assert!(matches!(event_to_msg(&line, now), Some(Msg::HandlerElsewhere(m)) if m == "taken"));
        assert!(matches!(event_to_msg(r#"{"id":1,"error":{"code":-32003,"message":"no"}}"#, now), Some(Msg::HandlerUnavailable(_))));
    }

    /// Probing the daemon the app just started: another process at the socket is named without a word sent to it (the
    /// README's promise: nothing is written to a program that is not the service).
    #[test]
    fn the_probe_sends_nothing_to_another_process_at_the_socket() {
        use std::io::Read;
        let dir = cast_core::testing::path("kalango-cast-app-probe");
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let sock = dir.join("cast.sock");
        let listener = std::os::unix::net::UnixListener::bind(&sock).unwrap();
        let impostor = std::thread::spawn(move || {
            let (mut c, _) = listener.accept().unwrap();
            c.set_read_timeout(Some(Duration::from_secs(3))).unwrap();
            let mut got = Vec::new();
            let _ = c.read_to_end(&mut got);
            got
        });
        let me = std::process::id();
        // the daemon just started is another pid: the one at the socket (this test) is named, and told nothing
        let who = probe(&sock, Some(me.wrapping_add(1)), Duration::from_secs(1));
        assert_eq!(who.map(|w| w.0), Some(me));
        assert!(impostor.join().unwrap().is_empty(), "nothing written to it");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn denying_goes_out_on_the_registered_connection() {
        let log = Arc::new(Mutex::new(Vec::new()));
        let (dir, sock) = serve("deny", log);
        let (tx, rx) = async_channel::unbounded();
        let link = spawn_events(sock.clone(), tx, ours(SECRET));
        assert!(matches!(rx.recv_blocking().unwrap(), Msg::HandlerRegistered));
        let params = start_params(&dir);
        let _ = call(&sock, "record.start", params.clone(), Duration::from_secs(5));
        let Msg::ConsentRequested(req) = rx.recv_blocking().unwrap() else { panic!() };
        link.deny(&req.token).unwrap();
        // the denied code is dead: approving it now fails
        std::thread::sleep(Duration::from_millis(200));
        link.approve(&req.token).unwrap();
        assert!(matches!(rx.recv_blocking().unwrap(), Msg::ApproveFailed(_)));
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The service's words for the grants: what a request may be allowed for, the list, and a recording allowed without
    /// asking.
    #[test]
    fn the_grants_words_are_read() {
        let now = Instant::now();
        let ev = |facts: Value| {
            json!({"jsonrpc": "2.0", "method": "event", "params": {"type": "consent_requested", "request_id": "r", "what": "w", "token": "t", "ttl_s": 120, "facts": facts}})
                .to_string()
        };
        let facts_of = |line: String| match event_to_msg(&line, now) {
            Some(Msg::ConsentRequested(r)) => r.facts.unwrap(),
            other => panic!("{other:?}"),
        };
        let f = facts_of(ev(json!({"program": "p", "scopes": ["session", "always", "forever"], "grant_note": ""})));
        assert_eq!(f.scopes, vec![crate::model::Scope::Session, crate::model::Scope::Always], "unknown words dropped");
        let f = facts_of(ev(json!({"program": "p", "grant_note": "why"})));
        assert!(f.scopes.is_empty() && f.grant_note == "why");
        let rows = grant_rows(&json!({"grants": [
            {"key": "always:window", "scope": "always", "who": "window", "mic": true, "sound": false, "others": ["Firefox", "/v/a.mkv"], "since": 1},
            {"key": "session:process:7:9", "scope": "session", "who": {"pid": 7, "start": 9, "path": "/usr/bin/obs"}, "mic": false, "sound": true, "since": 2},
            {"scope": "session"}
        ]}));
        assert_eq!(rows.len(), 2, "a row without a key is dropped");
        assert!(rows[0].window && rows[0].pid.is_none());
        assert_eq!((rows[0].others.join(" "), rows[1].others.len()), ("Firefox /v/a.mkv".to_string(), 0));
        assert_eq!((rows[1].pid, rows[1].path.as_str(), rows[1].window), (Some(7), "/usr/bin/obs", false));
        let auto =
            json!({"jsonrpc": "2.0", "method": "event", "params": {"type": "consent_auto_approved", "program": "pid 7 · x", "scope": "session"}});
        assert!(matches!(event_to_msg(&auto.to_string(), now), Some(Msg::AutoApproved { scope, .. }) if scope == "session"));
    }
}
