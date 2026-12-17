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
//! `kalango-cast approve CODE`, and the same `record.start` is then accepted once, for the program that asked: the same
//! process (pid and start), or one that names the request with the `request_id` its error carried (`params.request_id`,
//! sent on the socket, never typed: `kalango-cast rpc record.start` keeps it in memory and asks again by itself while
//! it waits). A request that names one never makes a new request. This stops clients that cannot see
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
//! credential and is not looked at. Nothing is handed over before authentication succeeds.
//!
//! **A daemon with a secret never prints an approval code.** The app that started it sends its terminal to a log file
//! (`castd.log`), which any program of the person can read, so on such a daemon consent goes through the handler only:
//! a new request that comes while no handler is registered (the app is still starting, or its connection dropped)
//! waits for one up to [`Limits::handler_wait`] and is then refused (error [`NO_HANDLER`]), a request the handler
//! could not take is dropped, and while no handler is registered nobody may approve or deny.

use std::io::{BufRead, BufReader, Read, Write};
use std::os::fd::{AsFd, AsRawFd, BorrowedFd, OwnedFd};
use std::os::unix::fs::{DirBuilderExt, FileTypeExt, MetadataExt, PermissionsExt};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use cast_core::clock::Spoken;
use cast_core::i18n::n_;
use cast_core::{tr, trf, Source};
use serde_json::{json, Value};

use crate::grants::{Grant, Grants, OtherSound, Scope, Sounds, Who};
use crate::recorder::{AudioChoice, FailNotify, RecordOptions, Recorder, StartError};
use crate::scene::{Approved, Scene};
use crate::stats::Status;

/// The longest request line served (bytes, without the newline).
pub const MAX_LINE: usize = 1 << 20;
/// The most connections served at once.
pub const MAX_CONNECTIONS: usize = 16;
/// How long an approval request, and an approval, stay valid.
const CONSENT_TTL: Duration = Duration::from_secs(120);
/// Wrong approval codes after which the request is cancelled.
const MAX_WRONG_CODES: u32 = 5;
/// How long a new request waits for the consent handler to register on a daemon that has one (the app registers within
/// milliseconds of the daemon answering).
const HANDLER_WAIT: Duration = Duration::from_secs(5);
/// The least time between two new questions to the person from programs other than the window (a flood of requests
/// puts one question to the person, not thousands).
const PROMPT_GAP: Duration = Duration::from_secs(2);
/// How long a connection may stay without a request before it is closed (the window's registered one excepted).
const IDLE: Duration = Duration::from_secs(30);
/// The most connections one program (by pid) may hold at once (the window's own process excepted).
const PER_PEER: usize = 8;
/// How long a question from a program stays before another program's may replace it (the person reads it first).
const READ_TIME: Duration = Duration::from_secs(10);
/// How long the service waits for the file system to say whether a requested file exists.
const FS_WAIT: Duration = Duration::from_secs(2);
/// File-system checks of programs other than the window that may wait at once (one stuck on a folder that never
/// answers keeps its place until it does).
const MAX_FS_CHECKS: usize = 4;
/// How long a reply may wait for a peer that does not read.
const WRITE_WAIT: Duration = Duration::from_secs(5);
/// How long a program waits to ask again after the person's first no (doubled with each further no).
const DENY_BACKOFF: Duration = Duration::from_secs(10);
/// The longest wait after a no.
const DENY_MAX: Duration = Duration::from_secs(600);

/// Separates the message, the request id and its seconds left inside a `consent_required` error until `handle_from`
/// moves them into the error's `data`.
const ID_MARK: char = '\u{0}';

/// Separates the message and the clip's id inside a `record.replay` error until `handle_from` moves the id into the
/// error's `data` (so a later `replay_failed` of it is known to whoever asked).
const CLIP_MARK: char = '\u{1}';

/// Separates the message and how a request ended ([`Ended`]) inside an error until `handle_from` moves it into the
/// error's `data`.
const ENDED_MARK: char = '\u{2}';

/// Where this daemon's ids begin: a number of its own, random, 33 bits wide, in the bits above the first 20 (its ids
/// counted there: a million per life), and which daemon of the process it is. A window that keeps what an earlier daemon
/// said of its clips practically never takes this one's for them: two daemons begin at the same number about once in
/// 8.6 billion (round 38: every daemon counted from 0, and the first clip of each was always 2; round 39: 21 random bits,
/// once in 2 million, and said "never"). Under 2^53 (exact in any JSON).
const IDS_RANDOM_BITS: u32 = 33;
const IDS_COUNT_BITS: u32 = 20;

fn instance_base() -> u64 {
    static SEED: std::sync::OnceLock<u64> = std::sync::OnceLock::new();
    static DAEMONS: AtomicU64 = AtomicU64::new(0);
    let seed = *SEED.get_or_init(|| {
        let mut b = [0u8; 8];
        // SAFETY: getrandom fills `b` (8 bytes) and nothing else.
        let got = unsafe { libc::getrandom(b.as_mut_ptr().cast(), b.len(), 0) };
        if got == b.len() as isize {
            u64::from_ne_bytes(b)
        } else {
            // (no random number: the time and the pid, different enough for a window's earlier daemon)
            let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_nanos() as u64).unwrap_or(0);
            now ^ (u64::from(std::process::id()) << 20)
        }
    });
    let n = DAEMONS.fetch_add(1, Ordering::Relaxed);
    (seed.wrapping_add(n) & ((1 << IDS_RANDOM_BITS) - 1)) << IDS_COUNT_BITS
}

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

/// Linux's `SO_PEERPIDFD` (6.5 and later; the generic value, which x86-64 and aarch64 use): a pidfd for the peer's
/// process as it was when it connected.
const SO_PEERPIDFD: libc::c_int = 77;

/// A pidfd for the process at the other end of `stream` (`SO_PEERPIDFD`); `None` on a kernel before 6.5.
fn peer_pidfd(stream: &UnixStream) -> Option<std::os::fd::OwnedFd> {
    use std::os::fd::FromRawFd;
    let mut fd: libc::c_int = -1;
    let mut len = std::mem::size_of::<libc::c_int>() as libc::socklen_t;
    // SAFETY: getsockopt writes at most `len` bytes (one int) into `fd`; the stream is a connected Unix socket.
    let r = unsafe { libc::getsockopt(stream.as_raw_fd(), libc::SOL_SOCKET, SO_PEERPIDFD, (&mut fd as *mut libc::c_int).cast(), &mut len) };
    // SAFETY: on success the kernel gave us a new descriptor, which nothing else owns.
    (r == 0 && fd >= 0).then(|| unsafe { std::os::fd::OwnedFd::from_raw_fd(fd) })
}

/// Whether the process a pidfd names is still there (a zombie still holds its pid, so it counts).
fn pidfd_alive(fd: &std::os::fd::OwnedFd) -> bool {
    // SAFETY: pidfd_send_signal with signal 0 only checks that the process exists and may be signalled; the
    // descriptor is a pidfd we own, and no siginfo is passed.
    unsafe { libc::syscall(libc::SYS_pidfd_send_signal, fd.as_raw_fd(), 0, std::ptr::null::<libc::siginfo_t>(), 0) == 0 }
}

/// The process at the other end of a connection.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Peer {
    pub pid: u32,
    pub uid: u32,
    /// When it started (clock ticks since boot), when known for sure: with its pid, who it is.
    pub start: Option<u64>,
    /// The executable it ran when the service accepted the connection (`None`: it does not let it be seen).
    pub exe: Option<Exe>,
}

/// The executable a process runs, as the kernel says: its path (`/proc/<pid>/exe`) and which file it is (device and
/// inode, so another file put at the same path later is another executable).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Exe {
    pub path: String,
    pub dev: u64,
    pub ino: u64,
}

/// What process `pid` runs now. `None` when it cannot be told: no such process, or one that hides it (a process that set
/// `PR_SET_DUMPABLE` to 0, or another user's), or one that ran another executable while it was read. A pid names a
/// process only with its start: callers check it around this read.
pub fn exe_of(pid: u32) -> Option<Exe> {
    let link = format!("/proc/{pid}/exe");
    let before = std::fs::metadata(&link).ok()?;
    let path = std::fs::read_link(&link).ok()?;
    let after = std::fs::metadata(&link).ok()?;
    ((before.dev(), before.ino()) == (after.dev(), after.ino())).then(|| Exe {
        path: path.to_string_lossy().into_owned(),
        dev: after.dev(),
        ino: after.ino(),
    })
}

/// What the process `(pid, start)` runs now: `None` also when the pid is no longer that process.
fn exe_now(pid: u32, start: u64) -> Option<Exe> {
    if process_start(pid) != Some(start) {
        return None;
    }
    let exe = exe_of(pid);
    (process_start(pid) == Some(start)).then_some(exe).flatten()
}

/// Who is at the other end of `stream`: its uid and pid (`SO_PEERCRED`, as when it connected), when that process
/// started (`/proc/<pid>/stat`), and the executable it runs now, read at once when the service accepts the connection
/// (before it can be told anything; a process that runs another one later is caught: see `record.start`). /proc names
/// a pid, not a process: had the peer ended and its pid gone to another process, what was read would be the other's.
/// With a pidfd of the very process that connected (`SO_PEERPIDFD`), what was read is kept only if that process is
/// still alive after the read (then the pid was still its own, and /proc spoke of it); without one (a kernel before
/// 6.5), it is taken as read.
pub fn peer_process(stream: &UnixStream) -> Option<Peer> {
    peer_identity(stream).map(|(p, _)| p)
}

/// [`peer_process`], and the pidfd of the very process that connected (`None` before Linux 6.5): kept with the
/// connection, it tells on every request whether that process is still there (a pid alone may be another's by then).
pub fn peer_identity(stream: &UnixStream) -> Option<(Peer, Option<std::os::fd::OwnedFd>)> {
    let (pid, uid) = peer_cred(stream)?;
    let pidfd = peer_pidfd(stream);
    let exe = exe_of(pid);
    let start = still_theirs(process_start(pid), pidfd.as_ref().map(pidfd_alive));
    Some((Peer { pid, uid, exe: start.and(exe), start }, pidfd))
}

/// Asks the kernel to tell, with every piece of data that arrives, which process sent it (`SO_PASSCRED`). Set on the
/// listening socket before any connection is accepted: Linux gives it to every accepted socket, and data sent even
/// before the accept carries its sender. A request from another process than the one that connected (a child it
/// shared the socket with) is refused; so is data with no sender at all.
fn pass_credentials(fd: &impl AsRawFd) -> bool {
    let on: libc::c_int = 1;
    // SAFETY: setsockopt reads one int from `on`, which lives for the call; the fd is a Unix socket.
    unsafe {
        libc::setsockopt(
            fd.as_raw_fd(),
            libc::SOL_SOCKET,
            libc::SO_PASSCRED,
            (&on as *const libc::c_int).cast(),
            std::mem::size_of::<libc::c_int>() as libc::socklen_t,
        ) == 0
    }
}

/// What a read brought besides the data.
#[derive(Debug, PartialEq, Eq)]
struct Received {
    /// The process that sent it (`SCM_CREDENTIALS`, with [`pass_credentials`]); `None` when the kernel said nothing.
    sender: Option<u32>,
    /// Descriptors came with it (`SCM_RIGHTS`; already closed here), or the control data was cut off: nobody asks the
    /// service anything that way.
    descriptors: bool,
}

/// Reads what came on `stream` into `buf`, and which process sent it. The kernel never joins in one read the data of
/// two different senders. Descriptors a peer attaches are closed at once (never kept: a peer could otherwise fill the
/// service's descriptor table), and said.
fn read_with_sender(stream: &UnixStream, buf: &mut [u8]) -> std::io::Result<(usize, Received)> {
    use std::os::fd::FromRawFd;
    // room for one SCM_CREDENTIALS message and a few descriptors, aligned for the cmsghdr; more is cut off (CTRUNC)
    let mut space = [0u64; 32];
    let mut iov = libc::iovec { iov_base: buf.as_mut_ptr().cast(), iov_len: buf.len() };
    // SAFETY: an all-zero msghdr is a valid empty one; its pointers are set right after to buffers that outlive the call.
    let mut msg: libc::msghdr = unsafe { std::mem::zeroed() };
    msg.msg_iov = &mut iov;
    msg.msg_iovlen = 1;
    msg.msg_control = space.as_mut_ptr().cast();
    msg.msg_controllen = std::mem::size_of_val(&space) as _;
    // SAFETY: recvmsg writes at most `iov_len` bytes into `buf` and at most `msg_controllen` bytes into `space`, both
    // owned by this frame; the fd is a connected Unix socket.
    let n = unsafe { libc::recvmsg(stream.as_raw_fd(), &mut msg, libc::MSG_CMSG_CLOEXEC) };
    if n < 0 {
        return Err(std::io::Error::last_os_error());
    }
    let mut got = Received { sender: None, descriptors: msg.msg_flags & libc::MSG_CTRUNC != 0 };
    // SAFETY: the CMSG_* macros walk the control data the kernel wrote into `space` (bounded by `msg_controllen`); a
    // credentials message holds one ucred, a rights message whole ints (descriptors the kernel just installed in this
    // process, owned by nobody else, so closing them here is ours to do), all read unaligned.
    unsafe {
        let mut c = libc::CMSG_FIRSTHDR(&msg);
        while !c.is_null() {
            let data = libc::CMSG_DATA(c);
            if (*c).cmsg_level == libc::SOL_SOCKET && (*c).cmsg_type == libc::SCM_CREDENTIALS {
                let cred = std::ptr::read_unaligned(data.cast::<libc::ucred>());
                got.sender = Some(cred.pid.max(0) as u32);
            } else if (*c).cmsg_level == libc::SOL_SOCKET && (*c).cmsg_type == libc::SCM_RIGHTS {
                let len = ((*c).cmsg_len as usize).saturating_sub(libc::CMSG_LEN(0) as usize);
                for i in 0..len / std::mem::size_of::<libc::c_int>() {
                    let fd = std::ptr::read_unaligned(data.cast::<libc::c_int>().add(i));
                    if fd >= 0 {
                        drop(std::os::fd::OwnedFd::from_raw_fd(fd));
                    }
                }
                got.descriptors = true;
            }
            c = libc::CMSG_NXTHDR(&msg, c);
        }
    }
    Ok((n as usize, got))
}

/// Whether a piece of data may be served: it says who sent it, and that is the process that connected (fail closed:
/// no sender, pid 0, another process, or descriptors attached, and the connection is dropped).
fn from_the_peer(got: &Received, peer: Option<u32>) -> bool {
    !got.descriptors && got.sender.is_some_and(|s| s != 0 && Some(s) == peer)
}

/// The start read from /proc, kept unless the process that connected was gone after the read (`alive_after`: `None`
/// when there is no pidfd to tell).
fn still_theirs(start: Option<u64>, alive_after: Option<bool>) -> Option<u64> {
    start.filter(|_| alive_after != Some(false))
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
/// "ready" with one byte, then reads the secret the parent sends (up to 256 bytes, until it closes its writing side)
/// and zeroizes its buffers. The caller must already have set `PR_SET_DUMPABLE` to 0: the parent sends the secret only
/// after reading the ready byte, so nothing secret exists before that point. The socket is given back: the app keeps
/// its end open for as long as it lives, so this end tells when it is gone (see [`wait_until_owner_gone`]).
pub fn receive_secret(fd: i32, timeout: Duration) -> std::io::Result<(String, UnixStream)> {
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
    secret.map(|s| (s, sock))
}

/// Blocks until the app at the other end of the secret's socket pair is gone: every copy of its end closed (it exited,
/// crashed or was killed; its end is close-on-exec, so no child of it keeps it). Its shutting the end for writing after
/// the secret does not count: only a peer that closed both ways makes the socket hang up.
pub fn wait_until_owner_gone(owner: &UnixStream) {
    let mut p = libc::pollfd { fd: owner.as_raw_fd(), events: 0, revents: 0 };
    loop {
        // SAFETY: one pollfd, for a descriptor `owner` keeps open while this runs.
        let r = unsafe { libc::poll(&mut p, 1, -1) };
        if r > 0 && p.revents & (libc::POLLHUP | libc::POLLERR | libc::POLLNVAL) != 0 {
            return;
        }
        if r < 0 && std::io::Error::last_os_error().kind() != std::io::ErrorKind::Interrupted {
            return;
        }
        if r > 0 {
            // (nothing else is asked for; never a busy loop)
            std::thread::sleep(Duration::from_millis(50));
        }
    }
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
    // before anyone can connect: every connection says who sent each piece of its data, from its first byte
    if !pass_credentials(&listener) {
        return Err(std::io::Error::last_os_error());
    }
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
// a consent request carries its facts inline: events are few (one per question or recording), never stored in bulk
#[allow(clippy::large_enum_variant)]
pub enum Event {
    /// A request is held for approval. `request_id` names it (not secret): the client whose `record.start` created it
    /// is told the same id in the `consent_required` error's `data`, so a UI can tell its own request from another's.
    ConsentRequested {
        what: String,
        /// The facts to keep in view (see [`Facts`]).
        facts: Facts,
        token: String,
        request_id: String,
        /// How long it stays valid from now (a request handed over again has less than a new one).
        ttl: Duration,
    },
    /// A held request was replaced by a different one before it was answered (its code is dead).
    ConsentSuperseded {
        request_id: String,
    },
    RecordingStarted {
        path: String,
    },
    /// Its file is finished (on disk): how long it plays, in milliseconds.
    RecordingStopped {
        path: String,
        duration_ms: u64,
    },
    RecordingFailed {
        path: String,
        error: String,
    },
    /// A source of a scene recording went away (a window closed, a camera unplugged): the recording goes on without
    /// it (its layer is not drawn) until a switch captures it again. `source` is the source as captured (an area's
    /// monitor), `what` names it for people.
    SourceLost {
        path: String,
        source: Source,
        what: String,
        error: String,
    },
    /// The live was ended here, not by the person (the app that showed it froze or closed): why.
    LiveEnded {
        why: String,
    },
    /// A replay clip is finished (on disk): which (`clip`, the id its `record.replay` answer gave), where it went, how
    /// long it plays, in milliseconds.
    ReplaySaved {
        clip: u64,
        path: String,
        duration_ms: u64,
    },
    /// A replay clip could not be finished.
    ReplayFailed {
        clip: u64,
        path: String,
        error: String,
    },
    /// A recording was allowed without asking, by what the person allowed this program for longer (`scope`: "session"
    /// or "always"): who (as the dialog names it), never a secret.
    ConsentAutoApproved {
        program: String,
        scope: &'static str,
    },
}

/// The short facts of a request, which the window keeps in view on lines of their own whatever the length of the rest:
/// what is captured (the source, the computer's sound, the microphone) and the file. Escaped like the description.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Facts {
    /// Who asks: the program at the other end of the connection, by its executable as the kernel says
    /// (`/proc/<pid>/exe`, never a name the program set) and pid; the window says it is Kalango Cast.
    pub program: String,
    pub source: String,
    pub desktop_audio: String,
    pub mic: String,
    /// The whole destination: the folder and the file (a file name alone could be in any folder).
    pub file: String,
    /// The programs whose sound is recorded, each on a track of its own (empty: none).
    pub app_audio: String,
    /// The media files whose sound is recorded, each on a track of its own (empty: none).
    pub media_audio: Vec<String>,
    /// The sounds also in files of their own, when asked (empty otherwise).
    pub iso_audio: String,
    /// The last seconds kept in memory, when asked (empty otherwise).
    pub replay: String,
    /// The request came from the window itself (the app that started this daemon, or the registered handler's own
    /// process): the server's word, from the identity of the connection, for the window to tell its own request.
    pub window: bool,
    /// For how long the person may allow it beyond this request: "session" and "always" for the window, "session" for
    /// one other program's process the service can be sure of (empty: only this request).
    pub scopes: Vec<&'static str>,
    /// Why it may be allowed only for this request, when so (empty otherwise).
    pub grant_note: String,
    /// One window recorded alone: (id, app) as the compositor listed it when the person was asked. The recording is held
    /// to that app (never to whichever app has the id when the answer comes); not told apart, the source line says it.
    pub(crate) windows: Vec<(u64, String)>,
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
    /// How long a new request waits for the consent handler to register, on a daemon that has a handler secret.
    pub handler_wait: Duration,
    /// The least time between two new questions to the person from programs other than the window.
    pub prompt_gap: Duration,
    /// How long a connection may stay without a request (the window's registered one excepted).
    pub idle: Duration,
    /// The most connections one program may hold at once (the window's own process excepted).
    pub per_peer: usize,
    /// How long another program's question stays before a new one from another program may replace it.
    pub read_time: Duration,
    /// How long the file system may take to say whether a requested file exists (a folder that hangs is refused).
    pub fs_wait: Duration,
    /// How long a reply may wait for a peer that does not read before the connection is dropped.
    pub write_wait: Duration,
    /// How long a program waits to ask again after the person said no (doubling with each no, up to `DENY_MAX`).
    pub deny_backoff: Duration,
}

impl Default for Limits {
    fn default() -> Self {
        Limits {
            line: MAX_LINE,
            connections: MAX_CONNECTIONS,
            ttl: CONSENT_TTL,
            handler_wait: HANDLER_WAIT,
            prompt_gap: PROMPT_GAP,
            idle: IDLE,
            per_peer: PER_PEER,
            read_time: READ_TIME,
            fs_wait: FS_WAIT,
            write_wait: WRITE_WAIT,
            deny_backoff: DENY_BACKOFF,
        }
    }
}

struct Pending {
    token: String,
    /// The request's public name (see [`Event::ConsentRequested`]).
    id: String,
    /// What the person was asked to approve (kept to hand it to a handler that registers later).
    what: String,
    facts: Facts,
    /// The request that was held (its parameters, as text): the approval is for this one only.
    fingerprint: String,
    /// Who asked (its process, by pid and start): the approval is for it, or for whoever shows the request's id (which
    /// only it was given).
    requester: Option<(u32, u64)>,
    /// That process's pidfd, when the kernel gave one: whether it is still there to use an approval.
    asker: Option<Arc<std::os::fd::OwnedFd>>,
    /// The executable it ran when it asked: the approval is used only by a process that runs that very file.
    exe: Option<Exe>,
    /// What allowing it for longer would be (who, and whether it captures the microphone and the computer's sound):
    /// none when it may be allowed only once.
    grant: Option<(Who, Sounds)>,
    created: Instant,
    approved: bool,
    wrong: u32,
    /// This approval was given back once already (after a start that failed for the environment): never twice.
    restored: bool,
}

impl Pending {
    /// The process that asked has ended (its pidfd says so): nobody can use its approval any more (only it was given
    /// the request's id). Unknown without a pidfd.
    fn asker_gone(&self) -> bool {
        self.asker.as_deref().is_some_and(|fd| !pidfd_alive(fd))
    }

    /// An approval that waits for nobody: given back after a failed start (its program got the failure and may or
    /// may not try again), or whose program has ended. It never makes anyone else wait (round "pedido preso": after an
    /// encoder that failed, every request was told for 2 minutes that another one was about to start).
    fn waits_for_nobody(&self) -> bool {
        self.approved && (self.restored || self.asker_gone())
    }
}

/// What a used-up approval was, to give it back after an environment failure.
#[derive(Clone)]
struct Approval {
    /// When the person gave it (the first approval's clock; a restore does not renew it).
    created: Instant,
    restored: bool,
    /// The request's id and who asked: a restored approval stays theirs.
    id: String,
    requester: Option<(u32, u64)>,
    asker: Option<Arc<std::os::fd::OwnedFd>>,
    exe: Option<Exe>,
    /// The window the approved request was held to ([`Facts::windows`]).
    windows: Vec<(u64, String)>,
}

/// The write side of a connection, shared between its own thread (replies) and the daemon (pushed events).
type SharedOut = Arc<Mutex<UnixStream>>;

/// What a request knows about the connection it came on.
pub struct ConnCtx {
    id: u64,
    uid: Option<u32>,
    /// The peer's process (`SO_PEERCRED`): who asked for a recording the person approves.
    pid: Option<u32>,
    /// When that process started (`/proc/<pid>/stat`, checked against a pidfd: see [`peer_process`]): with the pid,
    /// who it is (a pid given again to another process later is another one).
    start: Option<u64>,
    /// The executable it ran when the connection was accepted (see [`peer_process`]).
    exe: Option<Exe>,
    /// The pidfd of the process that connected (see [`peer_identity`]): whether it is still there.
    pidfd: Option<Arc<std::os::fd::OwnedFd>>,
    out: SharedOut,
}

/// What the process that made connection `c` runs now: `Err` when that process has ended (its pidfd says so: whoever
/// holds the socket now is somebody else). Without a pidfd the start is checked around the read instead.
fn current_exe(c: &ConnCtx) -> Result<Option<Exe>, RpcError> {
    let ended =
        || (-32000, tr("The program that connected has ended: another process holds its connection. Nothing is asked or allowed").to_string());
    let Some((pid, start)) = c.pid.zip(c.start) else { return Ok(None) };
    match &c.pidfd {
        Some(fd) => {
            if !pidfd_alive(fd) {
                return Err(ended());
            }
            let exe = exe_of(pid);
            if !pidfd_alive(fd) {
                return Err(ended());
            }
            Ok(exe)
        }
        None => Ok(exe_now(pid, start)),
    }
}

/// The connection registered as the consent handler.
struct HandlerSlot {
    conn: u64,
    out: SharedOut,
    /// Its process (pid and start): the window. Its own requests are the person's (they pressed Record): never held
    /// back by the flood limits, and never replaced by another program's.
    who: Option<(u32, u64)>,
}

/// Writes `v` and a newline to `out` in one write: formatting straight into the socket would send every piece of the JSON
/// on its own (one kernel buffer each), and a few events would then fill the socket of a handler that reads them a
/// moment later.
fn send_line(out: &SharedOut, v: &Value) -> bool {
    let mut v = v.clone();
    plainly(&mut v);
    let mut line = v.to_string();
    line.push('\n');
    lock(out).write_all(line.as_bytes()).is_ok()
}

/// Every text the service says, with the system's errors in plain words (never "os error N": round 36).
fn plainly(v: &mut Value) {
    match v {
        Value::String(s) if s.contains("(os error ") => *s = cast_core::text::humane(s),
        Value::Array(a) => a.iter_mut().for_each(plainly),
        Value::Object(o) => o.values_mut().for_each(plainly),
        _ => {}
    }
}

/// How long a pushed event may block on a handler that does not read before it is dropped as dead.
const PUSH_TIMEOUT: Duration = Duration::from_secs(1);

/// The real start ([`Recorder`]); in this crate's unit tests, its checks and its file only, then the error of a missing
/// compositor: a test never probes the machine's encoders or GPU (slow, and blocking for minutes under load while
/// another recording holds the encoder), nor opens a capture.
fn default_start(o: RecordOptions, notify: FailNotify) -> Result<Box<dyn Running>, StartError> {
    #[cfg(test)]
    {
        let _ = notify;
        let starting = Recorder::prepare(o)?;
        starting.undoer()();
        Err(StartError::environment("no compositor in the unit tests"))
    }
    #[cfg(not(test))]
    Recorder::start_notify(o, notify).map(|r| Box::new(r) as Box<dyn Running>)
}

/// Locks, whatever happened to the lock's last holder: a thread that panicked must not make the daemon answer "lock"
/// for ever (nor stop it from stopping the recording at exit). The data is plain state that every holder leaves
/// consistent before it can fail.
use crate::stats::lock;

/// What saves a marker (run with no lock of the daemon held).
pub type Saving = Box<dyn FnOnce() -> Result<(), String> + Send>;

/// A recording the daemon holds: a real [`Recorder`], or a stand-in in tests. None of it is ever called with the
/// daemon's lock held (round 36: a replay looked at the disk under it, and every call waited behind): the locked part
/// only decides which recording, from memory ([`Slot`]); what is asked of the recording is asked after, of its
/// [`Live`] side, or of the recording taken out of the slot.
pub trait Running: Send {
    /// What is asked of it while it runs, shared out of the slot.
    fn live(&self) -> Arc<dyn Live>;
    /// Set once the start is published (running): a replacement may now take the old recording's place. The daemon
    /// sets it with its lock held (a flag in memory, never a call into the recording).
    fn published_flag(&self) -> Arc<AtomicBool> {
        Arc::default()
    }
    /// What stops the capture, leaving the writer to `stop` (a recording that failed): stopping the capture joins
    /// threads and talks to the compositor.
    fn halt_handle(&self) -> Box<dyn FnOnce() + Send>;
    fn stop(self: Box<Self>) -> Result<(cast_mux::Summary, Status), String>;
    /// Ends a start that was cancelled: nothing it recorded is kept or put in place.
    fn cancel(self: Box<Self>) {
        let _ = self.stop();
    }
}

/// A running recording as it is asked about while it runs (a [`Running`]'s shared side): called with no lock of the
/// daemon held, from memory (docs/GRAVADOR-TEMPO.md item 6).
pub trait Live: Send + Sync {
    fn status(&self) -> Status;
    /// Marks this moment, or an earlier one already recorded (`at_s`: the Director's chapter): the marker, and what saves
    /// it (it may wait a while for the disk: the answer waits for it, no other call does).
    fn mark(&self, _label: &str, _at_s: Option<f64>) -> Result<(cast_core::markers::Marker, Saving), String> {
        Err(tr("This recording does not take markers").into())
    }
    /// Takes back a marker (the Director's undo): whether there was one, and what saves the list without it.
    fn unmark(&self, _at_s: f64, _label: &str) -> Result<(bool, Saving), String> {
        Err(tr("This recording does not take markers").into())
    }
    /// Pauses (`true`) or resumes (`false`) the recording.
    fn set_paused(&self, _paused: bool) -> Result<(), String> {
        Err(tr("This recording cannot be paused").into())
    }
    /// Mutes or unmutes the computer's sound and the microphone (`None`: as it is): what is muted now (the computer's
    /// sound, the microphone).
    fn set_muted(&self, desktop: Option<bool>, mic: Option<bool>) -> (bool, bool);
    /// A copy of the replay buffer (its last `last_s` seconds, or all of it) and where its clip goes.
    fn replay_snapshot(&self, _last_s: Option<u32>) -> Result<(cast_mux::Config, Vec<crate::replay::Sample>, PathBuf), String> {
        Err(tr("This recording has no replay buffer").into())
    }
    /// The live: what is recorded also goes to these destinations (with its own encoder under the quality governor when
    /// `governor` is given).
    fn live_start(&self, _dests: Vec<crate::live::Destination>, _governor: Option<crate::governor::GovernorAsk>) -> Result<(), String> {
        Err(tr("This recording cannot go live").into())
    }
    /// The live's quality governor: its ladder, rung and changes (None without one).
    fn live_governor(&self) -> Option<Value> {
        None
    }
    fn live_stop(&self) -> Result<Vec<crate::live::DestStatus>, String> {
        Err(tr("The live is not on").into())
    }
    fn live_status(&self) -> Vec<crate::live::DestStatus> {
        Vec::new()
    }
    /// A caption for the live's captions track (CEA-608 in the video), at the bottom of the picture or at its top.
    fn live_caption(&self, _text: &str, _top: bool, _spoken: Spoken) -> Result<(), String> {
        Err(tr("The live is not on").into())
    }
    /// Captures again the sources the recording lost that are back now: what became of each.
    fn relink(&self) -> Result<Vec<crate::scene::Relinked>, String> {
        Err(tr("This recording has no scenes").into())
    }
    /// Puts scene `index` of the recording's collection on the air.
    fn switch_scene(&self, _index: usize, _transition: crate::scene::Transition) -> Result<(), String> {
        Err(tr("This recording has no scenes").into())
    }
    /// The picture at `path` a layer on the air shows changed (see [`crate::scene::SceneCapture::refresh_picture`]):
    /// how many pictures show it anew.
    fn refresh_picture(&self, _path: &std::path::Path) -> Result<usize, String> {
        Ok(0)
    }
}

impl Running for Recorder {
    fn live(&self) -> Arc<dyn Live> {
        self.view()
    }
    fn published_flag(&self) -> Arc<AtomicBool> {
        self.view().placeable()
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
}

impl Live for crate::recorder::View {
    fn status(&self) -> Status {
        crate::recorder::View::status(self)
    }
    fn mark(&self, label: &str, at_s: Option<f64>) -> Result<(cast_core::markers::Marker, Saving), String> {
        crate::recorder::View::mark(self, label, at_s)
    }
    fn unmark(&self, at_s: f64, label: &str) -> Result<(bool, Saving), String> {
        Ok(crate::recorder::View::unmark(self, at_s, label))
    }
    fn set_paused(&self, paused: bool) -> Result<(), String> {
        if paused {
            self.pause()
        } else {
            self.resume()
        }
    }
    fn set_muted(&self, desktop: Option<bool>, mic: Option<bool>) -> (bool, bool) {
        crate::recorder::View::set_muted(self, desktop, mic)
    }
    fn replay_snapshot(&self, last_s: Option<u32>) -> Result<(cast_mux::Config, Vec<crate::replay::Sample>, PathBuf), String> {
        crate::recorder::View::replay_snapshot(self, last_s)
    }
    fn live_start(&self, dests: Vec<crate::live::Destination>, governor: Option<crate::governor::GovernorAsk>) -> Result<(), String> {
        crate::recorder::View::live_start(self, dests, governor)
    }
    fn live_governor(&self) -> Option<Value> {
        crate::recorder::View::live_governor(self)
    }
    fn live_stop(&self) -> Result<Vec<crate::live::DestStatus>, String> {
        crate::recorder::View::live_stop(self)
    }
    fn live_status(&self) -> Vec<crate::live::DestStatus> {
        crate::recorder::View::live_status(self)
    }
    fn live_caption(&self, text: &str, top: bool, spoken: Spoken) -> Result<(), String> {
        crate::recorder::View::live_caption(self, text, top, spoken)
    }
    fn switch_scene(&self, index: usize, transition: crate::scene::Transition) -> Result<(), String> {
        crate::recorder::View::switch_scene(self, index, transition)
    }
    fn relink(&self) -> Result<Vec<crate::scene::Relinked>, String> {
        crate::recorder::View::relink(self)
    }
    fn refresh_picture(&self, path: &std::path::Path) -> Result<usize, String> {
        crate::recorder::View::refresh_picture(self, path)
    }
}

/// What the compositor lists to record.
pub type SourceList = Arc<dyn Fn() -> Result<cast_capture::Sources, String> + Send + Sync>;

/// How the daemon starts a recording (the real one by default; tests plug a slow or failing one in).
pub type Starter = Arc<dyn Fn(RecordOptions, FailNotify) -> Result<Box<dyn Running>, StartError> + Send + Sync>;

/// A preview that shows a source, or a scene, in the person's app before a recording.
pub trait Previewing: Send {
    fn stop(&self);

    /// Shows `scene` instead, at once, from the captures running (a scene preview of the same size); an error when it
    /// cannot (the preview then starts anew).
    fn show(&self, _scene: &Scene) -> Result<(), String> {
        Err(tr("This preview shows no scene").into())
    }

    /// The picture at `path` a layer of the scene shown shows changed: how many pictures show it anew.
    fn refresh_picture(&self, _path: &std::path::Path) -> Result<usize, String> {
        Ok(0)
    }

    /// How the background blur of each source the scene shown blurs goes.
    fn blur_status(&self) -> Vec<crate::scene::BlurStatus> {
        Vec::new()
    }
}

impl Previewing for crate::recorder::Preview {
    fn stop(&self) {
        crate::recorder::Preview::stop(self);
    }

    fn show(&self, scene: &Scene) -> Result<(), String> {
        crate::recorder::Preview::show(self, scene)
    }

    fn refresh_picture(&self, path: &std::path::Path) -> Result<usize, String> {
        crate::recorder::Preview::refresh_picture(self, path)
    }

    fn blur_status(&self) -> Vec<crate::scene::BlurStatus> {
        crate::recorder::Preview::blur_status(self)
    }
}

/// What a preview is asked to show, with what the person approved of its sources (windows by their app, cameras by
/// their node's serial).
pub enum PreviewOf<'a> {
    Source(&'a Source, &'a Approved),
    /// A scene in its formats (16:9 alone, or with 9:16 and 1:1 side by side in each frame).
    Scene(&'a Scene, cast_core::FormatSet, &'a Approved),
}

/// Starts a preview (with the cursor or not) into the live picture's region (tests replace it; the default shows the
/// real capture).
pub type Previewer =
    Arc<dyn Fn(PreviewOf<'_>, bool, Option<&str>, Arc<cast_core::preview::Shared>) -> Result<Box<dyn Previewing>, String> + Send + Sync>;

/// The preview that is showing: what it shows (the request whole, and the sources it captures, with the cursor or
/// not and its windows' apps), and its run.
struct PreviewRun {
    key: String,
    shows: Vec<Source>,
    cursor: bool,
    /// Its windows' apps and its cameras' nodes, as approved.
    approved: Approved,
    /// A scene preview's canvas and its formats.
    canvas: Option<(u32, u32, cast_core::FormatSet)>,
    run: Box<dyn Previewing>,
}

impl PreviewRun {
    /// Whether a recording of `source` alone, with the cursor or not, captures exactly what this preview shows and the
    /// person approved: the same source and cursor, and a window still the app's it was when approved (`open`: the
    /// compositor's windows now; the rule of [`crate::scene::check_window`]: an id the compositor gave to another
    /// app's window since is not the window the person saw).
    /// A camera is the very node it was (`cameras`: the request's, resolved now).
    fn shows_exactly(&self, source: &Source, cursor: bool, open: &[cast_capture::screencast::Window], cameras: &[(String, u64)]) -> bool {
        self.canvas.is_none()
            && self.key == preview_key(source, cursor, cameras)
            && match source {
                Source::Window { id } => crate::scene::check_window(*id, &self.approved.windows, open).is_ok(),
                _ => true,
            }
    }

    /// Whether it already captures every one of `sources` as asked (the same cursor, each window still the same app's,
    /// each camera the same node): showing them in another arrangement captures nothing new. Pictures do not count: they
    /// are the person's own files.
    fn covers(&self, sources: &[Source], cursor: bool, approved: &Approved) -> bool {
        self.cursor == cursor
            && sources.iter().filter(|s| s.needs_consent()).all(|s| self.shows.contains(s))
            && approved.windows.iter().all(|w| self.approved.windows.contains(w))
            && approved.cameras.iter().all(|c| self.approved.cameras.contains(c))
    }
}

/// A preview nobody looked at for this long (the app's window left the screen, or the app went) stops by itself.
const PREVIEW_UNSEEN: Duration = Duration::from_secs(10);

/// What a preview shows: the source, the cursor and, a camera, the very node it is (a recording of the same source,
/// cursor and node may use its approval).
fn preview_key(source: &Source, cursor: bool, cameras: &[(String, u64)]) -> String {
    with_cameras(format!("preview {source:?} cursor={cursor}"), cameras)
}

/// What a scene preview shows: the whole scene (every layer, its place and its effects), the cursor and its cameras'
/// nodes. Never the key of a source's preview: a recording is never covered by a scene preview's approval.
fn scene_preview_key(scene: &Scene, formats: cast_core::FormatSet, cursor: bool, cameras: &[(String, u64)]) -> String {
    with_cameras(format!("preview scene {scene:?} formats={formats} cursor={cursor}"), cameras)
}

/// The formats a request asks for (`formats`: a list of "16:9", "9:16", "1:1"; 16:9 always), as a set.
fn formats_param(params: &Value) -> Result<cast_core::FormatSet, RpcError> {
    let bad = |m: String| (-32602, m);
    let mut set = cast_core::Format::Landscape.bit();
    let Some(v) = params.get("formats").filter(|v| !v.is_null()) else { return Ok(set) };
    let typed =
        || bad(trf("Invalid value in {where}: {hint}", &[("where", "formats".into()), ("hint", tr("a list of formats is expected").to_string())]));
    for f in v.as_array().ok_or_else(typed)? {
        let name = f.as_str().ok_or_else(typed)?;
        let f = cast_core::Format::parse(name).ok_or_else(|| {
            bad(trf(
                "Unknown value in {where}: {value} (accepted: {accepted})",
                &[("where", "formats".into()), ("value", quote_short(name)), ("accepted", "16:9, 9:16, 1:1".into())],
            ))
        })?;
        set |= f.bit();
    }
    Ok(set)
}

/// A key and the camera nodes (node name, serial) it is for.
fn with_cameras(key: String, cameras: &[(String, u64)]) -> String {
    if cameras.is_empty() {
        key
    } else {
        format!("{key} cameras={cameras:?}")
    }
}

/// What the compositor and PipeWire say about a request's sources, for the person to read and for the checks: its
/// windows by id (their app and title) and its cameras by node (their name). A source they told nothing about shows
/// its id or its node only.
#[derive(Clone, Debug, Default)]
struct Seen {
    windows: Vec<(u64, (String, String))>,
    /// Each the one node of its name now (its serial, and whether a program's).
    cameras: Vec<cast_capture::Camera>,
}

impl Seen {
    fn window(&self, id: u64) -> Option<(&str, &str)> {
        self.windows.iter().find(|(i, _)| *i == id).map(|(_, (a, t))| (a.as_str(), t.as_str()))
    }

    fn camera(&self, node: &str) -> Option<&cast_capture::Camera> {
        self.cameras.iter().find(|c| c.node == node)
    }

    /// What the person approves of these sources, held to at every capture: the windows' apps, the cameras' nodes.
    fn approved(&self) -> Approved {
        Approved {
            windows: self.windows.iter().map(|(id, (app, _))| (*id, app.clone())).collect(),
            cameras: self.cameras.iter().map(|c| (c.node.clone(), c.serial)).collect(),
        }
    }
}

/// The windows marked as private in a `privacy.set` (`marked`: a list of names, bounded).
fn marked_param(params: &Value) -> Result<Vec<String>, RpcError> {
    let bad = || (-32602, "marked".to_string());
    let list = match params.get("marked") {
        None => return Ok(Vec::new()),
        Some(v) => v.as_array().ok_or_else(bad)?,
    };
    if list.len() > crate::privacy::MAX_MARKED {
        return Err(bad());
    }
    list.iter().map(|t| t.as_str().filter(|t| t.chars().count() <= crate::privacy::MAX_TEXT).map(str::to_string).ok_or_else(bad)).collect()
}

/// A scene's sources, each once.
fn scene_sources(scene: &Scene) -> Vec<Source> {
    let mut out: Vec<Source> = Vec::new();
    for l in &scene.layers {
        if !out.contains(&l.source) {
            out.push(l.source.clone());
        }
    }
    out
}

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
        /// What is muted in it already (`audio.mute` while it starts: the panic key), from its first sample.
        mutes: crate::recorder::MuteSwitch,
    },
    Running {
        id: u64,
        rec: Box<dyn Running>,
        /// Its shared side: what a call asks of it is asked after the lock is let go.
        live: Arc<dyn Live>,
        /// The `recording_failed` event went out already.
        notified: bool,
    },
    /// A recording being stopped (`record.stop`): its capture halts (its threads and the compositor, never the disk);
    /// then its file goes to be finished on a thread of its own ([`Core::finish_off`]) and the place is free. A new
    /// recording waits only for the capture's halt.
    Stopping { id: u64 },
}

/// A recording stopped, or that failed, whose file is being finished on disk on a thread of its own (the rest of the
/// mux's queue, the publisher, the last sync, the durations and the seek index, the ISO files, a replacement's place:
/// docs/GRAVADOR-TEMPO.md, item 6). The daemon's place is free meanwhile.
struct FinishingRec {
    id: u64,
    path: String,
    /// The failure it ended with (a recording that failed), said while it is finished.
    error: Option<String>,
    done: Arc<Done>,
    /// A replay clip (not a recording).
    clip: bool,
}

/// What finishes a file (a recording's stop, a clip's writing).
type Finishing = Box<dyn FnOnce() -> Result<(cast_mux::Summary, Status), String> + Send>;

/// What a recording's finish ended with, for whoever waits on it.
#[derive(Default)]
struct Done {
    result: Mutex<Option<Result<(cast_mux::Summary, Status), String>>>,
    ended: std::sync::Condvar,
}

impl Done {
    /// The finish's result, if it ends within `max`.
    fn wait(&self, max: Duration) -> Option<Result<(cast_mux::Summary, Status), String>> {
        let r = lock(&self.result);
        let (r, _) = self.ended.wait_timeout_while(r, max, |r| r.is_none()).unwrap_or_else(|e| e.into_inner());
        r.clone()
    }
}

/// Whom a finish tells when it ends.
enum Tell {
    /// A stopped recording: `recording_stopped` (with its length), or `recording_failed` if its end failed and the person
    /// was not told of a failure already.
    Stopped { notified: bool },
    /// A recording that failed: its final word (where what it recorded was kept) is the daemon's last failure, and
    /// `recording_failed` says it.
    Failed { error: String },
    /// Nobody (the person was told already).
    Nobody,
    /// A replay clip: `replay_saved` (with its length) or `replay_failed`.
    Clip,
}

#[cfg(test)]
thread_local! {
    /// Test seam: on this thread, no thread can be made to finish a file (a process out of threads).
    static NO_FINISHER: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// A thread to finish a file on.
fn spawn_finisher(work: impl FnOnce() + Send + 'static) -> std::io::Result<std::thread::JoinHandle<()>> {
    #[cfg(test)]
    if NO_FINISHER.with(std::cell::Cell::get) {
        return Err(std::io::Error::from_raw_os_error(libc::EAGAIN));
    }
    std::thread::Builder::new().name("cast-finish".into()).spawn(work)
}

/// How many clips' ends `record.status` keeps saying.
const CLIPS_KEPT: usize = 16;

/// How long `record.stop` waits for the file to be finished before it answers that it is being finished on disk (a
/// healthy disk finishes in well under a second; a stuck one never does, and no call waits on it).
pub const STOP_ANSWER_WAIT: Duration = Duration::from_secs(5);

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
            let mut slot = self.core.slot.lock();
            if matches!(&*slot, Slot::Stopping { id: i } if *i == self.id) {
                *slot = Slot::Idle;
            }
        }
        self.core.changed.notify_all();
    }
}

/// The daemon's one lock: which recording is where ([`Slot`]). What is done with it held is decided from memory only:
/// nothing reachable from it touches the filesystem nor calls into a recording (docs/GRAVADOR-TEMPO.md item 6, round
/// 36). It can be taken only through [`SlotLock::lock`], and in the tests every filesystem syscall made with it held is
/// seen (`lockwatch`).
struct SlotLock(Mutex<Slot>);

/// The daemon's lock, held.
struct SlotGuard<'a>(Option<std::sync::MutexGuard<'a, Slot>>);

impl SlotLock {
    fn lock(&self) -> SlotGuard<'_> {
        let g = lock(&self.0);
        #[cfg(all(test, target_os = "linux", target_arch = "x86_64"))]
        crate::lockwatch::holding();
        SlotGuard(Some(g))
    }
}

impl SlotGuard<'_> {
    /// Lets the lock go while `busy` holds (at most `wait`), waiting on `cv`; holds it again after.
    fn wait_while(mut self, cv: &std::sync::Condvar, wait: Duration, busy: impl FnMut(&mut Slot) -> bool) -> Self {
        let g = self.0.take().expect("held");
        #[cfg(all(test, target_os = "linux", target_arch = "x86_64"))]
        crate::lockwatch::released();
        let g = match cv.wait_timeout_while(g, wait, busy) {
            Ok((g, _)) => g,
            Err(poisoned) => poisoned.into_inner().0,
        };
        #[cfg(all(test, target_os = "linux", target_arch = "x86_64"))]
        crate::lockwatch::holding();
        SlotGuard(Some(g))
    }
}

impl Drop for SlotGuard<'_> {
    fn drop(&mut self) {
        if self.0.is_some() {
            #[cfg(all(test, target_os = "linux", target_arch = "x86_64"))]
            crate::lockwatch::released();
        }
    }
}

impl std::ops::Deref for SlotGuard<'_> {
    type Target = Slot;
    fn deref(&self) -> &Slot {
        self.0.as_ref().expect("held")
    }
}

impl std::ops::DerefMut for SlotGuard<'_> {
    fn deref_mut(&mut self) -> &mut Slot {
        self.0.as_mut().expect("held")
    }
}

/// What the recording's own threads and the trusted channels share (a recording that fails reaches the person from
/// its writer thread, so this lives behind an `Arc`).
struct Core {
    slot: SlotLock,
    /// The live picture's region (made on first use; only the person's app receives it).
    preview: std::sync::OnceLock<Option<Arc<cast_core::preview::Shared>>>,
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
    /// The bandwidth test under way, if one is (its stop: the daemon's end sets it); one at a time.
    bandwidth: Mutex<Option<Arc<AtomicBool>>>,
    /// Held while a live starts and while its watcher decides to end (never the daemon's lock: the live is asked with no
    /// lock of the daemon held): a live started as the watcher ends is watched all the same.
    live_turn: Mutex<()>,
    /// What a test runs as the watcher is ending (the moment a live.start could slip in).
    #[cfg(test)]
    watch_exit: Mutex<Option<Box<dyn Fn() + Send>>>,
    handler: Mutex<Option<HandlerSlot>>,
    /// The connection of a handler dropped because it could not take an event (its socket broken, or not read): the
    /// person's app as good as gone. Its closing, or its silence, ends the live it started as if it were still the
    /// handler; a new handler clears it.
    lost_handler: Mutex<Option<u64>>,
    /// Signalled when a handler registers (a request waiting for one goes on).
    handler_set: std::sync::Condvar,
    /// The daemon has a handler secret (the app started it): consent events go to the handler only, never to the hook.
    handler_only: AtomicBool,
    hook: Option<Hook>,
    /// Where this daemon's ids begin (every id it gives is above it): said in `capabilities`, so that two lives of the
    /// service can be told apart from outside.
    ids_from: u64,
    next_id: AtomicU64,
    /// The daemon is exiting: no new recording starts.
    shutting_down: AtomicBool,
    /// Signalled when a start ends (a shutdown waits on it).
    changed: std::sync::Condvar,
    /// The final word of the last recording that failed (where what it recorded was kept), for a stop that waited, and
    /// its place in [`Core::error_seq`]. Only a recording that starts takes it away: a request never does (round F8: any
    /// program could hide another's failure from everybody by asking for a recording that is refused).
    last_failed: Mutex<Option<(u64, String, u64)>>,
    /// The newest `record.start` of each program that started nothing (its folder, the person's denial, its expiry…),
    /// by who asked, with its place in [`Core::error_seq`]: `record.status` says it to that program alone, when it is
    /// newer than the last recording's failure. At most [`START_ERRORS`], the oldest forgotten first.
    start_errors: Mutex<std::collections::VecDeque<RefusedStart>>,
    /// The order of the errors `record.status` may say (the newest is said).
    error_seq: AtomicU64,
    /// What the last recording stopped here covered (its file, who it is, its last stretch without a pause and its media
    /// time at the end): `record.status` says it after the stop, so what was said up to the stop is placed in it.
    last_recording: Mutex<Option<Value>>,
    /// Recordings whose files are being finished on disk, each on a thread of its own.
    finishing: Mutex<Vec<FinishingRec>>,
    /// How the last clips ended, in the service's word (for `record.status`: a client that did not hear the event
    /// learns it there, never from the file).
    clips_ended: Mutex<std::collections::VecDeque<Value>>,
    /// The names the clips being made go by (claimed in memory before tried on disk), and whose (the clip's id): no two
    /// clips at work ever go by one name (round 36); each clip's go when it ends (round 37: the set only grew), its file
    /// at the name (if any) keeps the name taken from then on, and its id names it in what is said of it.
    clip_names: Mutex<std::collections::HashMap<PathBuf, u64>>,
    /// Calls being handled or answered right now (the daemon's end waits for their answers to go out).
    answering: std::sync::atomic::AtomicUsize,
    /// The preview showing a source in the person's app before a recording, at most one.
    previewing: Mutex<Option<PreviewRun>>,
    /// One preview start at a time.
    preview_starting: Mutex<()>,
    /// The watcher that stops a preview nobody looks at is running.
    preview_watching: AtomicBool,
    /// How long a preview may go unseen before it stops ([`PREVIEW_UNSEEN`]; tests shorten it).
    preview_unseen: Duration,
    /// Who started the recording that runs: the only program, with the window, that may pause, resume, mark, save a
    /// replay of or stop it.
    started_by: Mutex<Option<StartedBy>>,
}

/// The program that started a recording: its process (pid and start), its executable, and whether it was the window.
#[derive(Clone, Debug, Default)]
struct StartedBy {
    requester: Option<(u32, u64)>,
    exe: Option<Exe>,
    window: bool,
}

impl Default for Core {
    fn default() -> Self {
        let ids_from = instance_base();
        Core {
            slot: SlotLock(Mutex::new(Slot::Idle)),
            handler: Mutex::new(None),
            lost_handler: Mutex::new(None),
            live_turn: Mutex::new(()),
            handler_set: std::sync::Condvar::new(),
            handler_only: AtomicBool::new(false),
            hook: None,
            ids_from,
            next_id: AtomicU64::new(ids_from),
            shutting_down: AtomicBool::new(false),
            preview: std::sync::OnceLock::new(),
            live_seen: Mutex::new(None),
            live_watch: (LIVE_WATCH_EVERY, LIVE_UNSEEN),
            live_ended: Mutex::new(None),
            live_by_app: AtomicBool::new(false),
            watching: AtomicBool::new(false),
            bandwidth: Mutex::new(None),
            #[cfg(test)]
            watch_exit: Mutex::new(None),
            changed: std::sync::Condvar::new(),
            last_failed: Mutex::new(None),
            start_errors: Mutex::new(std::collections::VecDeque::new()),
            error_seq: AtomicU64::new(0),
            last_recording: Mutex::new(None),
            finishing: Mutex::new(Vec::new()),
            clips_ended: Mutex::new(std::collections::VecDeque::new()),
            clip_names: Mutex::new(std::collections::HashMap::new()),
            started_by: Mutex::new(None),
            answering: std::sync::atomic::AtomicUsize::new(0),
            previewing: Mutex::new(None),
            preview_starting: Mutex::new(()),
            preview_watching: AtomicBool::new(false),
            preview_unseen: PREVIEW_UNSEEN,
        }
    }
}

impl Core {
    /// Tells the trusted channels: the registered UI first (every event), then the hook (the terminal) with everything
    /// except a consent event the UI took. On a daemon with a handler secret, consent events never reach the hook at
    /// all: the app that started it sends its terminal to a log file other programs of the person can read. Returns
    /// whether the UI got the event.
    fn emit(&self, e: Event) -> bool {
        // (what it says of a failure, in plain words: to the handler and to the terminal alike)
        let e = match e {
            Event::RecordingFailed { path, error } => Event::RecordingFailed { path, error: cast_core::text::humane(&error) },
            Event::ReplayFailed { clip, path, error } => Event::ReplayFailed { clip, path, error: cast_core::text::humane(&error) },
            e => e,
        };
        let delivered = self.push_to_handler(&e);
        let consent = matches!(e, Event::ConsentRequested { .. } | Event::ConsentSuperseded { .. });
        if consent && (delivered || self.handler_only.load(Ordering::Acquire)) {
            return delivered;
        }
        if let Some(h) = &self.hook {
            h(&e);
        }
        delivered
    }

    /// Sends an event to the consent handler; a handler that cannot take it is dropped (the terminal takes over).
    /// Written with the handler's lock let go (round 36: it was held through the write, and with a handler that does
    /// not read every call waited behind it, up to the write's timeout: each asks whether its caller is the window);
    /// only the handler's own connection waits for its turn.
    fn push_to_handler(&self, e: &Event) -> bool {
        let Some(out) = lock(&self.handler).as_ref().map(|h| h.out.clone()) else { return false };
        let note = json!({"jsonrpc": "2.0", "method": "event", "params": event_json(e)});
        let sent = send_line(&out, &note);
        if !sent {
            // dropped, if it is still that handler (one that registered meanwhile stays): the person's app as good as
            // gone, for the live it started (see `lost_handler`)
            let mut slot = lock(&self.handler);
            if let Some(h) = slot.as_ref().filter(|h| Arc::ptr_eq(&h.out, &out)) {
                *lock(&self.lost_handler) = Some(h.conn);
                *slot = None;
            }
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
            // the live's turn (not the daemon's lock): a live.start waits for this look to end
            let turn = lock(&me.live_turn);
            // which recording, with the daemon's lock; its live asked without it
            let live = match &*me.slot.lock() {
                Slot::Running { live, .. } => Some(live.clone()),
                _ => None,
            };
            let on = live.as_ref().is_some_and(|l| l.live_status().iter().any(|d| d.state != "stopped"));
            let (done, ended) = match live {
                Some(live) if on => {
                    let unseen = lock(&me.live_seen).is_none_or(|t| t.elapsed() > unseen_after);
                    // only a live the person's app started is expected to be asked about (without the app, or for a
                    // live a script started under Allow, nothing asks)
                    let app_was_there = lock(&me.handler).is_some() || lock(&me.lost_handler).is_some();
                    if unseen && app_was_there && me.live_by_app.load(Ordering::Acquire) {
                        let _ = live.live_stop();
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
                // off while the live's turn is still held: a live.start (which holds it to start the live) either comes
                // before (and this watcher, still on, sees its live at the next look) or after (and starts another)
                me.watching.store(false, Ordering::Release);
                drop(turn);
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

    /// The live picture's region, made on first use (None where no memfd can be made).
    fn preview_region(&self) -> Option<Arc<cast_core::preview::Shared>> {
        self.preview.get_or_init(|| cast_core::preview::Shared::create().ok().map(Arc::new)).clone()
    }

    /// Stops the preview, if one shows (outside the lock: the compositor may take a moment).
    fn stop_preview(&self) {
        let run = lock(&self.previewing).take();
        if let Some(p) = run {
            p.run.stop();
            crate::give_back_memory("a preview");
        }
    }

    /// Once: a watcher that stops a preview nobody looked at for [`PREVIEW_UNSEEN`] (the app says it looks every few
    /// seconds while it shows the picture), and any preview when the daemon ends.
    fn watch_preview(self: &Arc<Self>) {
        if self.preview_watching.swap(true, Ordering::AcqRel) {
            return;
        }
        let core = self.clone();
        let _ = std::thread::Builder::new().name("cast-preview-watch".into()).spawn(move || {
            let mut unseen = Duration::ZERO;
            loop {
                std::thread::sleep(Duration::from_millis(500));
                let showing = lock(&core.previewing).is_some();
                let wanted = core.preview_region().is_some_and(|r| r.wanted(cast_core::clock::monotonic_ns()));
                unseen = if !showing || wanted { Duration::ZERO } else { unseen + Duration::from_millis(500) };
                if core.shutting_down.load(Ordering::Acquire) || unseen >= core.preview_unseen {
                    core.stop_preview();
                    unseen = Duration::ZERO;
                }
                if core.shutting_down.load(Ordering::Acquire) {
                    return;
                }
            }
        });
    }

    /// Recording `id` failed for good (its writer thread says so): it is finished now (its capture stopped, what it
    /// recorded closed and kept), and the person is told why and where what was recorded is (a replacement that could
    /// not take the old one's place keeps it under a name of its own: never just the old file's name).
    fn recording_failed(self: &Arc<Self>, id: u64, error: String) {
        let (rec, live) = {
            let mut slot = self.slot.lock();
            match &mut *slot {
                Slot::Starting { id: i, failed, .. } if *i == id => {
                    failed.get_or_insert(error.clone());
                    return;
                }
                Slot::Running { id: i, notified, .. } if *i == id && !*notified => match std::mem::take(&mut *slot) {
                    Slot::Running { rec, live, .. } => (rec, live),
                    _ => return,
                },
                _ => return,
            }
        };
        self.changed.notify_all();
        drop(live);
        // finished off the writer thread, on a thread of its own: the place is free at once (a new recording may start),
        // `record.status` says it is being finished and why, and the person is told its final word when it ends
        self.finish_off(id, rec, Tell::Failed { error });
    }

    /// Finishes recording `id`'s file on a thread of its own (docs/GRAVADOR-TEMPO.md, item 6: no call of the daemon
    /// waits on the disk): listed in [`Core::finishing`] until it ends, then `tell` is told, and whoever waits on the
    /// returned [`Done`] wakes.
    fn finish_off(self: &Arc<Self>, id: u64, rec: Box<dyn Running>, tell: Tell) -> Arc<Done> {
        let path = rec.live().status().path;
        self.finish_with(id, path, tell, Box::new(move || rec.stop()))
    }

    /// Finishes `path` with `work` on a thread of its own, listed in [`Core::finishing`] until it ends (a recording's
    /// file, or a replay clip: no call waits on the disk), then `tell` is told.
    fn finish_with(self: &Arc<Self>, id: u64, path: String, tell: Tell, work: Finishing) -> Arc<Done> {
        let error = match &tell {
            Tell::Failed { error } => Some(error.clone()),
            _ => None,
        };
        let done = Arc::new(Done::default());
        lock(&self.finishing).push(FinishingRec { id, path: path.clone(), error, done: done.clone(), clip: matches!(tell, Tell::Clip) });
        let (me, d2) = (self.clone(), done.clone());
        let failed = matches!(tell, Tell::Failed { .. });
        let work = move || {
            // a panic while finishing is the recording's failure (one that failed keeps its first reason), never a
            // recording listed for good
            let r = std::panic::catch_unwind(std::panic::AssertUnwindSafe(work))
                .unwrap_or_else(|p| Err(if failed { String::new() } else { cast_capture::guard::panic_text(&*p) }));
            me.finished(id, path, tell, r, &d2);
        };
        if let Err(e) = spawn_finisher(work) {
            // no thread to finish it on: what it recorded is where the recovery finds it, and the person is told, as
            // what it is (round 36: a clip was told as a recording stopped)
            let (path, failed, clip) =
                lock(&self.finishing).iter().find(|f| f.id == id).map(|f| (f.path.clone(), f.error.clone(), f.clip)).unwrap_or_default();
            let tell = match (clip, failed) {
                (true, _) => Tell::Clip,
                (false, Some(error)) => Tell::Failed { error },
                (false, None) => Tell::Stopped { notified: false },
            };
            let why = trf("no thread could be made to finish it ({why})", &[("why", e.to_string())]);
            let why = if clip { format!("{}: {why}", tr("The clip could not be saved")) } else { why };
            self.finished(id, path, tell, Err(why), &done);
        }
        done
    }

    /// The error `record.status` says to `reader`: the newest of the last recording's failure and the reader's own last
    /// request that started nothing.
    fn newest_error(&self, reader: Option<(u32, u64)>) -> Option<String> {
        let failed = lock(&self.last_failed).as_ref().map(|(_, e, seq)| (*seq, e.clone()));
        let own = reader.and_then(|r| lock(&self.start_errors).iter().find(|(who, ..)| *who == r).map(|(_, seq, e)| (*seq, e.clone())));
        match (failed, own) {
            (Some(f), Some(o)) => Some(if o.0 > f.0 { o.1 } else { f.1 }),
            (f, o) => f.or(o).map(|(_, e)| e),
        }
    }

    /// `who`'s request started nothing, saying `msg`: its newest error from now on (for it alone).
    fn note_start_error(&self, who: Option<(u32, u64)>, msg: &str) {
        let Some(who) = who else { return };
        // only the words: what follows a mark is for the answer's data
        let words = [ID_MARK, CLIP_MARK, ENDED_MARK].into_iter().fold(msg, |m, mark| m.split(mark).next().unwrap_or(m));
        let mut errors = lock(&self.start_errors);
        errors.retain(|(w, ..)| *w != who);
        if errors.len() >= START_ERRORS {
            errors.pop_front();
        }
        errors.push_back((who, self.error_seq.fetch_add(1, Ordering::Relaxed), words.to_string()));
    }

    /// `who` asks again: its own last request's error is not its newest any more.
    fn forget_start_error(&self, who: Option<(u32, u64)>) {
        if let Some(who) = who {
            lock(&self.start_errors).retain(|(w, ..)| *w != who);
        }
    }

    /// Recording `id`'s finish ended with `r`: the event first, then it leaves the list, then whoever waits is answered.
    fn finished(&self, id: u64, path: String, tell: Tell, r: Result<(cast_mux::Summary, Status), String>, done: &Done) {
        // a recording ended (not a clip of it): a request refused before it is not the newest error any more (a program
        // whose second start was refused while it recorded is not told that refusal once its recording ends)
        if !matches!(tell, Tell::Clip) {
            lock(&self.start_errors).clear();
        }
        let r = match tell {
            Tell::Failed { error } => {
                // its final word: what finishing it said (where it was kept), or the failure itself
                let word = match r {
                    Err(e) if !e.is_empty() => e,
                    _ => error,
                };
                *lock(&self.last_failed) = Some((id, word.clone(), self.error_seq.fetch_add(1, Ordering::Relaxed)));
                self.emit(Event::RecordingFailed { path, error: word.clone() });
                Err(word)
            }
            Tell::Stopped { notified } => {
                match &r {
                    Ok((summary, _)) => {
                        self.emit(Event::RecordingStopped { path, duration_ms: summary.duration_ns / 1_000_000 });
                    }
                    Err(e) if !notified => {
                        self.emit(Event::RecordingFailed { path, error: e.clone() });
                    }
                    Err(_) => {}
                }
                r
            }
            Tell::Nobody => r,
            Tell::Clip => {
                // (where it really went: its name is made on its thread); its end kept for the status before it
                // leaves the list, so whoever looks finds one or the other
                let path = self.finishing_path(id).unwrap_or(path);
                let said = match &r {
                    Ok((summary, _)) => json!({"id": id, "path": path, "saved": true, "duration_s": summary.duration_ns as f64 / 1e9}),
                    Err(e) => json!({"id": id, "path": path, "saved": false, "error": e}),
                };
                // its names are free again (its file, if any, keeps the one it went to taken on disk)
                lock(&self.clip_names).retain(|_, whose| *whose != id);
                {
                    let mut ended = lock(&self.clips_ended);
                    ended.push_back(said);
                    while ended.len() > CLIPS_KEPT {
                        ended.pop_front();
                    }
                }
                match &r {
                    Ok((summary, _)) => self.emit(Event::ReplaySaved { clip: id, path, duration_ms: summary.duration_ns / 1_000_000 }),
                    Err(e) => self.emit(Event::ReplayFailed { clip: id, path, error: e.clone() }),
                };
                r
            }
        };
        // off the list before whoever waits is answered: a stop told how it ended never sees it listed after
        lock(&self.finishing).retain(|f| f.id != id);
        *lock(&done.result) = Some(r);
        done.ended.notify_all();
        self.changed.notify_all();
        // the recording's threads are over and its file is finished: what they freed goes back to the system (here, on
        // the thread that finished it: no call waits for it)
        crate::give_back_memory("a recording");
    }

    /// Where the file being finished as `id` really goes (a clip, once its name is made).
    fn renamed(&self, id: u64, path: String) {
        if let Some(f) = lock(&self.finishing).iter_mut().find(|f| f.id == id) {
            f.path = path;
        }
    }

    /// Where the file being finished as `id` goes, while it is listed.
    fn finishing_path(&self, id: u64) -> Option<String> {
        lock(&self.finishing).iter().find(|f| f.id == id).map(|f| f.path.clone())
    }

    /// What is being finished on disk, for `record.status`: the paths, and of a recording that failed, why.
    fn finishing_json(&self) -> Option<Value> {
        let list = lock(&self.finishing);
        (!list.is_empty()).then(|| {
            Value::Array(
                list.iter()
                    .map(|f| match (&f.error, f.clip) {
                        (Some(e), _) => json!({"path": f.path, "error": e}),
                        (None, true) => json!({"path": f.path, "clip": true, "id": f.id}),
                        (None, false) => json!({"path": f.path}),
                    })
                    .collect(),
            )
        })
    }

    /// Waits up to `max` for every file being finished to end.
    fn wait_finished(&self, max: Duration) {
        let end = Instant::now() + max;
        while !lock(&self.finishing).is_empty() && Instant::now() < end {
            std::thread::sleep(Duration::from_millis(10));
        }
    }
}

/// The places (connections) taken: by the window, by everybody else, and by each other program (pid).
#[derive(Default)]
struct Places {
    window: usize,
    others: usize,
    per_pid: std::collections::HashMap<u32, usize>,
}

impl Places {
    fn take(&mut self, window: bool, pid: u32) {
        if window {
            self.window += 1;
        } else {
            self.others += 1;
            *self.per_pid.entry(pid).or_insert(0) += 1;
        }
    }

    fn give_back(&mut self, window: bool, pid: u32) {
        if window {
            self.window = self.window.saturating_sub(1);
            return;
        }
        self.others = self.others.saturating_sub(1);
        if let Some(n) = self.per_pid.get_mut(&pid) {
            *n -= 1;
            if *n == 0 {
                self.per_pid.remove(&pid);
            }
        }
    }
}

/// A program as the person knows it from the dialog: its executable (the file), or its process when that is hidden.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
enum ProgramKey {
    Exe(u64, u64),
    Process(Option<(u32, u64)>),
}

impl ProgramKey {
    fn of(exe: Option<&Exe>, requester: Option<(u32, u64)>) -> Self {
        match exe {
            Some(e) => ProgramKey::Exe(e.dev, e.ino),
            None => ProgramKey::Process(requester),
        }
    }
}

/// The person's no's to one program.
#[derive(Clone, Copy, Debug)]
struct Refusal {
    denials: u32,
    until: Instant,
    /// "Deny and do not ask again": not asked again while this service runs.
    blocked: bool,
}

/// How long a program waits after its `n`th no in a row: `base`, doubled each time, at most [`DENY_MAX`].
fn deny_wait(base: Duration, n: u32) -> Duration {
    base.saturating_mul(1u32 << n.saturating_sub(1).min(16)).min(DENY_MAX)
}

/// Places kept for the window: programs other than it never take the last ones, however many processes they are.
pub const WINDOW_PLACES: usize = 4;

/// Whether a new connection gets a place, and why not. The window (the app that started the daemon, or its registered
/// handler) may use every place; where there is a window (`reserve`), all the other programs together (a program that
/// forks is still one of them) at most `connections - WINDOW_PLACES`; and each of them (by pid) at most `per_peer`.
fn admit(window: bool, reserve: bool, places: &Places, pid: u32, limits: &Limits) -> Option<&'static str> {
    if places.window + places.others >= limits.connections {
        return Some(tr("Too many connections"));
    }
    if window {
        return None;
    }
    let others_max = if reserve { limits.connections.saturating_sub(WINDOW_PLACES) } else { limits.connections };
    if places.others >= others_max {
        return Some(tr("Too many connections"));
    }
    if places.per_pid.get(&pid).copied().unwrap_or(0) >= limits.per_peer {
        return Some(tr("Too many connections from one program"));
    }
    None
}

/// The daemon's state: at most one recording.
/// Destinations of one live, at most.
const MAX_DESTINATIONS: usize = 8;
/// Pictures one `scene.picture` refreshes, at most (the captions: one per format, for the recording and the preview).
const MAX_REFRESHED_PICTURES: usize = 16;
/// Characters of one live caption, at most (the Captions page keeps 400).
const MAX_LIVE_CAPTION: usize = 600;

#[derive(Default)]
pub struct Daemon {
    core: Arc<Core>,
    starter: Option<Starter>,
    previewer: Option<Previewer>,
    /// Test seam: a wait between handling a call and writing its answer (a slow write).
    #[cfg(test)]
    answer_delay: Duration,
    /// Test seam: how long the daemon's end waits for files being finished (None: [`SHUTDOWN_WAIT`]).
    #[cfg(test)]
    shutdown_wait: Option<Duration>,
    /// Test seam: while set, a clip's writing does not end (its disk does not finish anything).
    #[cfg(test)]
    clip_stuck: Option<Arc<AtomicBool>>,
    /// Where the list of sources comes from (the compositor by default; tests plug a fixed list in).
    sources: Option<SourceList>,
    /// Where the list of sound devices comes from (PipeWire by default; tests plug a fixed list in).
    devices: Option<DeviceList>,
    /// Whether a file exists (the file system by default; tests plug a slow one in).
    file_exists: Option<FileExists>,
    /// File-system checks of programs other than the window waiting now.
    fs_checks: Arc<AtomicU64>,
    pending: Mutex<Option<Pending>>,
    /// How the last requests ended without starting (denied, expired, replaced, withdrawn), by their ids: the program
    /// that waits for one is told which, never a guess (critic r1: a denial read "answered, replaced or expired").
    ended: Mutex<std::collections::VecDeque<(String, Ended, Instant)>>,
    pub dbus_address: Option<String>,
    pub consent: Consent,
    limits: Limits,
    next_conn: AtomicU64,
    /// The secret the app that spawned us passed over a pipe; a handler must present it.
    handler_secret: Option<String>,
    /// When each program (other than the window) may put its next question to the person.
    next_question: Mutex<std::collections::HashMap<Option<(u32, u64)>, Instant>>,
    /// What the person said to each program (by its executable, as the dialog names it): how many times no, until
    /// when it waits, and whether they asked not to be asked again by it while this service runs.
    refusals: Mutex<std::collections::HashMap<ProgramKey, Refusal>>,
    /// What the person allowed for longer than one request ("this session", "always for this app").
    grants: Grants,
    /// Test seam: Yama's `ptrace_scope` as the tests set it (none: the system's).
    #[cfg(test)]
    ptrace_scope: Option<Option<String>>,
    /// Held through a start's consent step (the check, the compositor, the holding): two starts never decide at once.
    asking: Mutex<()>,
    /// The places taken (connections).
    places: Mutex<Places>,
    /// The app that started this daemon (pid and start), from the secret's socket pair: the window, before it registers
    /// too.
    owner: Option<(u32, u64)>,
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

    /// Replaces how the file system is asked whether a file exists (tests).
    pub fn with_file_exists(mut self, f: FileExists) -> Self {
        self.file_exists = Some(f);
        self
    }

    /// Whether a recording can go to `path` ([`crate::recorder::check_output_path`]: its folder there and writable,
    /// nothing at `path` unless `overwrite`) and whether it would replace a file, asked of the file system before the
    /// person is asked anything (they never approve a recording that could not be written). Asked on a thread of its
    /// own and waited for at most `fs_wait`: a folder that never answers (a network or FUSE mount that hangs) costs this
    /// request a refusal, never the daemon (no lock is held, other requests go on). Programs other than the window have
    /// at most `MAX_FS_CHECKS` checks waiting at once.
    fn path_within(&self, path: &Path, overwrite: bool, window: bool) -> Result<bool, RpcError> {
        let stuck = || {
            (
                -32000,
                trf(
                    "The folder of {path} does not answer (a network or FUSE folder that hangs?): nobody was asked",
                    &[("path", quote_short(&path.display().to_string()))],
                ),
            )
        };
        let counted = !window;
        if counted && self.fs_checks.fetch_add(1, Ordering::AcqRel) >= MAX_FS_CHECKS as u64 {
            self.fs_checks.fetch_sub(1, Ordering::AcqRel);
            return Err(stuck());
        }
        let (tx, rx) = std::sync::mpsc::channel();
        let (p, check, checks) = (path.to_path_buf(), self.file_exists.clone(), self.fs_checks.clone());
        let spawned = std::thread::Builder::new().name("cast-fs-check".into()).spawn(move || {
            let r = match check {
                // (the tests' file system: whether a file is there)
                Some(f) => Ok(f(&p)),
                None => crate::recorder::check_output_path(&p, overwrite),
            };
            if counted {
                checks.fetch_sub(1, Ordering::AcqRel);
            }
            let _ = tx.send(r);
        });
        if spawned.is_err() {
            if counted {
                self.fs_checks.fetch_sub(1, Ordering::AcqRel);
            }
            return Err(stuck());
        }
        rx.recv_timeout(self.limits.fs_wait).map_err(|_| stuck())?.map_err(|e| (-32000, e))
    }

    /// Replaces where the sound devices come from (tests).
    pub fn with_devices(mut self, devices: DeviceList) -> Self {
        self.devices = Some(devices);
        self
    }

    /// Replaces how recordings are started (tests; the default starts a real [`Recorder`]).
    pub fn with_starter(mut self, starter: Starter) -> Self {
        self.starter = Some(starter);
        // a stand-in recorder writes nothing where the path says: the file system is asked only whether a file is
        // there (unless the test says otherwise), never about the folder
        if self.file_exists.is_none() {
            self.file_exists = Some(Arc::new(|p: &Path| std::fs::symlink_metadata(p).is_ok()));
        }
        self
    }

    /// Replaces how previews are started (tests; the default shows the real capture).
    pub fn with_previewer(mut self, previewer: Previewer) -> Self {
        self.previewer = Some(previewer);
        self
    }

    /// How long a preview may go unseen before it stops (tests).
    pub fn with_preview_unseen(mut self, unseen: Duration) -> Self {
        if let Some(core) = Arc::get_mut(&mut self.core) {
            core.preview_unseen = unseen;
        }
        self
    }

    /// The secret a consent handler must present to register (the app that spawned this daemon holds the other copy).
    /// From then on consent goes through the handler only (see the module's notes).
    /// The app's secret for its own calls (previews, pictures) on a daemon whose consent still goes to its terminal
    /// (tests of those calls; the app's daemon has it as its handler secret, [`Daemon::with_handler_secret`]).
    #[cfg(test)]
    fn with_app_secret(mut self, secret: String) -> Self {
        self.handler_secret = Some(secret);
        self
    }

    pub fn with_handler_secret(mut self, secret: String) -> Self {
        self.core.handler_only.store(true, Ordering::Release);
        self.handler_secret = Some(secret);
        self
    }

    /// The app that started this daemon (its end of the secret's socket pair, `SO_PEERCRED`): the window, also before
    /// it registers (places are kept for it, and its requests are the person's).
    /// What the person allowed for longer (the "always" ones read from their file, see [`Grants::from_file`]).
    pub fn with_grants(mut self, grants: Grants) -> Self {
        self.grants = grants;
        self
    }

    pub fn with_owner(mut self, owner: Option<Peer>) -> Self {
        let owner = owner.as_ref();
        self.owner = owner.and_then(|p| p.start.map(|s| (p.pid, s)));
        self
    }

    pub fn with_limits(mut self, limits: Limits) -> Self {
        self.limits = limits;
        self
    }

    fn emit(&self, e: Event) -> bool {
        self.core.emit(e)
    }

    fn push_to_handler(&self, e: &Event) -> bool {
        self.core.push_to_handler(e)
    }

    fn has_handler(&self) -> bool {
        lock(&self.core.handler).is_some()
    }

    /// Whether the caller may pause, resume, mark, save a replay of or stop the recording that runs: the window (the
    /// person), the program that started it (the same process, or, for a recording a program other than the window
    /// started, the same executable: a terminal's `kalango-cast rpc record.stop` after its `record.start`), or anything
    /// in a daemon that does not ask (consent "allow") and in-process calls. Any other program is refused: it would
    /// change what the person approved (a mark in their file, a replay saved in their folder, a pause).
    ///
    /// Called with the recording's slot locked (`_slot`): who started what is there is set under the same lock, when
    /// the slot becomes Starting, so the answer is about this very recording. An owner that is not known (none
    /// recorded) is nobody's: only the window passes. Whether the caller is the window (`window`, [`Daemon::is_caller_window`])
    /// is asked before the lock is taken: the handler's lock may be held while an event is pushed to a handler that does
    /// not read (up to its write timeout), and nothing waits on it with the daemon's lock held (round 36).
    fn may_control(&self, _slot: &Slot, window: bool, ctx: Option<&ConnCtx>, exe: Option<&Exe>) -> Result<(), RpcError> {
        if ctx.is_none() || self.consent == Consent::Allow || window {
            return Ok(());
        }
        let requester = requester_of(ctx);
        let ok = match lock(&self.core.started_by).as_ref() {
            None => false,
            Some(by) => (by.requester.is_some() && by.requester == requester) || (!by.window && by.exe.is_some() && by.exe.as_ref() == exe),
        };
        if ok {
            return Ok(());
        }
        Err((
            NOT_YOURS,
            tr("This recording was started by another program: only it, or Kalango Cast, may pause, resume, mark, save a replay of or stop it")
                .to_string(),
        ))
    }

    /// The running recording's shared side, if `ctx` may control it: decided with the lock, from memory; whatever is
    /// asked of it is asked after, with no lock held (round 36).
    fn running_live(&self, ctx: Option<&ConnCtx>, exe: Option<&Exe>) -> Result<Arc<dyn Live>, RpcError> {
        let window = self.is_caller_window(ctx);
        let slot = self.core.slot.lock();
        self.may_control(&slot, window, ctx, exe)?;
        match &*slot {
            Slot::Running { live, .. } => Ok(live.clone()),
            _ => Err((-32000, tr("No recording is running").into())),
        }
    }

    /// Whether `ctx` comes from the app the person uses: the registered handler's connection, or another connection of
    /// the very same process (the app asks its questions each on a connection of its own; its pid and start time are
    /// the kernel's word, never the caller's).
    fn is_the_persons_app(&self, ctx: Option<&ConnCtx>) -> bool {
        match (lock(&self.core.handler).as_ref(), ctx) {
            (Some(h), Some(c)) => h.conn == c.id || (h.who.is_some() && h.who == requester_of(Some(c))),
            _ => false,
        }
    }

    /// The running recording's shared side, whoever asks (the live: started only by the app the person uses, or under
    /// Allow; stopped or asked about by anyone): taken with the lock, asked without it.
    fn running_now(&self) -> Result<Arc<dyn Live>, RpcError> {
        match &*self.core.slot.lock() {
            Slot::Running { live, .. } => Ok(live.clone()),
            _ => Err((-32000, tr("No recording is running").into())),
        }
    }

    /// Whether the caller on `ctx` is the window (asked before the daemon's lock is taken: see [`Daemon::may_control`]).
    fn is_caller_window(&self, ctx: Option<&ConnCtx>) -> bool {
        ctx.is_some() && self.is_window(requester_of(ctx))
    }

    /// Who asks, for what the person allowed for longer (see [`Asks`]): the window (as the service already knows it:
    /// the secret), with whether this start was made by hand in it (`by_hand`, its word); or one other program's very
    /// process, checked with its pidfd (its pid and start); never one the service cannot be sure of, and, as a defence in
    /// depth, never one that runs others' code, was started with code put into it, or is being traced.
    fn asks(&self, ctx: Option<&ConnCtx>, from_window: bool, exe: Option<&Exe>, o: &RecordOptions, by_hand: bool) -> Asks {
        let sounds = sounds_of(o);
        let once = |why: &str| Asks { grant: None, note: why.to_string(), by_hand };
        if from_window && ctx.is_some() {
            return Asks { grant: Some((Who::Window, sounds)), note: String::new(), by_hand };
        }
        let (Some(c), Some(exe)) = (ctx, exe) else {
            return once(tr("the program does not let the service see its executable"));
        };
        if c.pidfd.is_none() {
            return once(tr("the program could not be checked (this system cannot tell the service which process connected)"));
        }
        if crate::grants::runs_scripts(&exe.path) {
            return once(tr("it runs other programs and scripts: allowing it for longer would allow all of them"));
        }
        if crate::grants::chromium_based(&exe.path) {
            return once(tr("it is built on Electron or Chromium, which take code from their command line and environment"));
        }
        // the process as it is now: started with code put into it, or under a debugger, it is not the program the person
        // allowed (checked whenever a grant would be used too: such a process is asked)
        if let Some(why) = c.pid.zip(c.pidfd.as_ref()).and_then(|(pid, fd)| tampered(pid, fd)) {
            return once(why);
        }
        // only where no program of the person may trace another or write its memory (Yama ptrace_scope 2 or 3) is the
        // grant bound to this process: at 1 (the usual) the program that started it still may
        if !crate::grants::binds_to_a_process(self.ptrace_scope().as_deref()) {
            return once(tr(
                "on this system the program that started it may still change its memory (Yama ptrace_scope below 2), so it can be allowed only now",
            ));
        }
        match c.pid.zip(c.start) {
            Some((pid, start)) => Asks { grant: Some((Who::Process { pid, start, path: exe.path.clone() }, sounds)), note: String::new(), by_hand },
            None => once(tr("the program could not be checked (this system cannot tell the service which process connected)")),
        }
    }

    /// Yama's `ptrace_scope` now (none when Yama is absent).
    fn ptrace_scope(&self) -> Option<String> {
        #[cfg(test)]
        if let Some(set) = &self.ptrace_scope {
            return set.clone();
        }
        std::fs::read_to_string("/proc/sys/kernel/yama/ptrace_scope").ok()
    }

    /// Whether `requester` is the window: the app that started this daemon, or the registered handler's own process.
    fn is_window(&self, requester: Option<(u32, u64)>) -> bool {
        requester.is_some() && (self.owner == requester || lock(&self.core.handler).as_ref().is_some_and(|h| h.who == requester))
    }

    /// What becomes of a request given the one held now (an expired one counts as none): the very request held for this
    /// program (asked again, or approved: `Held`), a new question (`New`), or refused at once, with why. One place decides,
    /// used before anything costly (the compositor is not asked for a refused request) and again where the request is held.
    ///
    /// - A request that names one (`request_id`) is that request or nothing: never a new question, whoever sends it.
    /// - An approved request is not replaced by another program (the window included): it waits for its program.
    /// - The window's own question (the person pressed Record) replaces any other; nothing replaces it but its own.
    /// - A question on the person's screen is not replaced before they had `read_time` to read it: by another program,
    ///   and by the program that asked it too (it would change what the person is reading under their click). A program
    ///   that changes its mind withdraws its question (`consent.cancel`: the dialog closes) and asks again later; the new
    ///   question is a new dialog.
    fn verdict(&self, held: Option<&Pending>, fingerprint: &str, requester: Option<(u32, u64)>, shown_id: Option<&str>) -> Verdict {
        let held_or_expired = held;
        // (an approval whose program has ended is no request: nobody else may use it, and nobody waits for it)
        let held = held.filter(|p| p.created.elapsed() <= self.limits.ttl && !(p.approved && p.asker_gone()));
        // the request is the one held when it comes from who asked, or shows the id only who asked was given (an unknown
        // process, pid 0 from another namespace or none, is never "the same" as another unknown one)
        let theirs =
            |p: &Pending| (p.requester.is_some() && p.requester == requester) || shown_id.is_some_and(|i| ct_eq(i.as_bytes(), p.id.as_bytes()));
        if held.is_some_and(|p| p.fingerprint == fingerprint && theirs(p)) {
            return Verdict::Held;
        }
        if let Some(id) = shown_id {
            return Verdict::Refused(self.ended_error(id, held_or_expired));
        }
        let Some(p) = held else { return Verdict::New };
        // given back after a start that failed: for its own program to try again, never a wait for anybody else (a
        // new question replaces it, announced)
        if p.waits_for_nobody() {
            return Verdict::New;
        }
        if p.approved && !theirs(p) {
            return Verdict::Refused((BUSY, tr("Another recording request was allowed and is about to start: try again in a moment").to_string()));
        }
        if self.is_window(requester) {
            return Verdict::New;
        }
        if theirs(p) && !self.is_window(p.requester) && p.created.elapsed() < self.limits.read_time {
            return Verdict::Refused((
                BUSY,
                tr("Your question is still on the person's screen and is not changed while they read it: withdraw it (consent.cancel) or wait for the answer").to_string(),
            ));
        }
        if self.is_window(p.requester) || p.created.elapsed() < self.limits.read_time {
            return Verdict::Refused((BUSY, tr("Another recording request is waiting for the person's answer: try again in a moment").to_string()));
        }
        Verdict::New
    }

    /// What a program that asks again for request `id` (which only it was given) is told when that request is not held
    /// any more: how it ended — denied, expired, replaced or withdrawn — when that is known; the old catch-all otherwise
    /// (used already, dropped after too many wrong codes).
    fn ended_error(&self, id: &str, held: Option<&Pending>) -> RpcError {
        if held.is_some_and(|p| p.created.elapsed() > self.limits.ttl && ct_eq(id.as_bytes(), p.id.as_bytes())) {
            return Ended::Expired.error();
        }
        let ended = lock(&self.ended);
        match ended.iter().rev().find(|(i, _, at)| at.elapsed() < ENDED_FOR && ct_eq(id.as_bytes(), i.as_bytes())) {
            Some((_, how, _)) => how.error(),
            None => (-32000, tr("This request is no longer waiting: it was answered, replaced or has expired. Ask again").to_string()),
        }
    }

    /// Remembers how request `id` ended without being used (the oldest is forgotten past [`ENDED_KEPT`], any after
    /// [`ENDED_FOR`]).
    fn remember_end(&self, id: &str, how: Ended) {
        let mut ended = lock(&self.ended);
        ended.retain(|(_, _, at)| at.elapsed() < ENDED_FOR);
        while ended.len() >= ENDED_KEPT {
            ended.pop_front();
        }
        ended.push_back((id.to_string(), how, Instant::now()));
    }

    /// Refuses at once, before anything costly (the compositor is not asked), what [`Daemon::verdict`] refuses, and a new
    /// question from a program (not the window) that asked one less than `prompt_gap` ago (each program its own turn;
    /// one let through takes it). Called with `asking` held, as the rest of the start's consent step.
    /// The request held for this program, when that is what this is: its description and facts.
    fn prompt_gate(
        &self,
        fingerprint: &str,
        requester: Option<(u32, u64)>,
        shown_id: Option<&str>,
        exe: Option<&Exe>,
        asks: &Asks,
    ) -> Result<Option<(String, Facts)>, RpcError> {
        if self.consent == Consent::Allow || asks.allowed(&self.grants, shown_id).is_some() {
            return Ok(None);
        }
        {
            let pending = lock(&self.pending);
            match self.verdict(pending.as_ref(), fingerprint, requester, shown_id) {
                Verdict::Refused(e) => return Err(e),
                Verdict::Held => return Ok(pending.as_ref().map(|p| (p.what.clone(), p.facts.clone()))),
                Verdict::New if self.is_window(requester) => return Ok(None),
                Verdict::New => {}
            }
        }
        let now = Instant::now();
        // the person said no to this program: it waits (longer after each no), or is not asked again at all
        if let Some(r) = lock(&self.refusals).get(&ProgramKey::of(exe, requester)) {
            if r.blocked {
                return Err((BLOCKED, tr("The person asked not to be asked again by this program while the recording service runs").to_string()));
            }
            if r.until > now {
                let n = r.until.saturating_duration_since(now).as_secs() + 1;
                return Err((TOO_MANY, trf("The person said no to this program: it may ask again in {n} s", &[("n", n.to_string())])));
            }
        }
        let mut turns = lock(&self.next_question);
        turns.retain(|_, next| *next > now);
        if turns.contains_key(&requester) {
            return Err(too_many());
        }
        turns.insert(requester, now + self.limits.prompt_gap);
        Ok(None)
    }

    /// Waits up to `wait` for a consent handler to register; whether one is registered.
    fn wait_for_handler(&self, wait: Duration) -> bool {
        let slot = lock(&self.core.handler);
        let slot = match self.core.handler_set.wait_timeout_while(slot, wait, |s| s.is_none()) {
            Ok((s, _)) => s,
            Err(poisoned) => poisoned.into_inner().0,
        };
        slot.is_some()
    }

    /// Whether `ctx` may send the recording off this computer (start a live). Where the person approves recordings
    /// (`Ask`), only the registered handler's connection, and never without one: no handler (a daemon started by hand,
    /// the handler's connection gone) means no program can, not that every program can. With `Allow` the person chose
    /// that any client of theirs may record, so any may.
    fn may_go_live(&self, ctx: Option<&ConnCtx>) -> Result<(), RpcError> {
        self.only_the_handler(ctx, tr("Only Kalango Cast, open, can start a live (the person decides)"))
    }

    /// Whether `ctx` may change what a running recording captures (another scene of what was approved): the same rule
    /// as starting a live.
    fn may_switch(&self, ctx: Option<&ConnCtx>) -> Result<(), RpcError> {
        self.only_the_handler(ctx, tr("Only Kalango Cast, open, can switch the scene of a recording (the person decides)"))
    }

    /// Whether `ctx` may mute or unmute a running recording's sound: the same rule (unmuting captures again).
    fn may_mute(&self, ctx: Option<&ConnCtx>) -> Result<(), RpcError> {
        self.only_the_handler(ctx, tr("Only Kalango Cast, open, can mute or unmute the sound of a recording (the person decides)"))
    }

    /// With consent asked for, only the registered handler's connection (the app the person uses); a daemon told to
    /// allow everything lets anyone.
    fn only_the_handler(&self, ctx: Option<&ConnCtx>, why: &str) -> Result<(), RpcError> {
        if self.consent == Consent::Allow {
            return Ok(());
        }
        let slot = lock(&self.core.handler);
        match (slot.as_ref(), ctx) {
            (Some(h), Some(c)) if h.conn == c.id => Ok(()),
            _ => Err((NOT_HANDLER, why.to_string())),
        }
    }

    /// Whether `ctx` may approve or deny: with a handler registered, only its connection. Without one: on a daemon that
    /// has no handler at all (no secret), anyone who holds the code (the terminal flow); on one that has a secret,
    /// nobody (its codes go to the handler only).
    fn may_decide(&self, ctx: Option<&ConnCtx>) -> Result<(), RpcError> {
        let slot = lock(&self.core.handler);
        match (slot.as_ref(), ctx) {
            (None, _) if !self.core.handler_only.load(Ordering::Acquire) => Ok(()),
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
        // another window is the handler already (as `capabilities` says to anyone): told so plainly, so that window
        // can tell the person where the questions go
        if lock(&self.core.handler).as_ref().is_some_and(|h| h.conn != ctx.id) {
            return Err((HANDLER_TAKEN, tr("A consent handler is already registered").to_string()));
        }
        // before anything is handed over or the terminal is silenced
        self.authenticate(params)?;
        {
            let mut slot = lock(&self.core.handler);
            if let Some(h) = slot.as_ref() {
                if h.conn != ctx.id {
                    return Err((HANDLER_TAKEN, tr("A consent handler is already registered").to_string()));
                }
            }
            let _ = lock(&ctx.out).set_write_timeout(Some(PUSH_TIMEOUT));
            *slot = Some(HandlerSlot { conn: ctx.id, out: ctx.out.clone(), who: requester_of(Some(ctx)) });
            *lock(&self.core.lost_handler) = None;
        }
        // a request waiting for a handler goes on now
        self.core.handler_set.notify_all();
        // a request that was held when the handler's connection dropped is handed over again
        let waiting = Some(lock(&self.pending)).and_then(|p| {
            p.as_ref().filter(|p| !p.approved && p.created.elapsed() <= self.limits.ttl).map(|p| Event::ConsentRequested {
                what: p.what.clone(),
                facts: p.facts.clone(),
                token: p.token.clone(),
                request_id: p.id.clone(),
                // what it has left, not a new request's whole time: the window shows what the daemon honours
                ttl: self.limits.ttl.saturating_sub(p.created.elapsed()),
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
            // not); a live a script started is the script's. Which recording, with the daemon's lock; its live ended
            // without it
            let live = match &*self.core.slot.lock() {
                Slot::Running { live, .. } => Some(live.clone()),
                _ => None,
            };
            let ended = live.and_then(|live| {
                let _turn = lock(&self.core.live_turn);
                let was_on = live.live_status().iter().any(|d| d.state != "stopped");
                let _ = live.live_stop();
                was_on.then(|| {
                    let why = tr("The live ended: Kalango Cast closed, so nothing showed it any more").to_string();
                    *lock(&self.core.live_ended) = Some(why.clone());
                    why
                })
            });
            if let Some(why) = ended {
                self.core.emit(Event::LiveEnded { why });
            }
            // nobody is left to see the preview either
            self.core.stop_preview();
        }
    }
}

/// How often the live's watcher looks ([`Daemon::with_live_watch`] changes it).
const LIVE_WATCH_EVERY: Duration = Duration::from_secs(2);
/// How long the person's app may go without asking about the live.
const LIVE_UNSEEN: Duration = Duration::from_secs(15);
/// The most programs whose last request's error is kept for their status (the oldest is forgotten first).
const START_ERRORS: usize = 32;
/// A program's last request that started nothing: who asked (pid, start), its place in the errors' order, its words.
type RefusedStart = ((u32, u64), u64, String);
/// Who asks: the peer's process by pid and start, when both are known (never pid 0, another namespace's); a call from
/// inside the daemon (no connection, which no other program can make) is the daemon's own.
/// The pidfd of the process that made connection `ctx` (when the kernel gave one).
fn asker_of(ctx: Option<&ConnCtx>) -> Option<Arc<std::os::fd::OwnedFd>> {
    ctx.and_then(|c| c.pidfd.clone())
}

fn requester_of(ctx: Option<&ConnCtx>) -> Option<(u32, u64)> {
    match ctx {
        None => Some((0, 0)),
        Some(c) => c.pid.filter(|p| *p > 0).zip(c.start),
    }
}

/// Who `requester` is, for the person: its pid, then the executable the kernel said it ran when the service accepted
/// its connection (`exe`, quoted; never its `comm` or arguments, which it sets itself). Every request is refused unless
/// it was sent by the process that connected (`SCM_CREDENTIALS`), that process is still there (its pidfd) and runs that
/// same file (device and inode), so this is the program that asks, when the person reads it and when the approval is
/// used. What it does not prove: a process may run another executable between connecting and the service accepting (a
/// few microseconds; it then shows, and is, that one), and any program of the same person may start the program shown.
/// The window, "Kalango Cast"; a process that hides its executable (`PR_SET_DUMPABLE`), said plainly.
/// `verified`: the process is known by its pidfd (every request checked to come from it, alive and running that
/// file); without one (Linux before 6.5) the line says "not verified".
fn program_of(requester: Option<(u32, u64)>, window: bool, exe: Option<&Exe>, verified: bool) -> String {
    let Some((pid, _)) = requester.filter(|(pid, _)| *pid > 0) else { return tr("an unknown program").to_string() };
    if window {
        return trf("pid {pid} · Kalango Cast", &[("pid", pid.to_string())]);
    }
    match exe {
        Some(exe) if verified => trf("pid {pid} · {exe}", &[("exe", quote_short(&exe.path)), ("pid", pid.to_string())]),
        Some(exe) => trf("pid {pid} · {exe} (not verified)", &[("exe", quote_short(&exe.path)), ("pid", pid.to_string())]),
        None => trf("pid {pid} · a program that does not let its executable be seen", &[("pid", pid.to_string())]),
    }
}

/// Who asks, for what the person allowed for longer: the grant it would be (who, and every sound it captures), or why it
/// may be allowed only once.
#[derive(Clone, Debug, Default)]
struct Asks {
    grant: Option<(Who, Sounds)>,
    note: String,
    /// The window says the person made this start by hand in it (a real click or key on its Record): only such a start
    /// may use the window's grants (a start it relays from elsewhere is asked).
    by_hand: bool,
}

impl Asks {
    /// Whether the person allowed this for longer (a request that names a held one is that one: answered as such). The
    /// window's grants count only for a start made by hand in it; a process's, only while it runs (and the service).
    fn allowed(&self, grants: &Grants, shown_id: Option<&str>) -> Option<Scope> {
        let (who, sounds) = self.grant.as_ref().filter(|_| shown_id.is_none())?;
        if *who == Who::Window && !self.by_hand {
            return None;
        }
        grants.forget_ended(|pid, start| process_start(pid) == Some(start));
        grants.allows(who, sounds)
    }

    /// For how long the person may allow it beyond this request.
    fn scopes(&self) -> Vec<&'static str> {
        match &self.grant {
            Some((Who::Window | Who::Levels, ..)) => vec![Scope::Session.word(), Scope::Always.word()],
            Some((Who::Process { .. }, ..)) => vec![Scope::Session.word()],
            None => Vec::new(),
        }
    }
}

/// Whether a sound choice captures something.
fn captures(c: &Option<AudioChoice>) -> bool {
    matches!(c, Some(AudioChoice::Default | AudioChoice::Named(_)))
}

/// A grant as the list says it.
fn grant_json(g: &Grant) -> Value {
    let who = match &g.who {
        Who::Window => json!("window"),
        Who::Levels => json!("levels"),
        Who::Process { pid, start, path } => json!({"pid": pid, "start": start, "path": path}),
    };
    let others: Vec<String> = g.sounds.others.iter().map(OtherSound::label).collect();
    json!({"key": g.key(), "scope": g.scope.word(), "who": who, "mic": g.sounds.mic, "sound": g.sounds.computer, "others": others, "since": g.since})
}

/// Every sound a recording with options `o` captures: the microphone, the computer's, each program's and each media
/// file's. The one place that says it: what a grant is checked against, and whether a recording is silent, come from here.
fn sounds_of(o: &RecordOptions) -> Sounds {
    let programs = o.app_audio.iter().map(|a| OtherSound::Program { binary: a.binary.clone(), name: a.name.clone() });
    let files = o.media_files().into_iter().map(OtherSound::File);
    Sounds { mic: captures(&o.mic), computer: captures(&o.desktop_audio), others: programs.chain(files).collect() }
}

/// Why the process `pid` (its pidfd: `fd`) is not as its executable alone would make it, if so: it is being traced (a
/// debugger, `ptrace`), or it was started with an environment variable that puts other code into it (see
/// [`crate::grants::injects_code`]); also when either cannot be read, or the process is gone after the read.
fn tampered(pid: u32, fd: &std::os::fd::OwnedFd) -> Option<&'static str> {
    let status = std::fs::read_to_string(format!("/proc/{pid}/status")).ok();
    let traced = status.as_deref().map(|s| s.lines().any(|l| l.strip_prefix("TracerPid:").is_some_and(|v| v.trim() != "0")));
    let mut environ = Vec::new();
    let read = std::fs::File::open(format!("/proc/{pid}/environ")).and_then(|f| f.take(1 << 20).read_to_end(&mut environ));
    if !pidfd_alive(fd) || traced.is_none() || read.is_err() {
        return Some(tr("the program's state could not be read"));
    }
    if traced == Some(true) {
        return Some(tr("it is being traced by another program (a debugger)"));
    }
    let names = environ.split(|b| *b == 0).filter_map(|kv| kv.split(|b| *b == b'=').next()).map(String::from_utf8_lossy);
    for name in names {
        if crate::grants::injects_code(&name) {
            return Some(tr("it was started with settings that put other code into it (such as LD_PRELOAD)"));
        }
    }
    // options that load code (a toolkit's modules, a browser's extensions, a debugging port)
    let mut cmdline = Vec::new();
    if std::fs::File::open(format!("/proc/{pid}/cmdline")).and_then(|f| f.take(1 << 20).read_to_end(&mut cmdline)).is_err() || !pidfd_alive(fd) {
        return Some(tr("the program's state could not be read"));
    }
    const LOADS: [&str; 9] = [
        "--gtk-module",
        "-platformpluginpath",
        "--load-extension",
        "--inspect",
        "--remote-debugging",
        "--js-flags",
        "--preload",
        "--plugin-dir",
        "-javaagent",
    ];
    let loads = cmdline.split(|b| *b == 0).map(String::from_utf8_lossy).any(|a| LOADS.iter().any(|l| a.starts_with(l)));
    if loads {
        return Some(tr("it was started with options that put other code into it"));
    }
    None
}

/// A process that runs another executable than the one it connected with (or asked with).
fn program_changed() -> RpcError {
    (-32000, tr("The program changed (it now runs another executable) after it connected or asked: nobody was asked, nothing is allowed").to_string())
}

/// When process `pid` started (clock ticks since boot, `/proc/<pid>/stat`'s 22nd field).
fn process_start(pid: u32) -> Option<u64> {
    start_of(&std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?)
}

/// The error code of a consent decision or registration by a connection that may not make it.
pub const NOT_HANDLER: i64 = -32003;
/// The error code of a registration while another connection (another window) is the consent handler.
pub const HANDLER_TAKEN: i64 = -32007;

/// The error code of `record.start` on a daemon whose consent handler (the app that started it) is not there to ask the
/// person: the request is refused, and its code was never shown anywhere.
pub const NO_HANDLER: i64 = -32004;

/// The error code of a request refused because programs ask the person too often (a flood).
pub const TOO_MANY: i64 = -32005;

/// The error code of a request refused because another one waits (for the person, or approved for its program).
pub const BUSY: i64 = -32006;

/// The error code of a request asked again (by its `request_id`) that the person denied.
pub const DENIED: i64 = -32010;
/// The error code of a request asked again that expired without an answer.
pub const EXPIRED: i64 = -32011;
/// The error code of a request asked again that another one replaced before the person answered.
pub const REPLACED: i64 = -32012;
/// The error code of a request asked again that its program withdrew (`consent.cancel`).
pub const WITHDRAWN: i64 = -32013;
/// The error code of a start nobody waits for any more: past the deadline its program gave (`deadline_ms`), or its
/// program's connection closed. Nothing was recorded.
pub const NOBODY_WAITS: i64 = -32014;

/// Who still waits for a start's answer: its program, until the deadline it gave (`deadline_ms`, milliseconds on
/// `CLOCK_MONOTONIC`, the clock of every process on this computer: when it stops waiting) and while its connection is
/// open. A start nobody waits for any more never records (a service that was stopped — `kill -STOP` — and came back
/// later used to start the recording the window had already said failed).
struct Waiting {
    deadline_ms: Option<u64>,
    /// The connection the request came on (its descriptor stays open while the request is handled).
    conn: Option<std::os::fd::RawFd>,
}

impl Waiting {
    fn of(ctx: Option<&ConnCtx>, params: &Value) -> Result<Waiting, RpcError> {
        let deadline_ms = match params.get("deadline_ms") {
            None | Some(Value::Null) => None,
            Some(v) => Some(v.as_u64().ok_or_else(|| (-32602, format!("deadline_ms: {}", tr("expected milliseconds"))))?),
        };
        Ok(Waiting { deadline_ms, conn: ctx.map(|c| lock(&c.out).as_raw_fd()) })
    }

    /// Err when nobody waits for the answer any more: what the start answers then (nothing was recorded).
    fn check(&self) -> Result<(), RpcError> {
        if self.deadline_ms.is_some_and(|d| cast_core::clock::monotonic_ns() / 1_000_000 >= d) {
            return Err((
                NOBODY_WAITS,
                tr("The program that asked had stopped waiting for this start when the service got to it: nothing was recorded").to_string(),
            ));
        }
        if self.conn.is_some_and(hung_up) {
            return Err((NOBODY_WAITS, tr("The program that asked is gone (its connection closed): nothing was recorded").to_string()));
        }
        Ok(())
    }
}

/// Whether the other end of connection `fd` closed it (`POLLHUP`: both ways shut; a program that only shut its
/// writing side still reads the answer).
fn hung_up(fd: std::os::fd::RawFd) -> bool {
    let mut p = libc::pollfd { fd, events: 0, revents: 0 };
    // SAFETY: one pollfd that lives through the call; a zero timeout never blocks.
    let n = unsafe { libc::poll(&mut p, 1, 0) };
    n > 0 && p.revents & libc::POLLHUP != 0
}

/// How a held request ended without being used: what the program that asks again by its id is told.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Ended {
    Denied,
    Expired,
    Replaced,
    Withdrawn,
}

impl Ended {
    /// Its word in the error's data (`ended`).
    pub fn word(self) -> &'static str {
        match self {
            Ended::Denied => "denied",
            Ended::Expired => "expired",
            Ended::Replaced => "replaced",
            Ended::Withdrawn => "withdrawn",
        }
    }

    /// The error a program gets when it asks again for a request that ended so.
    fn error(self) -> RpcError {
        let (code, text) = match self {
            Ended::Denied => (DENIED, tr("The person denied this request: nothing was recorded")),
            Ended::Expired => (EXPIRED, tr("This request expired before the person answered: nothing was recorded. Ask again")),
            Ended::Replaced => (REPLACED, tr("Another request replaced this one before the person answered: nothing was recorded. Ask again")),
            Ended::Withdrawn => (WITHDRAWN, tr("This request was withdrawn by the program that made it: nothing was recorded")),
        };
        (code, format!("{text}{ENDED_MARK}{}", self.word()))
    }
}

/// How many ended requests are remembered, and for how long (a program asks again every second or so).
const ENDED_KEPT: usize = 32;
const ENDED_FOR: Duration = Duration::from_secs(600);

/// What becomes of a request (see [`Daemon::verdict`]).
enum Verdict {
    Held,
    New,
    Refused(RpcError),
}

/// The error code of a program the person asked not to be asked again by.
pub const BLOCKED: i64 = -32008;

/// The error code of a pause, resume, mark, replay or stop of a recording by a program that did not start it (nor is the
/// window).
pub const NOT_YOURS: i64 = -32009;

fn too_many() -> RpcError {
    (TOO_MANY, tr("Too many recording requests: try again in a moment").to_string())
}

fn no_handler() -> RpcError {
    (NO_HANDLER, tr("Kalango Cast, which asks the person, is not connected to the recording service: nothing will be recorded").to_string())
}

fn event_json(e: &Event) -> Value {
    match e {
        Event::ConsentRequested { what, facts, token, request_id, ttl } => {
            let facts = json!({
                "program": facts.program,
                "source": facts.source,
                "desktop_audio": facts.desktop_audio,
                "mic": facts.mic,
                "app_audio": facts.app_audio,
                "media_audio": facts.media_audio,
                "file": facts.file,
                "iso_audio": facts.iso_audio,
                "replay": facts.replay,
                "window": facts.window,
                "scopes": facts.scopes,
                "grant_note": facts.grant_note,
            });
            json!({"type": "consent_requested", "request_id": request_id, "what": what, "facts": facts, "token": token, "ttl_s": ttl.as_secs()})
        }
        Event::ConsentSuperseded { request_id } => json!({"type": "consent_superseded", "request_id": request_id}),
        Event::RecordingStarted { path } => json!({"type": "recording_started", "path": path}),
        Event::RecordingStopped { path, duration_ms } => {
            json!({"type": "recording_stopped", "path": path, "duration_s": *duration_ms as f64 / 1000.0})
        }
        Event::ReplaySaved { clip, path, duration_ms } => {
            json!({"type": "replay_saved", "id": clip, "path": path, "duration_s": *duration_ms as f64 / 1000.0})
        }
        Event::ReplayFailed { clip, path, error } => json!({"type": "replay_failed", "id": clip, "path": path, "error": error}),
        Event::ConsentAutoApproved { program, scope } => json!({"type": "consent_auto_approved", "program": program, "scope": scope}),
        Event::RecordingFailed { path, error } => json!({"type": "recording_failed", "path": path, "error": error}),
        Event::SourceLost { path, source, what, error } => {
            json!({"type": "source_lost", "path": path, "source": source, "what": what, "error": error})
        }
        Event::LiveEnded { why } => json!({"type": "live_ended", "why": why}),
    }
}

type RpcError = (i64, String);

/// Writes one JSON-RPC message and its newline in a single write (as [`send_line`] does for a connection's output): the
/// one-shot client's request.
fn write_line(out: &mut impl Write, v: &Value) -> std::io::Result<()> {
    let mut line = v.to_string();
    line.push('\n');
    out.write_all(line.as_bytes())
}

fn error(id: &Value, code: i64, message: impl Into<String>) -> Value {
    json!({"jsonrpc": "2.0", "id": id, "error": {"code": code, "message": message.into()}})
}

/// Whether a recording captures no sound at all (neither the computer's nor a microphone).
fn silent(o: &RecordOptions) -> bool {
    sounds_of(o) == Sounds::default()
}

fn audio_choice(v: Option<&Value>) -> Option<AudioChoice> {
    match v {
        None => Some(AudioChoice::Default),
        Some(Value::Bool(true)) => Some(AudioChoice::Default),
        Some(Value::Bool(false)) | Some(Value::Null) => Some(AudioChoice::Off),
        // a device by name, never an empty one (PipeWire would take the default device for it)
        Some(Value::String(s)) if !s.trim().is_empty() => Some(AudioChoice::Named(s.clone())),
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
/// The longest a media file's path may read in the approval: each is shown whole, or the request is refused (never cut:
/// what the person allows is what they read; and at most [`MAX_SCENE_SOURCES`] of them).
const MAX_MEDIA_PATH: usize = 300;
/// The longest approval text: the window lays it all out (its `MAX_WHAT_CHARS`); a request with a longer one is refused.
pub const MAX_APPROVAL_CHARS: usize = 12_000;

/// The destinations of `live.start` and `live.test`: a list of `{name, url, key}`, 1 to [`MAX_DESTINATIONS`].
fn destinations(params: &Value) -> Result<Vec<crate::live::Destination>, RpcError> {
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
    Ok(dests)
}

fn plain_max(what: &str, s: &str, max: usize) -> Result<(), RpcError> {
    if s.chars().nth(max).is_some() {
        return Err((-32602, format!("{what}: {}", trf("longer than {n} characters", &[("n", max.to_string())]))));
    }
    if cast_core::text::has_unsafe(s) {
        return Err((-32602, format!("{what}: {}", tr("control or invisible characters are not allowed"))));
    }
    Ok(())
}

/// An area of monitor `m` lies wholly on it (as its current mode's pixels: what the area counts in), or a reason. A
/// monitor whose size the compositor does not tell passes here (the capture then draws nothing of an area off it).
fn area_on_monitor(source: &Source, m: &cast_capture::screencast::Monitor) -> Result<(), String> {
    let (Some(a), Ok(w), Ok(h)) = (source.crop(), u32::try_from(m.width), u32::try_from(m.height)) else { return Ok(()) };
    if w == 0 || h == 0 || a.inside(w, h) {
        return Ok(());
    }
    Err(trf(
        "The area {w}×{h} at {x},{y} is not on the monitor {name} ({mw}×{mh})",
        &[
            ("w", a.width.to_string()),
            ("h", a.height.to_string()),
            ("x", a.x.to_string()),
            ("y", a.y.to_string()),
            ("name", quote_short(&m.connector)),
            ("mw", w.to_string()),
            ("mh", h.to_string()),
        ],
    ))
}

/// Rejects a source whose names (a monitor's, a picture's path) hold control or invisible characters, or are too long,
/// and an area too small or past any screen ([`Source::check_area`]: never recorded as the whole monitor).
fn plain_source(source: &Source) -> Result<(), RpcError> {
    source.check_area().map_err(|e| (-32602, e))?;
    match source {
        Source::Monitor { connector } | Source::Area { connector, .. } => plain("source", connector),
        Source::Image { path } => plain_max("path", &path.to_string_lossy(), MAX_PATH_CHARS),
        Source::Media { path, .. } => {
            let path = path.to_string_lossy();
            plain_max("path", &path, MAX_PATH_CHARS)?;
            // (as it is read: the quotes aside, what has to be escaped counts as it shows)
            if quote(&path).chars().count() > MAX_MEDIA_PATH + 2 {
                let why = tr("A media file's path is too long to be shown whole when the person is asked: at most {n} characters");
                return Err((-32602, why.replace("{n}", &MAX_MEDIA_PATH.to_string())));
            }
            Ok(())
        }
        Source::Camera { node } => plain("source", node),
        Source::Window { .. } => Ok(()),
    }
}

/// Reads parameter `name` of a request (`v`: a scene, a source, a transition…) as a `T`. What does not fit is said in
/// the person's language, naming where it is in the request ("scene.layers[1].place.x"), never in serde's English.
fn param<T: serde::de::DeserializeOwned>(name: &str, v: &Value) -> Result<T, RpcError> {
    // read back from its compact text, whose error positions locate the value that did not fit
    let text = v.to_string();
    serde_json::from_str(&text).map_err(|e| (-32602, not_typed(name, v, &text, &e)))
}

/// One step of the way to a value in a request: a key of an object, or a place in a list.
#[derive(Clone, Debug, PartialEq)]
enum Step {
    Key(String),
    Index(usize),
}

/// The steps to the value read last in `text` (compact JSON) once `upto` of its bytes are read.
fn json_path(text: &str, upto: usize) -> Vec<Step> {
    enum Frame {
        Object { key: Option<String>, expect_key: bool },
        Array(usize),
    }
    let b = text.as_bytes();
    let end = upto.min(b.len());
    let mut stack: Vec<Frame> = Vec::new();
    let mut i = 0;
    while i < end {
        match b[i] {
            b'{' => stack.push(Frame::Object { key: None, expect_key: true }),
            b'[' => stack.push(Frame::Array(0)),
            b'}' | b']' => {
                stack.pop();
            }
            b',' => match stack.last_mut() {
                Some(Frame::Array(n)) => *n += 1,
                Some(Frame::Object { expect_key, .. }) => *expect_key = true,
                None => {}
            },
            b'"' => {
                // a string, to its closing quote (an escaped quote is no end)
                let start = i;
                i += 1;
                while i < b.len() && b[i] != b'"' {
                    i += if b[i] == b'\\' { 2 } else { 1 };
                }
                if let Some(Frame::Object { key, expect_key: expect @ true }) = stack.last_mut() {
                    *key = text.get(start..=i.min(b.len() - 1)).and_then(|t| serde_json::from_str(t).ok());
                    *expect = false;
                }
            }
            _ => {}
        }
        i += 1;
    }
    stack
        .into_iter()
        .filter_map(|f| match f {
            Frame::Object { key, .. } => key.map(Step::Key),
            Frame::Array(n) => Some(Step::Index(n)),
        })
        .collect()
}

/// `name` and `steps` as people read them: "scene.layers[1].place.x" (a key that is not a plain name is quoted).
fn path_text(name: &str, steps: &[Step]) -> String {
    let mut out = name.to_string();
    for s in steps {
        match s {
            Step::Key(k) if !k.is_empty() && k.chars().all(|c| c.is_ascii_alphanumeric() || c == '_') => {
                out.push('.');
                out.push_str(k);
            }
            Step::Key(k) => {
                out.push('.');
                out.push_str(&quote_short(k));
            }
            Step::Index(n) => out.push_str(&format!("[{n}]")),
        }
    }
    out
}

/// The value serde names in `msg` ("invalid value: integer `-1`, …", "invalid type: string \"big\", …"), when it is
/// one a request can hold as a plain value.
fn offending(msg: &str) -> Option<Value> {
    let rest = msg.strip_prefix("invalid value: ").or_else(|| msg.strip_prefix("invalid type: "))?;
    let (what, _) = rest.rsplit_once(", expected ")?;
    let tick = |w: &str| w.strip_prefix('`').and_then(|w| w.strip_suffix('`')).map(str::to_string);
    if let Some(n) = what.strip_prefix("integer ").and_then(tick) {
        return serde_json::from_str(&n).ok();
    }
    if let Some(n) = what.strip_prefix("floating point ").and_then(tick) {
        return n.parse::<f64>().ok().map(Value::from);
    }
    if let Some(b) = what.strip_prefix("boolean ").and_then(tick) {
        return b.parse::<bool>().ok().map(Value::from);
    }
    what.strip_prefix("string ").and_then(|s| serde_json::from_str::<String>(s).ok()).map(Value::from)
}

/// The steps under `v` to the one plain value equal to `want` (None when there is none, or more than one).
fn find_value(v: &Value, want: &Value) -> Option<Vec<Step>> {
    fn walk(v: &Value, want: &Value, here: &mut Vec<Step>, found: &mut Vec<Vec<Step>>) {
        match v {
            Value::Object(m) => {
                for (k, x) in m {
                    here.push(Step::Key(k.clone()));
                    walk(x, want, here, found);
                    here.pop();
                }
            }
            Value::Array(a) => {
                for (i, x) in a.iter().enumerate() {
                    here.push(Step::Index(i));
                    walk(x, want, here, found);
                    here.pop();
                }
            }
            x if x == want || x.as_f64().is_some_and(|f| want.as_f64() == Some(f)) => found.push(here.clone()),
            _ => {}
        }
    }
    let mut found = Vec::new();
    walk(v, want, &mut Vec::new(), &mut found);
    if found.len() == 1 {
        found.pop()
    } else {
        None
    }
}

/// The value at `steps` under `v`.
fn value_at<'v>(v: &'v Value, steps: &[Step]) -> Option<&'v Value> {
    steps.iter().try_fold(v, |v, s| match s {
        Step::Key(k) => v.get(k),
        Step::Index(i) => v.get(i),
    })
}

/// Why parameter `name` (`v`, read from its text `text`) is not what is expected, for people.
fn not_typed(name: &str, v: &Value, text: &str, e: &serde_json::Error) -> String {
    let full = e.to_string();
    // serde's own words, without the position it appends
    let msg = full.rsplit_once(" at line ").map_or(full.as_str(), |(m, _)| m);
    let mut steps = if e.line() == 1 { json_path(text, e.column()) } else { Vec::new() };
    // a value inside a tagged object (a source, a mask, a transition) is told at the end of that object: the one value
    // in it serde names is where it is
    if let (Some(want), Some(inside)) = (offending(msg), value_at(v, &steps)) {
        if let Some(more) = find_value(inside, &want) {
            steps.extend(more);
        }
    }
    if let Some(field) = msg.strip_prefix("missing field `").and_then(|r| r.split_once('`')).map(|(f, _)| f) {
        // told once its object ends: the object is where it is missing (the key read last is one it has)
        if matches!(steps.last(), Some(Step::Key(_))) {
            steps.pop();
        }
        return trf(
            "Missing field {field} in {where}",
            &[("field", path_text("", &[Step::Key(field.into())])[1..].to_string()), ("where", path_text(name, &steps))],
        );
    }
    let place = path_text(name, &steps);
    if let Some(rest) = msg.strip_prefix("unknown variant `") {
        let (value, accepted) = rest.split_once("`, expected ").unwrap_or((rest.trim_end_matches('`'), ""));
        let accepted = accepted.trim_start_matches("one of ").replace("` or `", ", ").replace('`', "");
        return trf(
            "Unknown value in {where}: {value} (accepted: {accepted})",
            &[("where", place), ("value", quote_short(value)), ("accepted", accepted)],
        );
    }
    let expected = msg.rsplit_once(", expected ").map(|(_, x)| x);
    let hint = match expected {
        Some("u8") => Some(tr("a whole number from 0 to 255 is expected")),
        Some("u16" | "u32" | "u64" | "usize") => Some(tr("a whole number from 0 up is expected")),
        Some("f32" | "f64") => Some(tr("a number is expected")),
        Some("a boolean") => Some(tr("true or false is expected")),
        Some("a string") => Some(tr("a text is expected")),
        _ => None,
    };
    match hint {
        Some(h) => trf("Invalid value in {where}: {hint}", &[("where", place), ("hint", h.to_string())]),
        None => trf("Invalid value in {where}", &[("where", place)]),
    }
}

/// A parameter that is not the text it must be.
fn typed_text(name: &str) -> RpcError {
    (-32602, trf("Invalid value in {where}: {hint}", &[("where", name.to_string()), ("hint", tr("a text is expected").to_string())]))
}

/// Validates `record.start`'s parameters into options.
pub fn parse_start(params: &Value) -> Result<RecordOptions, RpcError> {
    let bad = |m: String| (-32602, m);
    // several sources at once: a scene (checked whole here; each layer's monitor name like a source's)
    let scene: Option<crate::scene::Scene> = match params.get("scene").filter(|v| !v.is_null()) {
        Some(v) => Some(param("scene", v)?),
        None => None,
    };
    if let Some(sc) = &scene {
        sc.check().map_err(bad)?;
        for l in &sc.layers {
            plain_source(&l.source)?;
        }
    }
    let source: Source = match (&scene, params.get("source").filter(|v| !v.is_null())) {
        // a scene's first layer stands for it where one source is asked for
        (Some(sc), None) => sc.layers[0].source.clone(),
        (_, v) => param("source", v.unwrap_or(&Value::Null))?,
    };
    // a picture is a layer of a scene, never a recording of its own
    if scene.is_none() && source.is_file() {
        return Err(bad(tr("A picture is shown only as a layer of a scene").into()));
    }
    let path_text = params.get("path").and_then(|p| p.as_str()).ok_or_else(|| typed_text("path"))?;
    plain_max("path", path_text, MAX_PATH_CHARS)?;
    plain_source(&source)?;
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
    // the other scenes the recording may switch to: approved with it, the same size as its scene
    let collection: Vec<crate::scene::Scene> = match params.get("collection").filter(|v| !v.is_null()) {
        Some(v) => param("collection", v)?,
        None => Vec::new(),
    };
    if !collection.is_empty() {
        let Some(sc) = &scene else { return Err(bad(tr("A collection of scenes needs the scene that starts on the air").into())) };
        if collection.len() > MAX_SCENES {
            return Err(bad(trf("At most {n} scenes in a recording", &[("n", MAX_SCENES.to_string())])));
        }
        for c in &collection {
            c.check().map_err(bad)?;
            if (c.width, c.height) != (sc.width, sc.height) {
                return Err(bad(tr("Every scene of a recording has its size").into()));
            }
            for l in &c.layers {
                plain_source(&l.source)?;
            }
        }
    }
    // the approval lists every source the recording may show: a bounded list
    let mut distinct: Vec<&Source> = Vec::new();
    for l in scene.iter().chain(collection.iter()).flat_map(|sc| sc.layers.iter()) {
        if !distinct.contains(&&l.source) {
            distinct.push(&l.source);
        }
    }
    if distinct.len() > MAX_SCENE_SOURCES {
        return Err(bad(trf("At most {n} different sources in a recording", &[("n", MAX_SCENE_SOURCES.to_string())])));
    }
    let mut o = RecordOptions::new(source, path);
    o.scene = scene;
    o.collection = collection;
    // a field of the wrong type is an error, never silently the default: what the person approves is what runs
    let typed = |name: &str, want: &str| bad(trf("Invalid value in {where}: {hint}", &[("where", name.to_string()), ("hint", tr(want).to_string())]));
    if let Some(v) = params.get("overwrite").filter(|v| !v.is_null()) {
        o.overwrite = v.as_bool().ok_or_else(|| typed("overwrite", n_("true or false is expected")))?;
    }
    if let Some(v) = params.get("iso_audio").filter(|v| !v.is_null()) {
        o.iso_audio = v.as_bool().ok_or_else(|| typed("iso_audio", n_("true or false is expected")))?;
    }
    if let Some(v) = params.get("replay_s").filter(|v| !v.is_null()) {
        let n = v
            .as_u64()
            .filter(|n| *n <= u64::from(crate::recorder::MAX_REPLAY_S))
            .ok_or_else(|| typed("replay_s", n_("a whole number from 0 to 600 is expected")))?;
        o.replay_s = n as u32;
    }
    if let Some(v) = params.get("cursor").filter(|v| !v.is_null()) {
        o.cursor = v.as_bool().ok_or_else(|| typed("cursor", n_("true or false is expected")))?;
    }
    if let Some(v) = params.get("encoder").filter(|v| !v.is_null()) {
        let e = v.as_str().ok_or_else(|| typed("encoder", n_("a text is expected")))?;
        o.encoder = Some(cast_core::EncoderKind::parse(e).ok_or_else(|| {
            bad(trf(
                "Unknown value in {where}: {value} (accepted: {accepted})",
                &[("where", "encoder".into()), ("value", quote_short(e)), ("accepted", "nvenc, vaapi, openh264".into())],
            ))
        })?);
    }
    if let Some(c) = params.get("codec") {
        o.codec = param("codec", c)?;
    }
    if let Some(v) = params.get("fps").filter(|v| !v.is_null()) {
        o.fps = v.as_u64().ok_or_else(|| typed("fps", n_("a whole number from 0 up is expected")))?.min(u32::MAX as u64) as u32;
    }
    if let Some(v) = params.get("bitrate_kbps").filter(|v| !v.is_null()) {
        o.bitrate_kbps = v.as_u64().ok_or_else(|| typed("bitrate_kbps", n_("a whole number from 0 up is expected")))?.min(u32::MAX as u64) as u32;
    }
    // the formats recorded at once: 16:9 always, 9:16 and 1:1 when asked (a scene's: each lays its layers out)
    let formats: Vec<cast_core::Format> = cast_core::formats::formats_of(formats_param(params)?).collect();
    if formats.len() > 1 && o.scene.is_none() {
        return Err(bad(tr("The 9:16 and 1:1 formats are made from a scene").into()));
    }
    o.formats = formats;
    o.normalize();
    let sound = |name: &str| {
        bad(trf(
            "Invalid value in {where}: {hint}",
            &[("where", name.to_string()), ("hint", tr("true, false or a device's name is expected").to_string())],
        ))
    };
    o.desktop_audio = Some(audio_choice(params.get("desktop_audio")).ok_or_else(|| sound("desktop_audio"))?);
    o.mic = Some(audio_choice(params.get("mic")).ok_or_else(|| sound("mic"))?);
    for (what, c) in [("desktop_audio", &o.desktop_audio), ("mic", &o.mic)] {
        if let Some(AudioChoice::Named(n)) = c {
            plain(what, n)?;
        }
    }
    // the programs whose sound goes on a track of its own: a short list of plain names, each once
    if let Some(v) = params.get("app_audio").filter(|v| !v.is_null()) {
        let list: Vec<cast_capture::AppSound> = param("app_audio", v)?;
        if list.len() > crate::recorder::MAX_APP_SOUNDS {
            return Err(bad(trf("At most {n} programs' sounds in a recording", &[("n", crate::recorder::MAX_APP_SOUNDS.to_string())])));
        }
        for app in list {
            plain("app_audio", &app.binary)?;
            plain("app_audio", &app.name)?;
            if app.binary.trim().is_empty() && app.name.trim().is_empty() {
                return Err(typed("app_audio", n_("a program's name or binary is expected")));
            }
            let app = cast_capture::AppSound { binary: app.binary.trim().to_string(), name: app.name.trim().to_string() };
            if !o.app_audio.contains(&app) {
                o.app_audio.push(app);
            }
        }
    }
    Ok(o)
}

/// At most this many scenes a recording may switch between.
const MAX_SCENES: usize = 16;
/// At most this many different sources in a scene recording (its scene and the ones it may switch to).
const MAX_SCENE_SOURCES: usize = 16;

/// A random one-time code from the kernel (128 bits, hex).
fn new_token() -> Result<String, RpcError> {
    let mut b = [0u8; 16];
    std::fs::File::open("/dev/urandom").and_then(|mut f| f.read_exact(&mut b)).map_err(|e| (-32000, e.to_string()))?;
    Ok(b.iter().map(|x| format!("{x:02x}")).collect())
}

/// `desktop` and `mic` of an `audio.mute` (or of a start's `muted`): true mutes, false unmutes, left out stays as it is.
fn mutes_param(v: &Value) -> Result<(Option<bool>, Option<bool>), RpcError> {
    let flag = |k: &str| match v.get(k) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::Bool(b)) => Ok(Some(*b)),
        Some(_) => Err((-32602, format!("{k}: {}", tr("expected true or false")))),
    };
    Ok((flag("desktop")?, flag("mic")?))
}

/// What an approval is for: every field of the parsed request, so a different request needs its own approval (what it
/// starts muted aside: [`crate::recorder::MuteSwitch`]).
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

/// A sound's line: whether it is captured is a fixed word of ours ("off", or "ON —" and which device), never a name the
/// requester spelled (a device named "off" reads `ON — device "off"`).
fn audio_text(c: &Option<AudioChoice>) -> String {
    match c {
        None | Some(AudioChoice::Off) => tr("off").into(),
        Some(AudioChoice::Default) => tr("ON — the default device").into(),
        Some(AudioChoice::Named(n)) => trf("ON — device {name}", &[("name", quote_short(n))]),
    }
}

/// The programs' sound's line: each program as its streams name it (quoted: its own word), and that what a program plays
/// may be anything, a microphone too; empty when there is none.
fn app_audio_text(o: &RecordOptions) -> String {
    if o.app_audio.is_empty() {
        return String::new();
    }
    let names: Vec<String> = o
        .app_audio
        .iter()
        .map(|a| match (a.name.is_empty(), a.binary.is_empty()) {
            (false, false) if a.name != a.binary => {
                trf("{name} (program {binary})", &[("name", quote_short(&a.name)), ("binary", quote_short(&a.binary))])
            }
            (false, _) => quote_short(&a.name),
            _ => quote_short(&a.binary),
        })
        .collect();
    trf(
        "ON — {apps}: everything they play, each on a track of its own (a program names itself, and what it plays may be anything, a microphone too)",
        &[("apps", names.join(", "))],
    )
}

/// The media files' sound's lines, one for each file: its path, whole ([`MAX_MEDIA_PATH`]).
fn media_audio_lines(o: &RecordOptions) -> Vec<String> {
    o.media_files().iter().map(|p| trf("ON — {files}", &[("files", quote(&p.to_string_lossy()))])).collect()
}

/// The computer's sound's line: [`audio_text`], and, when the device named is virtual (a mix, a loopback), that it may
/// carry other sounds, a microphone too (so "Microphone: off" does not promise no microphone is heard).
fn desktop_text(o: &RecordOptions) -> String {
    let text = audio_text(&o.desktop_audio);
    if o.desktop_virtual && matches!(o.desktop_audio, Some(AudioChoice::Named(_))) {
        trf("{device} — virtual: it may carry a microphone", &[("device", text)])
    } else {
        text
    }
}

/// Whether something is at a path, no link followed (the file system by default; tests plug a slow one in).
pub type FileExists = Arc<dyn Fn(&Path) -> bool + Send + Sync>;

/// Where the sound devices come from (PipeWire by default; tests plug a fixed list in).
pub type DeviceList = Arc<dyn Fn() -> Result<Vec<cast_capture::AudioDevice>, String> + Send + Sync>;

/// What the person is asked to approve, in words, built from the parsed request (what is shown is what runs).
#[cfg(test)]
fn describe(o: &RecordOptions) -> String {
    describe_with(o, None, std::fs::symlink_metadata(&o.path).is_ok(), &Seen::default())
}

/// The source as the person reads it in an approval (a window's app and title, a camera's name, when they are known).
fn describe_source(source: &Source, seen: &Seen) -> String {
    match source {
        Source::Monitor { connector } => trf("monitor {name}", &[("name", quote_short(connector))]),
        Source::Window { id } => match seen.window(*id) {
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
        Source::Image { path } => {
            trf("image {name}", &[("name", quote_short(&path.file_name().map_or_else(|| path.to_string_lossy(), |n| n.to_string_lossy())))])
        }
        // a media file: its sound goes into the recording too
        Source::Media { path, looped } => trf(
            if *looped { n_("media file {name}, in a loop, with its sound") } else { n_("media file {name}, with its sound") },
            &[("name", quote(&path.file_name().map_or_else(|| path.to_string_lossy(), |n| n.to_string_lossy())))],
        ),
        // a program's camera says so: its name is the one the program gave it
        Source::Camera { node } => match seen.camera(node) {
            Some(c) if c.program => trf("camera {name} (from a program)", &[("name", quote_short(&c.name))]),
            Some(c) => trf("camera {name}", &[("name", quote_short(&c.name))]),
            None => trf("camera {name}", &[("name", quote_short(node))]),
        },
    }
}

/// What the person approves for a preview: what it shows, and what the approval also allows.
fn describe_preview(source: &Source, cursor: bool, seen: &Seen) -> String {
    trf(
        "Show {source} (cursor {cursor}) in Kalango Cast's preview: nothing is recorded. While the preview is open, recording this same source from Kalango Cast, without sound and to a new file, does not ask again.",
        &[("source", describe_source(source, seen)), ("cursor", if cursor { tr("shown") } else { tr("hidden") }.to_string())],
    )
}

/// What the person approves for a scene preview: every source it captures (its windows named), and that nothing is
/// recorded. Unlike a source's preview, it never lets a recording skip the question.
fn describe_scene_preview(scene: &Scene, cursor: bool, found: &Seen) -> String {
    trf(
        "Show the scene {width}×{height} of {sources} (cursor {cursor}) in Kalango Cast's preview: nothing is recorded.",
        &[
            ("width", scene.width.to_string()),
            ("height", scene.height.to_string()),
            ("sources", describe_scene_sources(scene, found)),
            ("cursor", if cursor { tr("shown") } else { tr("hidden") }.to_string()),
        ],
    )
}

/// A scene's sources as the person reads them, each once.
fn describe_scene_sources(scene: &Scene, found: &Seen) -> String {
    let mut seen: Vec<String> = Vec::new();
    for l in &scene.layers {
        let d = describe_source(&l.source, found);
        if !seen.contains(&d) {
            seen.push(d);
        }
    }
    seen.join("; ")
}

/// What the meters ask, one whole sentence for each set of sounds (a sound's name put into another sentence came out as
/// "de o microfone" in Portuguese).
fn levels_question(mic: bool, computer: bool) -> &'static str {
    match (mic, computer) {
        (true, true) => {
            n_("Show the sound levels of the microphone and of the computer's sound in Kalango Cast's meters. Nothing is recorded, kept or sent.")
        }
        (true, false) => n_("Show the sound levels of the microphone in Kalango Cast's meters. Nothing is recorded, kept or sent."),
        _ => n_("Show the sound levels of the computer's sound in Kalango Cast's meters. Nothing is recorded, kept or sent."),
    }
}

/// What request `o` records, as the person reads it: a scene's every source (its scene and the ones it may switch to,
/// each once), or the one source (`window`: the app and title of the one window recorded; `found`: what the
/// compositor and PipeWire told about the other sources, a scene's windows and the cameras).
fn source_text(o: &RecordOptions, window: Option<(&str, &str)>, found: &Seen) -> String {
    match &o.scene {
        // a scene: every layer's source is approved (their places do not change what is captured)
        Some(sc) => trf(
            "scene {width}×{height} of {sources}",
            &[
                ("width", sc.width.to_string()),
                ("height", sc.height.to_string()),
                ("sources", {
                    let mut seen: Vec<String> = Vec::new();
                    for l in sc.layers.iter().chain(o.collection.iter().flat_map(|c| c.layers.iter())) {
                        let d = describe_source(&l.source, found);
                        if !seen.contains(&d) {
                            seen.push(d);
                        }
                    }
                    seen.join("; ")
                }),
            ],
        ),
        None => {
            let mut one = found.clone();
            if let (Source::Window { id }, Some((app, title))) = (&o.source, window) {
                one.windows.push((*id, (app.to_string(), title.to_string())));
            }
            describe_source(&o.source, &one)
        }
    }
}

/// The short facts of request `o` (see [`Facts`]), the same words the description uses ([`source_text`] for what it
/// records).
fn facts_of(o: &RecordOptions, window: Option<(&str, &str)>, found: &Seen) -> Facts {
    let source = source_text(o, window, found);
    // each sound also in a file of its own, and each video source of a scene: more files with the person's sound and
    // pictures
    let pictures = o.video_isos().0.len();
    let iso_audio = match (o.iso_audio, o.overwrite, pictures) {
        (false, ..) => String::new(),
        (true, true, 0) => tr("one per sound, next to the file (replacing the ones of the same name)").to_string(),
        (true, false, 0) => tr("one per sound, next to the file").to_string(),
        (true, true, n) => {
            trf("one per sound and one per video source ({n}), next to the file (replacing the ones of the same name)", &[("n", n.to_string())])
        }
        (true, false, n) => trf("one per sound and one per video source ({n}), next to the file", &[("n", n.to_string())]),
    };
    // the last seconds kept in memory: they can become a clip without another approval
    let replay = if o.replay_s > 0 {
        trf("the last {n} s in memory (not on disk), saved as a clip only when asked", &[("n", o.replay_s.to_string())])
    } else {
        String::new()
    };
    Facts {
        program: String::new(),
        source,
        desktop_audio: desktop_text(o),
        mic: audio_text(&o.mic),
        app_audio: app_audio_text(o),
        // (whole paths, as the file's: the window cuts them in the middle)
        media_audio: media_audio_lines(o),
        // the folder and the file: the same file name in another folder is another destination (escaped; at most 4096
        // characters, the window cuts it in the middle and the description has it whole)
        file: quote(&o.path.to_string_lossy()),
        iso_audio,
        replay,
        window: false,
        scopes: Vec::new(),
        grant_note: String::new(),
        windows: Vec::new(),
    }
}

/// Refuses a question the window would cut ([`MAX_APPROVAL_CHARS`]): what the person allows is what they read.
fn fits_the_question(what: &str) -> Result<(), RpcError> {
    if what.chars().count() > MAX_APPROVAL_CHARS {
        let why = tr("What this recording captures does not fit in the question to the person: use shorter paths or fewer media files");
        return Err((-32602, why.into()));
    }
    Ok(())
}

/// What the person reads in full: who asks, then [`describe_with`].
fn describe_request(program: &str, o: &RecordOptions, window: Option<(&str, &str)>, exists: bool, found: &Seen) -> String {
    format!("{}: {program}\n{}", tr("Program"), describe_with(o, window, exists, found))
}

/// `exists`: whether something is at the path now (the service asks the file system off its locks, with a deadline).
fn describe_with(o: &RecordOptions, window: Option<(&str, &str)>, exists: bool, found: &Seen) -> String {
    let mode = match (o.overwrite, exists) {
        (true, true) => tr("REPLACES an existing recording"),
        (true, false) => tr("new file (overwrite allowed, nothing there now)"),
        (false, true) => tr("refused: the file already exists"),
        (false, false) => tr("new file"),
    };
    let Facts { source, desktop_audio, mic, app_audio, media_audio, iso_audio, replay, .. } = facts_of(o, window, found);
    let file = quote(&o.path.file_name().unwrap_or_default().to_string_lossy());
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
    let mut facts = vec![
        // what decides the approval comes first (the mode and the file), then the short facts, each cut to fit; the
        // folder, whole and the longest (up to 4096 characters), goes last, so a window that cuts a long text still
        // shows what is recorded (the source, the sounds) above it
        (tr("Mode"), mode.to_string()),
        (tr("File"), file),
        (tr("Source"), source),
        (tr("Desktop sound"), desktop_audio),
        (tr("Microphone"), mic),
    ];
    if !app_audio.is_empty() {
        facts.push((tr("Programs' sound"), app_audio));
    }
    facts.push((tr("Video"), video));
    let others = o.format_paths();
    if !others.is_empty() {
        // the other formats' files: said whole (more files of what is recorded, with its sound)
        let list = others
            .iter()
            .map(|(f, p)| {
                trf("{format} in {file}", &[("format", f.name().to_string()), ("file", quote(&p.file_name().unwrap_or_default().to_string_lossy()))])
            })
            .collect::<Vec<_>>()
            .join("; ");
        let replacing = o.overwrite && others.iter().any(|(_, p)| std::fs::symlink_metadata(p).is_ok());
        facts.push((tr("Other formats"), if replacing { trf("{list} (replacing the ones of the same name)", &[("list", list)]) } else { list }));
    }
    if !iso_audio.is_empty() {
        facts.push((tr("ISO sound files"), iso_audio));
    }
    // each video source of the scenes alone in a file of its own: said whole, each with its file (and why one is not,
    // or none is)
    let (alone, why_not) = o.video_isos();
    let list = alone
        .iter()
        .map(|(_, name, p)| {
            trf("{format} in {file}", &[("format", name.clone()), ("file", quote(&p.file_name().unwrap_or_default().to_string_lossy()))])
        })
        .chain(why_not)
        .collect::<Vec<_>>();
    if !list.is_empty() {
        facts.push((tr("Each source in its own file (ISO)"), list.join("; ")));
    }
    if !replay.is_empty() {
        facts.push((tr("Replay buffer"), replay));
    }
    facts.push((tr("Folder"), folder));
    // the media files after everything else, each whole on a line of its own: no other line is pushed out of view by them
    for file in media_audio {
        facts.push((tr("Media files' sound"), file));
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
        if method == "record.start" {
            // this program's new request: its own last one's error is not its newest any more (another's never changes)
            self.core.forget_start_error(requester_of(ctx));
        }
        let result = self.call(ctx, method, &params);
        if let ("record.start", Err((code, msg))) = (method, &result) {
            // a request that started nothing (held for the person is not an end): its error, for this program's status
            if *code != CONSENT_REQUIRED {
                self.core.note_start_error(requester_of(ctx), msg);
            }
        }
        let id = id?;
        let mut reply = match result {
            Ok(v) => json!({"jsonrpc": "2.0", "id": id, "result": v}),
            Err((CONSENT_REQUIRED, msg)) if msg.contains(ID_MARK) => {
                let mut parts = msg.splitn(3, ID_MARK);
                let (message, request_id) = (parts.next().unwrap_or_default(), parts.next().unwrap_or_default());
                let ttl_s: u64 = parts.next().and_then(|t| t.parse().ok()).unwrap_or_default();
                // the request's id, and how long it stays valid (what a client that waits for the person waits at most)
                let data = json!({"request_id": request_id, "ttl_s": ttl_s});
                json!({"jsonrpc": "2.0", "id": id, "error": {"code": CONSENT_REQUIRED, "message": message, "data": data}})
            }
            Err((code, msg)) if msg.contains(CLIP_MARK) => {
                let (message, clip) = msg.split_once(CLIP_MARK).unwrap_or_default();
                let data = json!({"id": clip.parse::<u64>().ok()});
                json!({"jsonrpc": "2.0", "id": id, "error": {"code": code, "message": message, "data": data}})
            }
            // how a request asked again ended, said in words and in the data
            Err((code, msg)) if msg.contains(ENDED_MARK) => {
                let (message, how) = msg.split_once(ENDED_MARK).unwrap_or_default();
                json!({"jsonrpc": "2.0", "id": id, "error": {"code": code, "message": message, "data": {"ended": how}}})
            }
            Err((code, msg)) => error(&id, code, msg),
        };
        plainly(&mut reply);
        Some(reply)
    }

    /// Shows a source in the person's app before a recording: only for that app (it holds the daemon's secret; the
    /// picture goes to the region only it receives), after the person approves it, one at a time. A recording feeds
    /// the region itself, so nothing starts while one is under way.
    /// `scene.picture {paths}`: pictures a layer on the air shows (the recording's scene, the preview's) changed — the
    /// app drew its live captions again into the same files — and are shown anew from the next canvas. Why it asks no
    /// one: a picture captures nothing (it is the app's own file, read under the rules of any picture: an absolute path,
    /// a regular file of the person's, not a link, writable by them alone, exactly as long as its header says); only a
    /// picture a layer already shows can change, so nothing new is captured and no layer is added; and only the app that
    /// spawned this daemon (it holds the secret) may ask, as for a preview. How many pictures changed.
    fn refresh_pictures(&self, params: &Value) -> Result<Value, RpcError> {
        let app = |e: String| (-32000, e);
        self.authenticate(params)?;
        let paths: Vec<PathBuf> = param("paths", params.get("paths").unwrap_or(&Value::Null))?;
        if paths.is_empty() || paths.len() > MAX_REFRESHED_PICTURES {
            return Err((-32602, trf("From 1 to {n} pictures at a time", &[("n", MAX_REFRESHED_PICTURES.to_string())])));
        }
        if paths.iter().any(|p| !p.is_absolute()) {
            return Err((-32602, tr("A picture's path must be absolute").into()));
        }
        let mut updated = 0;
        // which recording, with the lock; its pictures read again without it
        let live = self.running_now().ok();
        for p in &paths {
            if let Some(live) = &live {
                updated += live.refresh_picture(p).map_err(app)?;
            }
            if let Some(run) = lock(&self.core.previewing).as_ref() {
                updated += run.run.refresh_picture(p).map_err(app)?;
            }
        }
        Ok(json!({"updated": updated}))
    }

    /// Asks the person about a preview (it shows what is captured; nothing is recorded): the same question and the same
    /// rules as a recording's (held, approved once, for the program that asked), with what it shows as its source; never
    /// allowed for longer (each preview is asked). The approval used, and the facts asked with (to give it back).
    fn preview_consent(
        &self,
        ctx: Option<&ConnCtx>,
        exe: Option<&Exe>,
        key: &str,
        what: &str,
        source: String,
    ) -> Result<(Option<Approval>, Facts), RpcError> {
        let requester = requester_of(ctx);
        let from_window = self.is_caller_window(ctx);
        let verified = ctx.is_some_and(|c| c.pidfd.is_some());
        let facts = Facts { program: program_of(requester, from_window, exe, verified), source, window: from_window, ..Facts::default() };
        let asks = Asks::default();
        let _asking = lock(&self.asking);
        self.prompt_gate(key, requester, None, exe, &asks)?;
        let used = self.check_consent(key.to_string(), what.to_string(), facts.clone(), requester, asker_of(ctx), None, exe, &asks)?;
        Ok((used, facts))
    }

    /// Whether the window's sound meters may read the microphone and/or the computer's sound (`mic`, `sound`): the app
    /// reads them only to show their levels (nothing is recorded, kept or sent), and only once the person allowed it
    /// like a recording: a grant of the meters' own ("this session" or "always"), or one that lets the window record
    /// those sounds. With `"ask": true` (the person pressed "Show levels") the person is asked in the same dialog, for
    /// now, this session or always; otherwise nobody is asked. The window only (its secret).
    fn levels_allow(&self, ctx: Option<&ConnCtx>, exe: Option<&Exe>, params: &Value) -> Result<Value, RpcError> {
        self.authenticate(params)?;
        let flag = |name: &str| match params.get(name) {
            None => Ok(false),
            Some(Value::Bool(b)) => Ok(*b),
            Some(_) => Err((-32602, format!("{name}: {}", tr("expected true or false")))),
        };
        let sounds = Sounds { mic: flag("mic")?, computer: flag("sound")?, others: Vec::new() };
        let ask = flag("ask")?;
        if self.consent == Consent::Allow {
            return Ok(json!({"allowed": true, "scope": "allow"}));
        }
        let requester = requester_of(ctx);
        let key = format!("levels:{}:{}", sounds.mic, sounds.computer);
        // allowed for longer: the meters' own grant, or the window's to record these very sounds
        if let Some(scope) = self.grants.allows(&Who::Levels, &sounds).or_else(|| self.grants.allows(&Who::Window, &sounds)) {
            // the question the person answered for longer is used up by it (it waits for nobody)
            let mut slot = lock(&self.pending);
            if slot.as_ref().is_some_and(|p| p.fingerprint == key && p.requester == requester && p.approved) {
                *slot = None;
            }
            return Ok(json!({"allowed": true, "scope": scope.word()}));
        }
        if !ask {
            return Ok(json!({"allowed": false}));
        }
        let from_window = self.is_caller_window(ctx);
        let verified = ctx.is_some_and(|c| c.pidfd.is_some());
        let heard = |on: bool| audio_text(&Some(if on { AudioChoice::Default } else { AudioChoice::Off }));
        let asks = Asks { grant: Some((Who::Levels, sounds.clone())), note: String::new(), by_hand: true };
        let facts = Facts {
            program: program_of(requester, from_window, exe, verified),
            source: tr("Sound levels only, in the meters of Kalango Cast's window").into(),
            mic: heard(sounds.mic),
            desktop_audio: heard(sounds.computer),
            file: tr("none: nothing is recorded, kept or sent").into(),
            window: from_window,
            scopes: asks.scopes(),
            ..Facts::default()
        };
        let what = tr(levels_question(sounds.mic, sounds.computer)).to_string();
        let _asking = lock(&self.asking);
        self.prompt_gate(&key, requester, None, exe, &asks)?;
        match self.check_consent(key, what, facts, requester, asker_of(ctx), None, exe, &asks)? {
            Some(_) => Ok(json!({"allowed": true, "scope": "once"})),
            // allowed for longer meanwhile (the person chose it in the dialog): said as such
            None => Ok(json!({"allowed": true, "scope": self.grants.allows(&Who::Levels, &sounds).map_or("allow", Scope::word)})),
        }
    }

    fn preview_start(&self, ctx: Option<&ConnCtx>, exe: Option<&Exe>, params: &Value) -> Result<Value, RpcError> {
        let app = |e: String| (-32000, e);
        self.authenticate(params)?;
        if let Some(scene) = params.get("scene").filter(|v| !v.is_null()) {
            return self.preview_scene(ctx, exe, params, scene);
        }
        let source: Source = param("source", params.get("source").unwrap_or(&Value::Null))?;
        if source.is_file() {
            return Err((-32602, tr("A picture is shown only as a layer of a scene").into()));
        }
        plain_source(&source)?;
        let cursor = params.get("cursor").and_then(Value::as_bool).unwrap_or(true);
        let _one = lock(&self.core.preview_starting);
        if !matches!(*self.core.slot.lock(), Slot::Idle) {
            return Ok(json!({"previewing": false, "recording": true}));
        }
        let window = match &source {
            Source::Window { id } => self.window_info(*id),
            _ => None,
        };
        // a camera is one node there now (or refused before anybody is asked), named as PipeWire names it
        let mut seen = if matches!(source, Source::Camera { .. } | Source::Area { .. }) {
            self.sources_now(std::iter::once(&source)).map_err(app)?
        } else {
            Seen::default()
        };
        if let (Source::Window { id }, Some((a, t))) = (&source, &window) {
            seen.windows.push((*id, (a.clone(), t.clone())));
        }
        let approved = seen.approved();
        let key = preview_key(&source, cursor, &approved.cameras);
        if lock(&self.core.previewing).as_ref().is_some_and(|p| p.key == key) {
            return Ok(json!({"previewing": true}));
        }
        let what = describe_preview(&source, cursor, &seen);
        // always asked (unless it is the one showing): its approval also lets the app record this source without asking
        let (used, facts) = self.preview_consent(ctx, exe, &key, &what, describe_source(&source, &seen))?;
        let region = self.core.preview_region().ok_or_else(|| app(tr("The live picture's region could not be made").into()))?;
        // one capture at a time: the one showing something else stops first
        self.core.stop_preview();
        let started = match &self.previewer {
            Some(p) => p(PreviewOf::Source(&source, &approved), cursor, self.dbus_address.as_deref(), region),
            None => crate::recorder::Preview::start(&source, cursor, self.dbus_address.as_deref(), &approved, region)
                .map(|p| Box::new(p) as Box<dyn Previewing>),
        };
        match started {
            Ok(run) => {
                *lock(&self.core.previewing) = Some(PreviewRun { key, shows: vec![source], cursor, approved, canvas: None, run });
                self.core.watch_preview();
                Ok(json!({"previewing": true}))
            }
            Err(e) => {
                // the compositor failed, not the request: the approval stands for a retry
                self.restore_approval(key, what, facts, used);
                Err(app(e))
            }
        }
    }

    /// Shows a scene in the person's app before a recording (the editor's live picture), composed as a recording
    /// would: the rules of a source's preview (the app only, approved by the person, one at a time, never while
    /// recording) and a scene recording's source checks (every source there now, windows by their app, refused
    /// otherwise). A different scene replaces the one showing: at once, from the running captures, when it captures
    /// nothing the showing one does not (the same sources and cursor: the person approved those); otherwise it is
    /// asked about like a new preview.
    fn preview_scene(&self, ctx: Option<&ConnCtx>, exe: Option<&Exe>, params: &Value, scene: &Value) -> Result<Value, RpcError> {
        let app = |e: String| (-32000, e);
        let scene: Scene = param("scene", scene)?;
        scene.check().map_err(|e| (-32602, e))?;
        for l in &scene.layers {
            plain_source(&l.source)?;
        }
        let cursor = params.get("cursor").and_then(Value::as_bool).unwrap_or(true);
        let formats = formats_param(params)?;
        let _one = lock(&self.core.preview_starting);
        if !matches!(*self.core.slot.lock(), Slot::Idle) {
            return Ok(json!({"previewing": false, "recording": true}));
        }
        let found = self.sources_now(scene.layers.iter().map(|l| &l.source)).map_err(app)?;
        let approved = found.approved();
        let key = scene_preview_key(&scene, formats, cursor, &approved.cameras);
        if lock(&self.core.previewing).as_ref().is_some_and(|p| p.key == key) {
            return Ok(json!({"previewing": true}));
        }
        let sources = scene_sources(&scene);
        // the one showing captures all of it already: shown in its place at once (held, so a stop waits for it)
        let covered = {
            let mut running = lock(&self.core.previewing);
            match running.as_mut() {
                Some(p) if p.covers(&sources, cursor, &approved) => {
                    if p.canvas == Some((scene.width, scene.height, formats)) && p.run.show(&scene).is_ok() {
                        p.key = key;
                        p.shows = sources;
                        p.approved = approved;
                        return Ok(json!({"previewing": true}));
                    }
                    true
                }
                _ => false,
            }
        };
        let what = describe_scene_preview(&scene, cursor, &found);
        // pictures alone are the person's own files: nothing to approve
        let private = scene.layers.iter().any(|l| l.source.needs_consent());
        let (used, facts) = if covered || !private {
            (None, Facts::default())
        } else {
            let sources = describe_scene_sources(&scene, &found);
            self.preview_consent(ctx, exe, &key, &what, sources)?
        };
        let region = self.core.preview_region().ok_or_else(|| app(tr("The live picture's region could not be made").into()))?;
        self.core.stop_preview();
        let started = match &self.previewer {
            Some(p) => p(PreviewOf::Scene(&scene, formats, &approved), cursor, self.dbus_address.as_deref(), region),
            None => crate::recorder::Preview::start_scene(&scene, formats, cursor, self.dbus_address.as_deref(), approved.clone(), region)
                .map(|p| Box::new(p) as Box<dyn Previewing>),
        };
        match started {
            Ok(run) => {
                let canvas = Some((scene.width, scene.height, formats));
                *lock(&self.core.previewing) = Some(PreviewRun { key, shows: sources, cursor, approved, canvas, run });
                self.core.watch_preview();
                Ok(json!({"previewing": true}))
            }
            Err(e) => {
                self.restore_approval(key, what, facts, used);
                Err(app(e))
            }
        }
    }

    /// Every one of `sources` is there now (each monitor connected, each window open, each camera offered, each picture
    /// a good file), or a reason: the windows' apps and titles and the cameras' names, as the compositor and PipeWire
    /// tell them (what the person approves, and the apps the windows' captures are held to).
    fn sources_now<'s>(&self, sources: impl Iterator<Item = &'s Source>) -> Result<Seen, String> {
        // the compositor is asked only when the screen is shown, PipeWire only when a camera is
        let mut screens: Option<cast_capture::Sources> = None;
        let mut cameras: Option<Vec<cast_capture::Camera>> = None;
        let mut found = Seen::default();
        for source in sources {
            match source {
                // a bad picture fails here, before anybody is asked to approve it
                Source::Image { path } => {
                    cast_core::picture::check(path)?;
                }
                // a media file is the person's: there and readable now (it is decoded when its layer appears)
                Source::Media { path, .. } => {
                    cast_capture::media::check(path).map_err(|e| format!("{}: {}", path.display(), e.0))?;
                }
                Source::Camera { node } => {
                    let now = match &mut cameras {
                        Some(c) => c,
                        None => cameras.insert(self.cameras_now()?),
                    };
                    // one node of that name, or refused: the approval names the very node that is captured (its serial)
                    let c = cast_capture::cameras::the_one(now, node, &quote_short(node)).map_err(|e| e.0)?;
                    if found.camera(node).is_none() {
                        found.cameras.push(c.clone());
                    }
                }
                Source::Window { id } => {
                    let now = match &mut screens {
                        Some(n) => n,
                        None => screens.insert(self.screens()?),
                    };
                    match now.windows.iter().find(|w| w.id == *id) {
                        Some(w) if found.window(*id).is_none() => found.windows.push((*id, (w.app_id.clone(), w.title.clone()))),
                        Some(_) => {}
                        None => return Err(trf("Window {id} of the scenes is not open", &[("id", id.to_string())])),
                    }
                }
                Source::Monitor { connector } | Source::Area { connector, .. } => {
                    let now = match &mut screens {
                        Some(n) => n,
                        None => screens.insert(self.screens()?),
                    };
                    let Some(m) = now.monitors.iter().find(|m| &m.connector == connector) else {
                        return Err(trf("Monitor {name} of the scenes is not connected", &[("name", quote_short(connector))]));
                    };
                    area_on_monitor(source, m)?;
                }
            }
        }
        Ok(found)
    }

    /// Holds a request until the person approves it, or lets it through when it was approved (once) or consent is
    /// not asked for.
    fn check_consent(
        &self,
        fingerprint: String,
        what: String,
        facts: Facts,
        requester: Option<(u32, u64)>,
        asker: Option<Arc<std::os::fd::OwnedFd>>,
        shown_id: Option<&str>,
        exe: Option<&Exe>,
        asks: &Asks,
    ) -> Result<Option<Approval>, RpcError> {
        if self.consent == Consent::Allow {
            return Ok(None);
        }
        // the program the person allowed for longer (decided again here, with the lock: a grant removed meanwhile asks):
        // nobody is asked, the recording is exactly what was requested, and who it was is told (never a secret)
        if let Some(scope) = asks.allowed(&self.grants, shown_id) {
            self.emit(Event::ConsentAutoApproved { program: facts.program, scope: scope.word() });
            return Ok(None);
        }
        // a daemon the app started asks through the app only: a new request waits for it, never for the terminal
        let handler_only = self.core.handler_only.load(Ordering::Acquire);
        let mut waited = false;
        loop {
            let mut slot = lock(&self.pending);
            // events go out after the lock is released: the hook is somebody else's code (a terminal that may not take it)
            let mut events = Vec::new();
            if let Some(p) = slot.as_ref() {
                if p.created.elapsed() > self.limits.ttl {
                    self.remember_end(&p.id, Ended::Expired);
                    *slot = None;
                } else if p.approved && p.asker_gone() {
                    // allowed for a program that has ended: nobody can use it (only it had the id), it goes now
                    *slot = None;
                }
            }
            match self.verdict(slot.as_ref(), &fingerprint, requester, shown_id) {
                Verdict::Refused(e) => return Err(e),
                // the request held for this program: approved, it is used (once); still waiting, no new code, no notice
                Verdict::Held => {
                    if let Some(p) = slot.as_ref().filter(|p| p.approved) {
                        // used only by a process that runs the very executable that asked (one that ran another file
                        // since, or another program that got the id, gets nothing: the approval is dropped)
                        if p.exe.as_ref() != exe {
                            *slot = None;
                            return Err(program_changed());
                        }
                        let used = Approval {
                            created: p.created,
                            restored: p.restored,
                            id: p.id.clone(),
                            requester: p.requester,
                            asker: p.asker.clone(),
                            exe: p.exe.clone(),
                            windows: p.facts.windows.clone(),
                        };
                        *slot = None;
                        return Ok(Some(used));
                    }
                }
                // a new request, on a daemon whose handler is not registered (yet): it waits for one, once
                Verdict::New if handler_only && !self.has_handler() => {
                    drop(slot);
                    if waited || !self.wait_for_handler(self.limits.handler_wait) {
                        return Err(no_handler());
                    }
                    waited = true;
                    continue;
                }
                Verdict::New => {
                    // a new request (also the very same request from another program: who asks is part of it, and the
                    // answer must not tell that program what is held) replaces the held one, when [`Daemon::verdict`]
                    // lets it; never silently: the handler is told which one died
                    if let Some(old) = slot.as_ref() {
                        self.remember_end(&old.id, Ended::Replaced);
                        events.push(Event::ConsentSuperseded { request_id: old.id.clone() });
                    }
                    let token = new_token()?;
                    let id = new_token()?[..16].to_string();
                    *slot = Some(Pending {
                        token: token.clone(),
                        id: id.clone(),
                        what: what.clone(),
                        facts: facts.clone(),
                        fingerprint: fingerprint.clone(),
                        requester,
                        asker: asker.clone(),
                        exe: exe.cloned(),
                        grant: asks.grant.clone(),
                        created: Instant::now(),
                        approved: false,
                        wrong: 0,
                        restored: false,
                    });
                    events.push(Event::ConsentRequested { what: what.clone(), facts: facts.clone(), token, request_id: id, ttl: self.limits.ttl });
                }
            }
            // the id, and the seconds the request has left, travel in the error's data (see `handle_from`)
            let id = slot.as_ref().map(|p| p.id.clone()).unwrap_or_default();
            let ttl_s = slot.as_ref().map_or(0, |p| self.limits.ttl.saturating_sub(p.created.elapsed()).as_secs());
            drop(slot);
            let mut asked = true;
            for e in events {
                let request = matches!(e, Event::ConsentRequested { .. });
                let delivered = self.emit(e);
                if request {
                    asked = delivered;
                }
            }
            if handler_only && !asked {
                // the handler could not take it (its connection died): the request is dropped, its code shown nowhere
                let mut slot = lock(&self.pending);
                if slot.as_ref().is_some_and(|p| p.id == id) {
                    *slot = None;
                }
                return Err(no_handler());
            }
            return Err((CONSENT_REQUIRED, format!("consent_required{ID_MARK}{id}{ID_MARK}{ttl_s}")));
        }
    }

    /// The sources on offer now: the compositor's monitors and windows, and the cameras PipeWire offers (tests plug a
    /// fixed list in). Cameras PipeWire cannot tell about leave the list without them.
    fn listed(&self) -> Result<cast_capture::Sources, String> {
        match &self.sources {
            Some(list) => list(),
            None => {
                let mut s = self.screens()?;
                s.cameras = cast_capture::cameras::list().unwrap_or_else(|e| {
                    eprintln!("{}: {e}", tr("cameras"));
                    Vec::new()
                });
                Ok(s)
            }
        }
    }

    /// The compositor's monitors and windows now (no camera is looked for).
    fn screens(&self) -> Result<cast_capture::Sources, String> {
        match &self.sources {
            Some(list) => list(),
            None => {
                let cast = cast_capture::ScreenCast::connect(self.dbus_address.as_deref()).map_err(|e| e.0)?;
                cast.sources().map_err(|e| e.0)
            }
        }
    }

    /// The cameras PipeWire offers now (none is opened to know it).
    fn cameras_now(&self) -> Result<Vec<cast_capture::Camera>, String> {
        match &self.sources {
            Some(list) => Ok(list()?.cameras),
            // every node apart: two of one name must not look like one
            None => cast_capture::cameras::all().map_err(|e| e.0),
        }
    }

    /// Pins the sounds named by device to the devices PipeWire has now (their `object.serial`): a name that is not a
    /// sink (the computer's sound) or a source (a microphone) right now is refused, so the person is never asked about a
    /// device that does not exist, and the capture never falls back to the default one for it.
    fn resolve_devices(&self, o: &mut RecordOptions) -> Result<(), RpcError> {
        let named = |c: &Option<AudioChoice>| match c {
            Some(AudioChoice::Named(n)) => Some(n.clone()),
            _ => None,
        };
        let (desktop, mic) = (named(&o.desktop_audio), named(&o.mic));
        if desktop.is_none() && mic.is_none() {
            return Ok(());
        }
        let devices = match &self.devices {
            Some(list) => list(),
            None => cast_capture::audio_devices().map_err(|e| e.0),
        }
        .map_err(|e| (-32000, format!("{}: {e}", tr("The sound devices could not be listed"))))?;
        let find = |name: &str, sink: bool| devices.iter().find(|d| d.sink == sink && d.name == name);
        if let Some(n) = desktop {
            let d = find(&n, true).ok_or_else(|| {
                (-32602, trf("There is no sound output {name} to record: only a device that exists can be asked for", &[("name", quote_short(&n))]))
            })?;
            o.desktop_serial = Some(d.serial.clone());
            o.desktop_virtual = d.virtual_device;
        }
        if let Some(n) = mic {
            o.mic_serial = Some(
                find(&n, false)
                    .ok_or_else(|| {
                        (
                            -32602,
                            trf("There is no microphone {name} to record: only a device that exists can be asked for", &[("name", quote_short(&n))]),
                        )
                    })?
                    .serial
                    .clone(),
            );
        }
        Ok(())
    }

    /// An area is wholly on its monitor as the compositor lists it now, or a reason (before anybody is asked). A monitor
    /// the compositor does not list, or a compositor that cannot be asked, passes here: the capture then fails with a
    /// reason, never recording the whole monitor ([`crate::recorder`]).
    fn area_on_screen(&self, source: &Source) -> Result<(), RpcError> {
        let Source::Area { connector, .. } = source else { return Ok(()) };
        let sources = match &self.sources {
            Some(list) => list().ok(),
            None => cast_capture::ScreenCast::connect(self.dbus_address.as_deref()).ok().and_then(|s| s.sources().ok()),
        };
        match sources.as_ref().and_then(|s| s.monitors.iter().find(|m| &m.connector == connector)) {
            Some(m) => area_on_monitor(source, m).map_err(|e| (-32602, e)),
            None => Ok(()),
        }
    }

    /// One window recorded alone (no scene): its id, app and title as the compositor lists it now; refused when it does not
    /// list it (only a window that is open can be asked for). Nothing for any other source.
    fn single_window(&self, o: &RecordOptions) -> Result<Option<(u64, String, String)>, RpcError> {
        let (None, Source::Window { id }) = (&o.scene, &o.source) else { return Ok(None) };
        let (app, title) = self.window_info(*id).ok_or_else(|| {
            (-32602, trf("There is no window {id} to record: only a window that is open can be asked for", &[("id", id.to_string())]))
        })?;
        Ok(Some((*id, app, title)))
    }

    /// The app and title of window `id`, as the compositor says; `None` when it does not list it (or cannot be asked).
    fn window_info(&self, id: u64) -> Option<(String, String)> {
        let w = self.screens().ok()?.windows.into_iter().find(|w| w.id == id)?;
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
    fn restore_approval(&self, fingerprint: String, what: String, facts: Facts, used: Option<Approval>) {
        let Some(used) = used else { return };
        if used.restored || used.created.elapsed() > self.limits.ttl {
            return;
        }
        let Ok(token) = new_token() else { return };
        {
            let mut slot = lock(&self.pending);
            if slot.is_none() {
                *slot = Some(Pending {
                    token,
                    id: used.id,
                    what,
                    facts,
                    fingerprint,
                    requester: used.requester,
                    asker: used.asker,
                    exe: used.exe,
                    grant: None,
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
        // for how long: this request only (the default), or the program for the session or always
        let scope = match params.get("scope") {
            None => None,
            Some(Value::String(s)) if s == "once" => None,
            Some(Value::String(s)) if s == "session" => Some(Scope::Session),
            Some(Value::String(s)) if s == "always" => Some(Scope::Always),
            Some(_) => return Err((-32602, format!("scope: {}", tr("expected once, session or always")))),
        };
        let invalid = || (-32002, tr("Invalid or expired approval code").to_string());
        let mut slot = lock(&self.pending);
        let p = slot.as_mut().ok_or_else(invalid)?;
        if p.created.elapsed() > self.limits.ttl {
            self.remember_end(&p.id, Ended::Expired);
            *slot = None;
            return Err(invalid());
        }
        if !ct_eq(p.token.as_bytes(), token.as_bytes()) {
            p.wrong += 1;
            if p.wrong >= MAX_WRONG_CODES {
                *slot = None;
            }
            return Err(invalid());
        }
        // for longer: only a program the service knows for sure (see [`Facts::scopes`]); kept before the yes counts
        // (an "always" that cannot be written is not given, and the request stays to be answered)
        if let Some(scope) = scope {
            let Some((who, sounds)) = p.grant.clone() else {
                return Err((-32602, tr("This program can be allowed only for this request").to_string()));
            };
            if scope == Scope::Always && !matches!(who, Who::Window | Who::Levels) {
                return Err((
                    -32602,
                    tr("Only Kalango Cast's own window can be allowed always; another program, for this session at most").to_string(),
                ));
            }
            let since = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0);
            self.grants
                .grant(Grant { who, scope, sounds, since })
                .map_err(|e| (-32000, trf("The permission could not be kept: {why}", &[("why", e)])))?;
        }
        p.approved = true;
        // a yes ends the no's in a row (never a "do not ask again")
        let key = ProgramKey::of(p.exe.as_ref(), p.requester);
        drop(slot);
        lock(&self.refusals).retain(|k, r| *k != key || r.blocked);
        Ok(json!({"approved": true}))
    }

    /// The program that asked withdraws its question (it changed its mind): the dialog closes (the window is told), and
    /// its next question waits until the person had `read_time` to read this one (a withdrawal is never a quick way to
    /// change what the person is reading). Only who shows the request's id (which only who asked was given).
    fn cancel(&self, params: &Value, requester: Option<(u32, u64)>) -> Result<Value, RpcError> {
        let id = params.get("request_id").and_then(Value::as_str).ok_or((-32602, "request_id".to_string()))?;
        let gone = || (-32000, tr("This request is no longer waiting: it was answered, replaced or has expired. Ask again").to_string());
        let mut slot = lock(&self.pending);
        // the request's id names it, and only who asked was given it
        let p = slot.as_ref().filter(|p| p.created.elapsed() <= self.limits.ttl && ct_eq(id.as_bytes(), p.id.as_bytes())).ok_or_else(gone)?;
        let (asker, read_until) = (p.requester, p.created + self.limits.read_time);
        let request_id = p.id.clone();
        self.remember_end(&request_id, Ended::Withdrawn);
        *slot = None;
        drop(slot);
        if !self.is_window(asker) {
            let mut turns = lock(&self.next_question);
            for who in [asker, requester] {
                let next = turns.entry(who).or_insert(read_until);
                *next = (*next).max(read_until);
            }
        }
        self.emit(Event::ConsentSuperseded { request_id });
        Ok(json!({"cancelled": true}))
    }

    /// The person said no: the held request is dropped (a new `record.start` asks again, with a new code). The program
    /// that asked (by its executable) waits before it may ask again, longer after each no in a row; with `"again":
    /// false` ("deny and do not ask again") it is not asked again while this service runs. The window's own requests
    /// are the person's: never held back.
    fn deny(&self, params: &Value) -> Result<Value, RpcError> {
        let token = params.get("token").and_then(|t| t.as_str()).ok_or((-32602, "token".to_string()))?;
        let block = match params.get("again") {
            None => false,
            Some(Value::Bool(again)) => !again,
            Some(_) => return Err((-32602, format!("again: {}", tr("expected true or false")))),
        };
        let mut slot = lock(&self.pending);
        match slot.as_ref() {
            // only the code of the request held now: a stale one (of a request this one replaced) denies nothing
            Some(p) if ct_eq(p.token.as_bytes(), token.as_bytes()) && p.created.elapsed() <= self.limits.ttl => {
                let (key, window) = (ProgramKey::of(p.exe.as_ref(), p.requester), self.is_window(p.requester));
                self.remember_end(&p.id, Ended::Denied);
                *slot = None;
                drop(slot);
                if !window {
                    let now = Instant::now();
                    let mut refusals = lock(&self.refusals);
                    let r = refusals.entry(key).or_insert(Refusal { denials: 0, until: now, blocked: false });
                    r.denials = r.denials.saturating_add(1);
                    r.until = now + deny_wait(self.limits.deny_backoff, r.denials);
                    r.blocked |= block;
                }
                Ok(json!({"denied": true, "asked_again": !block}))
            }
            _ => Err((-32002, tr("Invalid or expired approval code").to_string())),
        }
    }

    fn call(&self, ctx: Option<&ConnCtx>, method: &str, params: &Value) -> Result<Value, RpcError> {
        let app = |e: String| (-32000, e);
        // on every request: the process that connected is still there and runs the executable it connected with (the
        // window's own connections too, but only another program is refused for it)
        let from_window = self.is_window(requester_of(ctx));
        let exe = match ctx {
            None => None,
            Some(c) => match current_exe(c) {
                Ok(exe) if from_window || exe == c.exe => exe,
                Ok(_) => return Err(program_changed()),
                Err(_) if from_window => None,
                Err(e) => return Err(e),
            },
        };
        match method {
            "capabilities" => Ok(json!({
                "version": env!("CARGO_PKG_VERSION"),
                "encoders": cast_encode::probe(),
                "audio": {"codec": "opus", "sample_rate": 48000, "channels": 2},
                "container": "mp4 (fragmented)",
                "consent": match self.consent { Consent::Ask => "ask", Consent::Allow => "allow" },
                "consent_handler": self.core.handler.lock().map(|h| h.is_some()).unwrap_or(false),
                "ids_from": self.core.ids_from,
                // whether a window's layer can be shown only while the window has the focus (the compositor says which)
                "window_focus": crate::focus::available(),
            })),
            "audio.apps" => {
                // what each program is says what the person is doing: only the window (or a daemon that allows
                // everything) is told
                if !titles_visible(self.consent, self.authenticate(params).is_ok()) {
                    return Err((-32003, tr("Only Kalango Cast's window may list the programs playing sound").to_string()));
                }
                let apps = cast_capture::app_sounds().map_err(|e| app(e.0))?;
                Ok(json!({"apps": apps.into_iter().map(|(a, n)| json!({"binary": a.binary, "name": a.name, "streams": n})).collect::<Vec<_>>()}))
            }
            "sources.list" => {
                let s = self.listed().map_err(app)?;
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
            "preview.start" => self.preview_start(ctx, exe.as_ref(), params),
            "levels.allow" => self.levels_allow(ctx, exe.as_ref(), params),
            "preview.stop" => {
                self.authenticate(params)?;
                self.core.stop_preview();
                Ok(json!({"previewing": false}))
            }
            "preview.status" => {
                // what the preview shows is the person's: only their app (it holds the secret) asks
                self.authenticate(params)?;
                let running = lock(&self.core.previewing);
                let blur = running.as_ref().map(|p| p.run.blur_status()).unwrap_or_default();
                Ok(json!({"previewing": running.is_some(), "background_blur": blur}))
            }
            "scene.picture" => self.refresh_pictures(params),
            // what the person allowed for longer, and its removal (at once): whoever may decide
            "consent.grants" => {
                self.may_decide(ctx)?;
                self.grants.forget_ended(|pid, start| process_start(pid) == Some(start));
                Ok(json!({"grants": self.grants.list().iter().map(grant_json).collect::<Vec<_>>()}))
            }
            "consent.revoke" => {
                self.may_decide(ctx)?;
                let key = params.get("key").and_then(Value::as_str).ok_or((-32602, "key".to_string()))?;
                match self.grants.revoke(key) {
                    Ok(true) => Ok(json!({"revoked": true})),
                    Ok(false) => Err((-32000, tr("There is no such permission (it was removed already)").to_string())),
                    Err(e) => Err((-32000, trf("The permission could not be removed: {why}", &[("why", e)]))),
                }
            }
            "consent.cancel" => self.cancel(params, requester_of(ctx)),
            "record.start" => {
                let t0 = Instant::now();
                // a start its program stopped waiting for (or whose connection closed) is answered at once, and never
                // records: looked at here, again before the slow part, and once more before it is published
                let waiting = Waiting::of(ctx, params)?;
                waiting.check()?;
                let mut o = parse_start(params)?;
                o.dbus_address = self.dbus_address.clone();
                // the live picture goes to the region only the person's app receives
                o.preview = self.core.preview_region();
                let requester = requester_of(ctx);
                // a request_id is text or nothing at all (anything else is refused, never taken for "none")
                let shown_id = match params.get("request_id") {
                    None => None,
                    Some(Value::String(id)) => Some(id.as_str()),
                    Some(_) => return Err((-32602, format!("request_id: {}", tr("expected text")))),
                };
                // a scene recording: every source it may show is there now (a scene switched to later captures a source
                // then: it must be the one approved now), and its windows are named in the approval like a single
                // window is (app and title); the windows' apps are kept to check them again at each switch. A camera,
                // alone or in a scene, is there now too, and named as PipeWire names it. What they capture (the windows'
                // apps, the cameras' nodes) is part of the request: another app's window, another node, is another request
                let found = if o.scene.is_some() {
                    self.sources_now(o.scene.iter().chain(o.collection.iter()).flat_map(|sc| sc.layers.iter().map(|l| &l.source))).map_err(app)?
                } else if matches!(o.source, Source::Camera { .. }) {
                    self.sources_now(std::iter::once(&o.source)).map_err(app)?
                } else {
                    Seen::default()
                };
                // the cameras too: each the very node the person approves (its serial), never another of that name
                let approved = found.approved();
                (o.approved_windows, o.approved_cameras) = (approved.windows, approved.cameras);
                // muted from its first sample (the panic key pressed while it waited): less is captured, never more, so it
                // is the same request to the person
                let (desktop, mic) = match params.get("muted").filter(|v| !v.is_null()) {
                    Some(v) => mutes_param(v)?,
                    None => (None, None),
                };
                o.mutes.set(desktop, mic);
                // a flood, a made-up request_id, a request that may not replace the held one: refused here, cheaply,
                // before the compositor (for one source) or the file system is asked anything (two starts never decide at
                // once; the lock is held only while deciding, never while the compositor, PipeWire or the file system
                // are asked)
                let fp = fingerprint(&o);
                // who asks, for what the person allowed for longer, and what it captures (asked only where consent is)
                // (the window's word that the person made this start by hand in it: true or false, nothing else)
                let by_hand = match params.get("by_hand") {
                    None => false,
                    Some(Value::Bool(b)) => *b,
                    Some(_) => return Err((-32602, format!("by_hand: {}", tr("expected true or false")))),
                };
                // the person approved a preview of exactly this source and it is showing in their app: recording it from
                // their app (which holds the daemon's secret) does not ask again, when it is provably what the person
                // saw and approved: the same source and cursor, a window still the same app's, no sound (the preview
                // had none) and no file replaced. Anything else asks, listing everything: another source or program, a
                // scene (it captures more than the preview showed), a window id the compositor gave another app, the
                // microphone or the computer's sound, an existing recording replaced. (The compositor is asked only when
                // such a preview shows.)
                let previewed = o.scene.is_none()
                    && self.consent == Consent::Ask
                    && self.authenticate(params).is_ok()
                    && silent(&o)
                    && !o.overwrite
                    && lock(&self.core.previewing).is_some()
                    && {
                        let open = match &o.source {
                            Source::Window { .. } => self.screens().map(|s| s.windows).unwrap_or_default(),
                            _ => Vec::new(),
                        };
                        lock(&self.core.previewing).as_ref().is_some_and(|p| p.shows_exactly(&o.source, o.cursor, &open, &o.approved_cameras))
                    };
                let asks = if self.consent == Consent::Ask { self.asks(ctx, from_window, exe.as_ref(), &o, by_hand) } else { Asks::default() };
                let held = if previewed {
                    None
                } else {
                    let _asking = lock(&self.asking);
                    self.prompt_gate(&fp, requester, shown_id, exe.as_ref(), &asks)?
                };
                let (what, mut facts) = match held {
                    // the request held for this program, asked again: it was described when it was asked, and its window
                    // held to the app it had then (the compositor is not asked again)
                    Some(held) => held,
                    None => {
                        // a sound device by name: only one that exists now (never a name PipeWire would take the default
                        // device for)
                        self.resolve_devices(&mut o)?;
                        // an area wholly on its monitor (never recorded as the whole monitor)
                        self.area_on_screen(&o.source)?;
                        // one window: only a window that is open now (never "window N" for one that does not exist yet:
                        // ids are handed out in order, so a program could otherwise ask for the next window the person
                        // opens), its app and title for the person, and its capture held to that app
                        let window = self.single_window(&o)?;
                        let shown = window.as_ref().map(|(_, a, t)| (a.as_str(), t.as_str()));
                        // whether it can be written there at all, and would replace a recording: asked of the file
                        // system with a deadline, before the person is asked
                        let exists = self.path_within(&o.path, o.overwrite, self.is_window(requester))?;
                        let mut facts = facts_of(&o, shown, &found);
                        // checked against the process that connected only with its pidfd; said so otherwise
                        let verified = ctx.is_some_and(|c| c.pidfd.is_some());
                        facts.program = program_of(requester, from_window, exe.as_ref(), verified);
                        facts.window = from_window;
                        facts.scopes = asks.scopes();
                        facts.grant_note = asks.note.clone();
                        facts.windows = window.iter().map(|(id, app, _)| (*id, app.clone())).collect();
                        let what = describe_request(&facts.program, &o, shown, exists, &found);
                        if self.consent == Consent::Ask {
                            fits_the_question(&what)?;
                        }
                        (what, facts)
                    }
                };
                // a recording that failed is over: tell, then make room for a new one (stopped outside the lock).
                // Whether it failed is asked of it with no lock held; it is taken out if it is still the one there
                let running = {
                    let slot = self.core.slot.lock();
                    match &*slot {
                        Slot::Idle => None,
                        Slot::Starting { .. } => return Err(app(tr("A recording is already starting").into())),
                        Slot::Stopping { .. } => {
                            return Err(app(tr("The last recording is still being stopped: try again in a moment").into()));
                        }
                        Slot::Running { id, live, .. } => Some((*id, live.clone())),
                    }
                };
                let failed = match running {
                    None => None,
                    Some((_, live)) if live.status().error.is_none() => return Err(app(tr("A recording is already running").into())),
                    Some((id, _)) => {
                        let mut slot = self.core.slot.lock();
                        match std::mem::take(&mut *slot) {
                            Slot::Running { id: i, rec, live, notified } if i == id => Some((id, rec, live, notified)),
                            // finished meanwhile (its failure ended it): the place is looked at again below
                            other => {
                                *slot = other;
                                None
                            }
                        }
                    }
                };
                if let Some((id, rec, live, notified)) = failed {
                    let st = live.status();
                    if !notified {
                        self.emit(Event::RecordingFailed { path: st.path, error: st.error.unwrap_or_default() });
                    }
                    // finished on a thread of its own: the new recording never waits on the old one's disk
                    self.core.finish_off(id, rec, Tell::Nobody);
                }
                // the consent step decides again, with the lock (what the gate saw may have changed meanwhile)
                // (allowed without asking, by what the person allowed for longer: the answer says so too, to who asked)
                let (used, unasked) = if previewed {
                    (None, None)
                } else {
                    let _asking = lock(&self.asking);
                    let unasked = (self.consent == Consent::Ask).then(|| asks.allowed(&self.grants, shown_id)).flatten();
                    (self.check_consent(fp.clone(), what.clone(), facts.clone(), requester, asker_of(ctx), shown_id, exe.as_ref(), &asks)?, unasked)
                };
                // one window is held to the app of the request approved now (the approval's own, when one was used: the
                // question it answered may not be the one this call saw held), else to the app of the request as asked;
                // never empty: a binding missing (a request held when it was looked at and allowed for longer since) is
                // asked of the compositor now, and the capture checks it again when it starts (it refuses a window
                // that is not that app's any more)
                if let Some(a) = used.as_ref().filter(|a| !a.windows.is_empty()) {
                    facts.windows = a.windows.clone();
                }
                if o.scene.is_none() && matches!(o.source, Source::Window { .. }) {
                    if facts.windows.is_empty() {
                        match self.single_window(&o) {
                            Ok(w) => facts.windows = w.into_iter().map(|(id, app, _)| (id, app)).collect(),
                            Err(e) => {
                                self.restore_approval(fp, what, facts, used);
                                return Err(e);
                            }
                        }
                    }
                    o.approved_windows = facts.windows.clone();
                }
                // the devices it names, as they are now: one gone since the person allowed it is never replaced by the
                // default device (the start fails, and the approval stays for a retry)
                if let Err(e) = self.resolve_devices(&mut o) {
                    self.restore_approval(fp, what, facts, used);
                    return Err(e);
                }
                // nobody waits for it any more (the window gave up while this service was stopped): nothing starts,
                // and the approval is not given back (nobody would use it)
                waiting.check()?;
                // the slow part (the compositor, the encoder, up to 10 s) runs with no lock held
                let (id, cancel) = {
                    let mut slot = self.core.slot.lock();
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
                    *slot = Slot::Starting { id, cancel: cancel.clone(), failed: None, mutes: o.mutes.clone() };
                    // who started it, set with the slot under its lock: never a moment where a recording is there and
                    // its owner is not known
                    *lock(&self.core.started_by) = Some(StartedBy { requester, exe: exe.clone(), window: from_window });
                    (id, cancel)
                };
                // the recording shows its own picture in the region: the preview's capture goes first
                crate::recorder::timing("record.start: checked and approved", t0);
                self.core.stop_preview();
                crate::recorder::timing("record.start: the preview stopped", t0);
                let notify: FailNotify = {
                    let core = self.core.clone();
                    Arc::new(move |e| core.recording_failed(id, e))
                };
                let path = o.path.display().to_string();
                // a scene's source lost on the way is told at once (the recording goes on without it), named as the
                // person approved it
                if o.scene.is_some() {
                    let (core, path, found) = (self.core.clone(), path.clone(), found.clone());
                    o.on_lost = Some(crate::scene::LostNotify(Arc::new(move |l: &crate::scene::LostSource| {
                        core.emit(Event::SourceLost {
                            path: path.clone(),
                            source: l.source.clone(),
                            what: describe_source(&l.source, &found),
                            error: l.error.clone(),
                        });
                    })));
                }
                // a panic in the start (an encoder, a driver) must not leave the state at Starting for good
                let started = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| match &self.starter {
                    Some(start) => start(o, notify),
                    None => default_start(o, notify),
                }))
                .unwrap_or_else(|_| Err(StartError::environment(tr("The start failed unexpectedly"))));
                // what the slot holds of it, taken before the lock (nothing of a recording is called with it held)
                let started = started.map(|rec| {
                    let (live, published) = (rec.live(), rec.published_flag());
                    (rec, live, published)
                });
                let mut slot = self.core.slot.lock();
                crate::recorder::timing("record.start: started", t0);
                let early_failure = match &mut *slot {
                    Slot::Starting { failed, .. } => failed.take(),
                    _ => None,
                };
                let cancelled = cancel.load(Ordering::Acquire);
                // nobody waits for it any more (its deadline passed during the slow part, or its program is gone):
                // undone as a cancelled start, before anything is published
                let abandoned = if cancelled { None } else { waiting.check().err() };
                let out = match started {
                    Ok((rec, live, _)) if cancelled || abandoned.is_some() => {
                        // the place stays taken while it is undone (the daemon's end waits for it)
                        *slot = Slot::Stopping { id };
                        drop(slot);
                        drop(live);
                        let back = BackToIdle { core: &self.core, id };
                        rec.cancel();
                        drop(back);
                        Err(abandoned.unwrap_or_else(|| app(tr("The start was cancelled").into())))
                    }
                    Ok((rec, live, published)) => {
                        published.store(true, Ordering::Release);
                        *slot = Slot::Running { id, rec, live: live.clone(), notified: false };
                        drop(slot);
                        let status = live.status();
                        // a new recording (approved, past every gate): the last one's failure, and the requests that
                        // started nothing, are no longer what the status says
                        *lock(&self.core.last_failed) = None;
                        lock(&self.core.start_errors).clear();
                        self.emit(Event::RecordingStarted { path });
                        if let Some(e) = early_failure {
                            self.core.recording_failed(id, e);
                        }
                        let mut v = serde_json::to_value(status).map_err(|e| app(e.to_string()))?;
                        if let (Some(scope), Some(o)) = (unasked, v.as_object_mut()) {
                            o.insert("allowed_without_asking".into(), json!(scope.word()));
                        }
                        Ok(v)
                    }
                    Err(e) => {
                        *slot = Slot::Idle;
                        drop(slot);
                        // the environment failed (the encoder, the compositor), not the request: the approval stands, so
                        // a retry does not ask the person again
                        if !cancelled && abandoned.is_none() && e.environment {
                            self.restore_approval(fp, what, facts, used);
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
                // which recording, with the lock; the marker taken and saved without it (saving may wait a while for
                // the disk)
                let live = self.running_live(ctx, exe.as_ref())?;
                meant_for(params, &*live)?;
                let (m, save) = live.mark(&label, at_s).map_err(app)?;
                save().map_err(app)?;
                Ok(json!({"at_s": m.at_s, "label": m.label}))
            }
            "record.unmark" => {
                let at_s = params
                    .get("at_s")
                    .and_then(Value::as_f64)
                    .filter(|t| t.is_finite())
                    .ok_or_else(|| (-32602, format!("at_s: {}", tr("expected seconds"))))?;
                let label = params.get("label").and_then(Value::as_str).ok_or_else(|| (-32602, format!("label: {}", tr("expected text"))))?;
                // which recording, with the lock (and only one its program or the window may change); the marker taken
                // back and the list saved without it
                let live = self.running_live(ctx, exe.as_ref())?;
                meant_for(params, &*live)?;
                let (removed, save) = live.unmark(at_s, label).map_err(app)?;
                save().map_err(app)?;
                Ok(json!({"removed": removed}))
            }
            "record.replay" => {
                // which recording, with the lock; the copy taken without it, from memory (never the mux, which a stuck
                // disk may hold: round 35, nor the disk: round 36); the clip is written after it, on a thread of its own
                // its last seconds only (0 or not given: all of it)
                let last_s = match params.get("last_s").filter(|v| !v.is_null()) {
                    None => None,
                    Some(v) => match v.as_u64().filter(|n| *n <= u64::from(crate::recorder::MAX_REPLAY_S)) {
                        Some(n) => (n > 0).then_some(n as u32),
                        None => {
                            let hint = tr("a whole number from 0 to 600 is expected").to_string();
                            return Err((-32602, trf("Invalid value in {where}: {hint}", &[("where", "last_s".to_string()), ("hint", hint)])));
                        }
                    },
                };
                let (config, samples, path) = self.running_live(ctx, exe.as_ref())?.replay_snapshot(last_s).map_err(app)?;
                // written on a thread of its own and listed as being finished, like a recording's file: the answer
                // waits a while for it, never for a disk that does not finish; a clip still being written is said so,
                // and `replay_saved` or `replay_failed` says when it ends
                let id = self.core.next_id.fetch_add(1, Ordering::AcqRel) + 1;
                // its first name, claimed now in memory (none another clip of this service went by): whatever happens
                // to it, it is told of by a name of its own
                let path = {
                    let mut names = lock(&self.core.clip_names);
                    let free = crate::replay::names(&path).find(|p| !names.contains_key(p));
                    let first = free.unwrap_or(path);
                    names.insert(first.clone(), id);
                    first
                };
                let meant = path.display().to_string();
                #[cfg(test)]
                let stuck = self.clip_stuck.clone();
                let core = self.core.clone();
                let write: Finishing = Box::new(move || {
                    #[cfg(test)]
                    while stuck.as_ref().is_some_and(|s| s.load(Ordering::SeqCst)) {
                        std::thread::sleep(Duration::from_millis(5));
                    }
                    // its name made here, off the lock: its first, or the next one free on disk that no other clip of
                    // this service went by (never over a file, never two clips at one name)
                    let claim = |p: &Path| {
                        let mine = *lock(&core.clip_names).entry(p.to_path_buf()).or_insert(id) == id;
                        if mine {
                            core.renamed(id, p.display().to_string());
                        }
                        mine
                    };
                    crate::replay::write_clip(&path, &config, &samples, claim)
                        .map(|(summary, at)| (summary, Status { path: at.display().to_string(), ..Status::default() }))
                        .map_err(|e| format!("{}: {e}", tr("The clip could not be saved")))
                });
                let done = self.core.finish_with(id, meant.clone(), Tell::Clip, write);
                match done.wait(STOP_ANSWER_WAIT) {
                    // (the clip's id: it names it in the events and the status whatever name it ends up with; its path
                    // is only where it is, or is to be, as of now)
                    Some(Ok((summary, at))) => {
                        Ok(json!({"id": id, "path": at.path, "duration_s": summary.duration_ns as f64 / 1e9, "bytes": summary.bytes}))
                    }
                    // (its id with the reason: the `replay_failed` of it is known as this answer's)
                    Some(Err(e)) => Err(app(format!("{e}{CLIP_MARK}{id}"))),
                    // still being written: where it goes (made by now, or the name it is to have)
                    None => Ok(json!({"id": id, "path": self.core.finishing_path(id).unwrap_or(meant), "finishing": true})),
                }
            }
            "live.start" => {
                // sending the screen off this computer is the person's decision: only the app the person uses (or, under
                // Allow, any client of theirs)
                self.may_go_live(ctx)?;
                let dests = destinations(params)?;
                // the quality governor (the live's own encoder), when asked: {"kbps": top rate or 0, "keep": "sharpness" | "smoothness"}
                let governor: Option<crate::governor::GovernorAsk> = match params.get("governor") {
                    None | Some(Value::Null) | Some(Value::Bool(false)) => None,
                    Some(Value::Bool(true)) => Some(crate::governor::GovernorAsk::default()),
                    Some(v) => {
                        let g: crate::governor::GovernorAsk = param("governor", v)?;
                        if g.kbps != 0 && !(crate::governor::MIN_KBPS..=51_000).contains(&g.kbps) {
                            return Err((-32602, "governor.kbps: 300 to 51000".to_string()));
                        }
                        Some(g)
                    }
                };
                let by_app = self.is_the_persons_app(ctx);
                // which recording, with the daemon's lock; its live started without it (the live's turn held: a watcher
                // ending right now is off before, or sees this live)
                let live = self.running_now()?;
                let _turn = lock(&self.core.live_turn);
                live.live_start(dests, governor).map_err(app)?;
                *lock(&self.core.live_seen) = Some(Instant::now());
                *lock(&self.core.live_ended) = None;
                self.core.live_by_app.store(by_app, Ordering::Release);
                self.core.watch_live();
                Ok(json!({"live": live.live_status()}))
            }
            "live.test" => {
                // the test publishes a synthetic picture (never the screen) to the person's destinations: the app the
                // person uses (any connection of its very process: the test runs for seconds, never on the connection
                // consent questions come by), or any client under Allow
                if self.consent != Consent::Allow && !self.is_the_persons_app(ctx) {
                    return Err((NOT_HANDLER, tr("Only Kalango Cast, open, can test the bandwidth to the destinations").into()));
                }
                let dests = destinations(params)?;
                let seconds = match params.get("seconds") {
                    None | Some(Value::Null) => crate::bandwidth::DEFAULT_SECONDS,
                    Some(v) => v.as_f64().filter(|s| (2.0..=30.0).contains(s)).ok_or_else(|| (-32602, "seconds: 2 to 30".to_string()))?,
                };
                // a live on the air would share the connection with the test: neither would be right
                if self.running_now().is_ok_and(|l| l.live_status().iter().any(|d| d.state != "stopped")) {
                    return Err(app(tr("End the live first: the test would share its connection").into()));
                }
                let stop = Arc::new(AtomicBool::new(false));
                {
                    let mut busy = lock(&self.core.bandwidth);
                    if busy.is_some() {
                        return Err(app(tr("A bandwidth test is already running").into()));
                    }
                    if self.core.shutting_down.load(Ordering::Acquire) {
                        return Err(app(tr("The service is shutting down").into()));
                    }
                    *busy = Some(stop.clone());
                }
                let report = crate::bandwidth::run(&dests, crate::bandwidth::Options { seconds, ..Default::default() }, &stop);
                *lock(&self.core.bandwidth) = None;
                Ok(serde_json::to_value(report).unwrap_or(Value::Null))
            }
            "live.stop" => {
                let live = self.running_now()?;
                let _turn = lock(&self.core.live_turn);
                Ok(json!({"live": live.live_stop().map_err(app)?}))
            }
            "live.caption" => {
                // words on the person's live: only the app that holds the daemon's secret (its Captions page) puts them
                // there, never another program
                self.authenticate(params)?;
                let text = params.get("text").and_then(Value::as_str).ok_or((-32602, "text".to_string()))?;
                if text.chars().count() > MAX_LIVE_CAPTION {
                    return Err((-32602, trf("A caption has at most {n} characters", &[("n", MAX_LIVE_CAPTION.to_string())])));
                }
                let top = params.get("top").and_then(Value::as_bool).unwrap_or(false);
                // when it was said: always (a caption of nobody knows when never goes out)
                let spoken: Spoken = param("spoken", params.get("spoken").unwrap_or(&Value::Null))?;
                let live = self.running_now()?;
                live.live_caption(text, top, spoken).map_err(app)?;
                Ok(json!({"sent": true}))
            }
            "live.status" => {
                // the app the person uses asks every second while it shows a live: that it asks is that it is alive
                // (another program asking says nothing of whether the person still sees the live)
                if self.is_the_persons_app(ctx) {
                    *lock(&self.core.live_seen) = Some(Instant::now());
                }
                let ended = lock(&self.core.live_ended).clone();
                match self.running_now() {
                    Ok(live) => Ok(json!({"live": live.live_status(), "ended": ended, "governor": live.live_governor()})),
                    Err(_) => Ok(json!({"live": [], "ended": ended, "governor": null})),
                }
            }
            "scene.switch" => {
                // what is captured changes (within what the person approved): like resuming, only the registered
                // handler (the app the person uses) decides it
                self.may_switch(ctx)?;
                let index = params.get("index").and_then(Value::as_u64).ok_or_else(|| (-32602, "index".to_string()))? as usize;
                let transition: crate::scene::Transition = match params.get("transition").filter(|v| !v.is_null()) {
                    Some(t) => param("transition", t)?,
                    None => crate::scene::Transition::Cut,
                };
                // which recording, with the lock; the switch asked without it
                self.running_now()?.switch_scene(index, transition).map_err(app)?;
                Ok(json!({"scene": index}))
            }
            "scene.relink" => {
                // what is captured changes (within what the person approved, held to the same identity): only the
                // registered handler (the app the person uses) asks it
                self.may_switch(ctx)?;
                // which recording, with the lock; the sources captured again without it
                Ok(json!({"relinked": self.running_now()?.relink().map_err(app)?}))
            }
            "audio.mute" => {
                // silence in place of the computer's sound and/or the microphone (the panic key), or the sound back:
                // only the registered handler (unmuting captures again)
                self.may_mute(ctx)?;
                let (desktop, mic) = mutes_param(params)?;
                if desktop.is_none() && mic.is_none() {
                    return Err((-32602, "desktop, mic".to_string()));
                }
                // which recording (one still starting too: muted from its first sample), with the lock; asked without it
                let starting = match &*self.core.slot.lock() {
                    Slot::Starting { mutes, .. } => Some(mutes.clone()),
                    _ => None,
                };
                let (d, m) = match starting {
                    Some(mutes) => mutes.set(desktop, mic),
                    None => self.running_now()?.set_muted(desktop, mic),
                };
                Ok(json!({"muted_desktop": d, "muted_mic": m}))
            }
            // what is covered of the screens (the windows the person marked as private, or everything at once): only the
            // registered handler (uncovering captures again; and the windows' names are the person's)
            "privacy.set" | "privacy.now" | "privacy.status" => {
                self.only_the_handler(ctx, tr("Only Kalango Cast, open, can hide or show what is captured of the screen (the person decides)"))?;
                let covers = crate::privacy::Covers::here();
                let on = params["on"].as_bool();
                match (method, on) {
                    ("privacy.set", Some(on)) => covers.set(on, marked_param(params)?).map_err(app)?,
                    ("privacy.now", Some(on)) => covers.set_now(on),
                    ("privacy.status", _) => {}
                    _ => return Err((-32602, "on".to_string())),
                }
                Ok(covers.status())
            }
            "record.pause" | "record.resume" => {
                // the same rule both ways, the one of the recording's start: who may control it (the program the
                // person approved it for, which paused it, or the app), never another program. Resuming only captures
                // again what the person approved; a pause nobody may undo would leave a recording stuck without the app
                // (a service run by itself), and anybody who may pause may resume
                self.running_live(ctx, exe.as_ref())?.set_paused(method == "record.pause").map_err(app)?;
                Ok(json!({"paused": method == "record.pause"}))
            }
            "record.status" => {
                // the newest error for this reader: the last recording's failure (until a recording starts), or its own
                // last request that started nothing when that is newer; never another program's request
                let last_error = self.core.newest_error(requester_of(ctx));
                // what is being finished on disk (and, of a recording that failed, why), whatever runs now
                let finishing = self.core.finishing_json();
                let failing = lock(&self.core.finishing).iter().rev().find_map(|f| f.error.clone());
                // which recording, with the lock; its status asked without it
                let said = {
                    let slot = self.core.slot.lock();
                    match &*slot {
                        Slot::Idle => Err(match (failing, last_error) {
                            (Some(e), _) => json!({"recording": false, "error": e}),
                            (None, Some(e)) => json!({"recording": false, "last_error": e}),
                            (None, None) => json!({"recording": false}),
                        }),
                        Slot::Starting { .. } => Err(json!({"recording": false, "starting": true})),
                        Slot::Stopping { .. } => Err(json!({"recording": false, "stopping": true})),
                        Slot::Running { live, .. } => Ok(live.clone()),
                    }
                };
                let running = said.is_ok();
                let mut v = match said {
                    Ok(live) => serde_json::to_value(live.status()).map_err(|e| app(e.to_string()))?,
                    Err(v) => v,
                };
                if let (Some(f), Some(o)) = (finishing, v.as_object_mut()) {
                    o.insert("finishing".into(), f);
                }
                // how the last clips ended (the service's word)
                let clips: Vec<Value> = lock(&self.core.clips_ended).iter().cloned().collect();
                if let (false, Some(o)) = (clips.is_empty(), v.as_object_mut()) {
                    o.insert("clips".into(), Value::Array(clips));
                }
                // what the last recording stopped here covered, while none runs (a running one says its own)
                if let (false, Some(last), Some(o)) = (running, lock(&self.core.last_recording).clone(), v.as_object_mut()) {
                    o.insert("last".into(), last);
                }
                Ok(v)
            }
            "record.stop" => {
                let window = self.is_caller_window(ctx);
                let (id, rec, live, notified) = {
                    let mut slot = self.core.slot.lock();
                    self.may_control(&slot, window, ctx, exe.as_ref())?;
                    match std::mem::take(&mut *slot) {
                        Slot::Idle => {
                            drop(slot);
                            // a recording that failed and is being finished: the stop waits for it (a while) and says
                            // its final word (where what it recorded was kept), or why it failed while it still is
                            let failing = lock(&self.core.finishing).iter().rev().find_map(|f| f.error.clone().map(|e| (e, f.done.clone())));
                            if let Some((error, done)) = failing {
                                return Err(app(match done.wait(STOP_ANSWER_WAIT) {
                                    Some(Err(word)) => word,
                                    _ => error,
                                }));
                            }
                            return Err(app(tr("No recording is running").into()));
                        }
                        s @ Slot::Stopping { .. } => {
                            // already being stopped (by another call): this one waits for it too
                            *slot = s;
                            drop(slot.wait_while(&self.core.changed, FINISH_WAIT, |s| matches!(s, Slot::Stopping { .. })));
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
                        Slot::Running { id, rec, live, notified } => {
                            *slot = Slot::Stopping { id };
                            (id, rec, live, notified)
                        }
                    }
                };
                // the capture halts with no lock held (its threads and the compositor, never the disk); the place stays
                // taken meanwhile, and is given back as the file goes to be finished on a thread of its own: no call
                // waits on the disk (round 34: a stuck disk held this answer, and every start on any disk, for good)
                let back = BackToIdle { core: &self.core, id };
                let before = live.status();
                // what it covered: its last stretch until now (or until the pause it was in) and its media time then
                *lock(&self.core.last_recording) = Some(json!({
                    "path": before.path.clone(),
                    "origin_ns": before.origin_ns,
                    "since_ns": before.stretch_since_ns,
                    "until_ns": before.paused_since_ns.unwrap_or_else(cast_core::clock::monotonic_ns),
                    "media_s": before.duration_s,
                    // what was said to a muted microphone stays out of the captions after the stop too
                    "mic_muted_since_ns": before.mic_muted_since_ns,
                    "mic_back_ns": before.mic_back_ns,
                }));
                let status = Status { recording: false, ..before };
                drop(live);
                (rec.halt_handle())();
                let done = self.core.finish_off(id, rec, Tell::Stopped { notified });
                drop(back);
                // the answer: what the file holds once finished, or that it is being finished on disk (the events say
                // when it really ends)
                let (summary, status) = match done.wait(STOP_ANSWER_WAIT) {
                    Some(Ok(x)) => x,
                    Some(Err(e)) => return Err(app(e)),
                    None => return Ok(json!({"path": status.path, "finishing": true, "status": status})),
                };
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
        // every accepted connection says who sent each piece of its data, from its first byte
        pass_credentials(&listener);
        for conn in listener.incoming() {
            let Ok(mut conn) = conn else { continue };
            if !peer_allowed(peer_uid(&conn), me) {
                // another user (or unknown): closed without a word
                continue;
            }
            // (inherited from the listening socket; set again in case a kernel did not)
            pass_credentials(&conn);
            let (peer, pidfd) = match peer_identity(&conn) {
                Some((p, fd)) => (Some(p), fd),
                None => (None, None),
            };
            let pid = peer.as_ref().map_or(0, |p| p.pid);
            let window = self.is_window(peer.as_ref().and_then(|p| p.start.map(|s| (p.pid, s))));
            let refused = {
                let mut places = lock(&self.places);
                // places are kept for the window only where there is one (a daemon the app started)
                let r = admit(window, self.handler_secret.is_some(), &places, pid, &self.limits);
                if r.is_none() {
                    places.take(window, pid);
                }
                r
            };
            if let Some(why) = refused {
                let mut line = error(&Value::Null, -32000, why).to_string();
                line.push('\n');
                let _ = conn.write_all(line.as_bytes());
                continue;
            }
            let d = self.clone();
            let spawned = std::thread::Builder::new().name("cast-rpc".into()).spawn(move || {
                // the connection's end is counted whatever happens in it (a panic must not leak the slot)
                let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| d.client(conn, peer, pidfd)));
                lock(&d.places).give_back(window, pid);
            });
            if spawned.is_err() {
                lock(&self.places).give_back(window, pid);
            }
        }
    }

    fn client(&self, conn: UnixStream, peer: Option<Peer>, pidfd: Option<std::os::fd::OwnedFd>) {
        // a peer that sends and never reads: a reply that cannot be written in `write_wait` drops the connection
        // (the socket's own deadline, shared by both its descriptors; the window's handler connection sets a shorter one)
        let _ = conn.set_write_timeout(Some(self.limits.write_wait));
        let Ok(clone) = conn.try_clone() else { return };
        let out: SharedOut = Arc::new(Mutex::new(clone));
        // who is at the other end (`peer_process`, when it connected): the process (pid and start) a person's approval is for
        let ctx = ConnCtx {
            id: self.next_conn.fetch_add(1, Ordering::Relaxed),
            uid: peer.as_ref().map(|p| p.uid),
            pid: peer.as_ref().map(|p| p.pid),
            start: peer.as_ref().and_then(|p| p.start),
            exe: peer.and_then(|p| p.exe),
            pidfd: pidfd.map(Arc::new),
            out: out.clone(),
        };
        // a panic while serving ends this connection only, and it stops being the handler
        let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| self.serve_connection(conn, &ctx)));
        self.connection_closed(ctx.id);
    }

    fn serve_connection(&self, conn: UnixStream, ctx: &ConnCtx) {
        // each request must come whole within `idle` of the last one (or of connecting): a connection that sends nothing,
        // or a byte now and then without ever ending the line, is closed (somebody holding places). The window's
        // registered connection waits for the daemon's own messages, so it has no such deadline.
        let mut deadline = Instant::now() + self.limits.idle;
        let mut pending: Vec<u8> = Vec::new();
        let mut chunk = [0u8; 4096];
        loop {
            // every whole line that came is served
            while let Some(end) = pending.iter().position(|b| *b == b'\n') {
                let line: Vec<u8> = pending.drain(..=end).collect();
                if line.len() - 1 > self.limits.line {
                    let _ = send_line(&ctx.out, &error(&Value::Null, -32600, tr("Request too long")));
                    return;
                }
                if !self.serve_line(ctx, &line) {
                    return;
                }
                deadline = Instant::now() + self.limits.idle;
            }
            // a longer line is refused without being buffered past the limit (one read more at most)
            if pending.len() > self.limits.line {
                let _ = send_line(&ctx.out, &error(&Value::Null, -32600, tr("Request too long")));
                return;
            }
            let handler = lock(&self.core.handler).as_ref().is_some_and(|h| h.conn == ctx.id);
            let wait = if handler { None } else { Some(deadline.saturating_duration_since(Instant::now())) };
            if wait.is_some_and(|w| w.is_zero()) {
                return;
            }
            let _ = conn.set_read_timeout(wait);
            match read_with_sender(&conn, &mut chunk) {
                // a piece not known to come from the process that connected (another one it shared the socket with,
                // none said, or descriptors attached): its requests would be told as that one's. Refused, and closed
                Ok((n, got)) if (n > 0 || got.descriptors) && !from_the_peer(&got, ctx.pid) => {
                    let why = tr("A request came from another process than the one that connected: the connection is closed");
                    let _ = send_line(&ctx.out, &error(&Value::Null, -32000, why.to_string()));
                    return;
                }
                Ok((0, _)) => {
                    // a line cut by the end of the stream is served as it is
                    if !pending.is_empty() && pending.len() <= self.limits.line {
                        let line = std::mem::take(&mut pending);
                        self.serve_line(ctx, &line);
                    }
                    return;
                }
                Ok((n, _)) => pending.extend_from_slice(&chunk[..n]),
                // the deadline is checked again above (the registered connection simply waits again)
                Err(e) if matches!(e.kind(), std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut | std::io::ErrorKind::Interrupted) => {}
                Err(_) => return,
            }
        }
    }

    /// Serves one request line; whether the connection can still be written to.
    fn serve_line(&self, ctx: &ConnCtx, line: &[u8]) -> bool {
        let line = String::from_utf8_lossy(line);
        if line.trim().is_empty() {
            return true;
        }
        // counted until its answer is written: the daemon's end waits for it (a stop's answer reaches its caller)
        let _answering = Answering::new(&self.core.answering);
        // the live picture: its region's descriptor goes with the answer, over this connection only
        if let Some((reply, fd)) = self.preview_open(&line) {
            return match fd {
                Some(fd) => send_with_fd(&lock(&ctx.out), &format!("{reply}\n"), fd.as_fd()).is_ok(),
                None => send_line(&ctx.out, &reply),
            };
        }
        match self.handle_from(Some(ctx), &line) {
            Some(reply) => {
                #[cfg(test)]
                std::thread::sleep(self.answer_delay);
                send_line(&ctx.out, &reply)
            }
            None => true,
        }
    }

    /// A `preview.open` request: its answer and the region's descriptor, for the person's app only (its secret), or for
    /// any program of the person when consent is not asked. None for any other request.
    fn preview_open(&self, line: &str) -> Option<(Value, Option<OwnedFd>)> {
        let v: Value = serde_json::from_str(line).ok()?;
        if v.get("method").and_then(Value::as_str) != Some("preview.open") {
            return None;
        }
        let id = v.get("id").cloned().unwrap_or(Value::Null);
        let params = v.get("params").cloned().unwrap_or(Value::Null);
        if self.consent != Consent::Allow && self.authenticate(&params).is_err() {
            return Some((error(&id, NOT_HANDLER, tr("Only the app the person uses sees the live picture").to_string()), None));
        }
        let Some(region) = self.core.preview_region() else {
            return Some((error(&id, -32000, tr("The live picture could not be shared").to_string()), None));
        };
        match region.fd().try_clone_to_owned() {
            Ok(fd) => Some((json!({"jsonrpc": "2.0", "id": id, "result": {"size": cast_core::preview::SIZE}}), Some(fd))),
            Err(e) => Some((error(&id, -32000, e.to_string()), None)),
        }
    }

    /// Stops a running recording (the daemon is exiting). A start in progress is cancelled and waited for (up to
    /// [`SHUTDOWN_WAIT`]), so the file it opened is closed, or removed when empty, before the process goes.
    pub fn shutdown(&self) {
        self.core.stop_preview();
        // a bandwidth test under way ends at once (its connections are closed by its own threads)
        if let Some(stop) = lock(&self.core.bandwidth).as_ref() {
            stop.store(true, Ordering::Release);
        }
        let rec = {
            let mut slot = self.core.slot.lock();
            self.core.shutting_down.store(true, Ordering::Release);
            match std::mem::take(&mut *slot) {
                s @ Slot::Starting { .. } => {
                    if let Slot::Starting { cancel, .. } = &s {
                        cancel.store(true, Ordering::Release);
                    }
                    *slot = s;
                    drop(slot.wait_while(&self.core.changed, SHUTDOWN_WAIT, |s| matches!(s, Slot::Starting { .. } | Slot::Stopping { .. })));
                    None
                }
                s @ Slot::Stopping { .. } => {
                    // a recording being stopped: its capture halts, then its file is being finished (waited for below)
                    *slot = s;
                    drop(slot.wait_while(&self.core.changed, SHUTDOWN_WAIT, |s| matches!(s, Slot::Starting { .. } | Slot::Stopping { .. })));
                    None
                }
                Slot::Running { id, rec, live, notified } => Some((id, rec, live, notified)),
                Slot::Idle => None,
            }
        };
        if let Some((id, rec, live, notified)) = rec {
            drop(live);
            (rec.halt_handle())();
            self.core.finish_off(id, rec, Tell::Stopped { notified });
        }
        // what is being finished on disk is waited for, a while (its end, or its hidden copy, would be lost otherwise);
        // one a stuck disk holds stays for the recovery
        #[cfg(test)]
        let wait = self.shutdown_wait.unwrap_or(SHUTDOWN_WAIT);
        #[cfg(not(test))]
        let wait = SHUTDOWN_WAIT;
        self.core.wait_finished(wait);
        // the answers of the calls under way go out before the process does (a stop's caller hears how it ended)
        let end = Instant::now() + ANSWERS_WAIT;
        while self.core.answering.load(Ordering::Acquire) > 0 && Instant::now() < end {
            std::thread::sleep(Duration::from_millis(5));
        }
    }
}

/// A mark (or unmark) that names the recording it is meant for is refused when that recording is over: a chapter of one
/// recording never lands in the next one.
fn meant_for(params: &Value, rec: &dyn Live) -> Result<(), (i64, String)> {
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

/// Writes `line` with descriptor `fd` (SCM_RIGHTS) on `stream`: the descriptor reaches only the process at the other
/// end of this connection.
pub fn send_with_fd(stream: &UnixStream, line: &str, fd: BorrowedFd<'_>) -> std::io::Result<()> {
    use std::os::fd::AsRawFd;
    let raw = fd.as_raw_fd();
    let mut iov = libc::iovec { iov_base: line.as_ptr() as *mut libc::c_void, iov_len: line.len() };
    // SAFETY: CMSG_SPACE only computes a size
    let space = unsafe { libc::CMSG_SPACE(std::mem::size_of::<libc::c_int>() as u32) } as usize;
    let mut control = vec![0u8; space];
    // SAFETY: a zeroed msghdr pointing at the local iovec and control buffer, filled with one SCM_RIGHTS message for one
    // descriptor (CMSG_FIRSTHDR is non-null: the buffer is CMSG_SPACE bytes); sendmsg reads them and the line
    let sent = unsafe {
        let mut msg: libc::msghdr = std::mem::zeroed();
        msg.msg_iov = &mut iov;
        msg.msg_iovlen = 1;
        msg.msg_control = control.as_mut_ptr().cast();
        msg.msg_controllen = space as _;
        let c = libc::CMSG_FIRSTHDR(&msg);
        (*c).cmsg_level = libc::SOL_SOCKET;
        (*c).cmsg_type = libc::SCM_RIGHTS;
        (*c).cmsg_len = libc::CMSG_LEN(std::mem::size_of::<libc::c_int>() as u32) as _;
        std::ptr::write_unaligned(libc::CMSG_DATA(c).cast::<libc::c_int>(), raw);
        libc::sendmsg(stream.as_raw_fd(), &msg, libc::MSG_NOSIGNAL)
    };
    if sent < 0 {
        return Err(std::io::Error::last_os_error());
    }
    if (sent as usize) < line.len() {
        // the rest of the line (the descriptor went with the first part)
        use std::io::Write as _;
        (&*stream).write_all(&line.as_bytes()[sent as usize..])?;
    }
    Ok(())
}

/// How long `shutdown` waits for a cancelled start to end.
pub const SHUTDOWN_WAIT: Duration = FINISH_WAIT;

/// A one-shot client: sends one request, returns the reply.
pub fn request(socket: &Path, method: &str, params: Value) -> std::io::Result<Value> {
    let mut s = UnixStream::connect(socket)?;
    write_line(&mut s, &json!({"jsonrpc": "2.0", "id": 1, "method": method, "params": params}))?;
    let mut line = String::new();
    BufReader::new(s).read_line(&mut line)?;
    // the service ended with the question unanswered (it was killed, or crashed): said so, never a JSON parser's words
    // in English (F7: "EOF while parsing a value at line 1 column 0")
    if line.trim().is_empty() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::UnexpectedEof,
            tr("kalango-castd closed the connection without answering: it stopped (its log may say why)"),
        ));
    }
    serde_json::from_str(&line).map_err(std::io::Error::other)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The meters' question reads as good Portuguese for every set of sounds, and names those sounds only (a sound's
    /// name put into another sentence came out as "níveis de som de o microfone").
    #[test]
    fn the_meters_question_is_good_portuguese_for_every_set_of_sounds() {
        let pt = cast_core::i18n::catalog(Some("pt_BR"));
        for (mic, computer) in [(true, true), (true, false), (false, true)] {
            let said = pt.get(levels_question(mic, computer)).unwrap_or_else(|| panic!("{mic} {computer}: no pt_BR"));
            for wrong in [" de o ", " de a ", " de os ", " de as ", " em o ", " em a "] {
                assert!(!said.contains(wrong), "{said}");
            }
            assert_eq!(said.contains("microfone"), mic, "{said}");
            assert_eq!(said.contains("som do computador"), computer, "{said}");
        }
    }
    use std::sync::atomic::AtomicUsize;

    /// Ends the test thread's watch when the test ends (its thread's locals are dropped then).
    struct Watch(Arc<AtomicBool>);

    impl Drop for Watch {
        fn drop(&mut self) {
            self.0.store(true, Ordering::Release);
        }
    }

    thread_local! {
        static WATCH: std::cell::RefCell<Option<Watch>> = const { std::cell::RefCell::new(None) };
    }

    /// How long one test may take, even on a loaded machine.
    const TEST_BUDGET: Duration = Duration::from_secs(120);

    /// A test that hangs fails the run instead of blocking it: past [`TEST_BUDGET`] the test binary says which test and
    /// aborts. Armed by the helpers every test of this module uses (once per test thread).
    fn watch() {
        WATCH.with(|w| {
            if w.borrow().is_some() {
                return;
            }
            let done = Arc::new(AtomicBool::new(false));
            let (d2, name) = (done.clone(), std::thread::current().name().unwrap_or("?").to_string());
            std::thread::spawn(move || {
                let end = Instant::now() + TEST_BUDGET;
                while !d2.load(Ordering::Acquire) {
                    if Instant::now() >= end {
                        eprintln!("{name}: still running after {} s: the tests are stopped (a hang fails)", TEST_BUDGET.as_secs());
                        std::process::abort();
                    }
                    std::thread::sleep(Duration::from_millis(100));
                }
            });
            *w.borrow_mut() = Some(Watch(done));
        });
    }

    fn scratch(name: &str) -> PathBuf {
        watch();
        let dir = cast_core::testing::path(&format!("kalango-cast-rpc-{name}"));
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
    /// consent error) and a log of the events its trusted channel (the terminal) receives. It has no handler secret:
    /// consent goes through the terminal, as with a daemon started by hand (see [`spawned_daemon`] for the app's).
    /// [`daemon`], with the app's secret for its own calls (previews, pictures, the live picture's region): its
    /// questions still go to the terminal (the log), as estudio's tests read them.
    fn app_daemon(consent: Consent) -> (Daemon, Arc<Mutex<Vec<Event>>>) {
        let (d, log) = daemon(consent);
        (d.with_app_secret(SECRET.into()), log)
    }

    fn daemon(consent: Consent) -> (Daemon, Arc<Mutex<Vec<Event>>>) {
        watch();
        let log = Arc::new(Mutex::new(Vec::new()));
        let l2 = log.clone();
        // (made-up folders: the file system is asked only whether a file is there, as before the folder was checked)
        let d = Daemon::with_bus(Some("unix:path=/nonexistent/kalango-cast-test-bus".into()))
            .with_consent(consent)
            .with_limits(Limits { prompt_gap: Duration::ZERO, read_time: Duration::ZERO, deny_backoff: Duration::ZERO, ..Limits::default() })
            .with_file_exists(Arc::new(|p: &Path| std::fs::symlink_metadata(p).is_ok()))
            .with_devices(lab_devices(Arc::default()))
            .with_hook(Box::new(move |e| l2.lock().unwrap().push(e.clone())));
        (d, log)
    }

    /// A computer's sound named by a virtual device (a mix, a loopback) is said to possibly carry a microphone, in the
    /// fixed line and the description; a real output is not.
    #[test]
    fn a_virtual_output_is_said_to_maybe_carry_a_microphone() {
        let dir = scratch("virtual-sink");
        let (d, log) = daemon(Consent::Ask);
        let line = |log: &Mutex<Vec<Event>>| match log.lock().unwrap().last() {
            Some(Event::ConsentRequested { facts, what, .. }) => (facts.desktop_audio.clone(), what.clone()),
            other => panic!("{other:?}"),
        };
        let mut p = start_params(&dir.join("a.mp4"));
        p["mic"] = json!(false);
        p["desktop_audio"] = json!("lab-mix");
        assert_eq!(call_from(&d, &conn(1, my_uid()).0, "record.start", p.clone())["error"]["code"], CONSENT_REQUIRED);
        let (row, what) = line(&log);
        let note = trf("{device} — virtual: it may carry a microphone", &[("device", trf("ON — device {name}", &[("name", quote("lab-mix"))]))]);
        assert_eq!(row, note);
        assert!(what.contains(&note), "{what}");
        p["desktop_audio"] = json!("lab-sink");
        assert_eq!(call_from(&d, &conn(2, my_uid()).0, "record.start", p)["error"]["code"], CONSENT_REQUIRED);
        assert_eq!(line(&log).0, trf("ON — device {name}", &[("name", quote("lab-sink"))]));
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The sound devices of these tests (never the machine's PipeWire): a sink "lab-sink" (serial 41), a source "lab-mic"
    /// (serial 42), and a source a program named "desligado" (serial 43); `gone` takes names out.
    fn lab_devices(gone: Arc<Mutex<Vec<String>>>) -> DeviceList {
        Arc::new(move || {
            let d = |name: &str, serial: &str, sink: bool| cast_capture::AudioDevice {
                name: name.into(),
                description: name.into(),
                serial: serial.into(),
                sink,
                virtual_device: name.contains("mix"),
            };
            let all = vec![d("lab-sink", "41", true), d("lab-mic", "42", false), d("desligado", "43", false), d("lab-mix", "44", true)];
            let gone = gone.lock().unwrap();
            Ok(all.into_iter().filter(|x| !gone.contains(&x.name)).collect())
        })
    }

    fn token_of(log: &Mutex<Vec<Event>>) -> String {
        match log.lock().unwrap().last() {
            Some(Event::ConsentRequested { token, .. }) => token.clone(),
            other => panic!("no consent request: {other:?}"),
        }
    }

    /// A recording that is not real: counts what is done to it. Its live side is a copy sharing its state.
    #[derive(Default, Clone)]
    struct Fake {
        /// Every call into it looks at this folder first (a real recording's disk: never with the daemon's lock held).
        touches: Option<PathBuf>,
        /// Only its end (stop, cancel) does, as a real one's: the rest is memory, and the compositor.
        quiet: bool,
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
        published: Arc<AtomicBool>,
        /// While set, its stop does not end (its disk does not finish anything).
        stuck: Option<Arc<AtomicBool>>,
        /// How long saving a marker takes (its disk), and what it says when it fails.
        mark_takes: Duration,
        mark_fails: Option<String>,
        /// Its replay buffer's copy, and where its clip goes.
        replay: Option<(cast_mux::Config, Vec<crate::replay::Sample>, PathBuf)>,
        /// The destinations of the lives started (name, url; the key is kept apart to check it never shows).
        lives: Arc<Mutex<Vec<(String, String, String)>>>,
        /// The lives ended, and the chapters undone.
        live_stops: Arc<AtomicUsize>,
        live_on: Arc<AtomicBool>,
        unmarks: Arc<Mutex<Vec<(f64, String)>>>,
        /// The scenes switched to, and how.
        switches: Arc<Mutex<Vec<(usize, crate::scene::Transition)>>>,
        /// The pictures shown anew.
        pictures: Arc<Mutex<Vec<PathBuf>>>,
        /// What is muted.
        mutes: crate::recorder::MuteSwitch,
        /// The live captions sent (text, at the top, when they were said).
        captions: Arc<Mutex<Vec<(String, bool, Spoken)>>>,
    }

    impl Fake {
        fn touch(&self) {
            if let Some(dir) = &self.touches {
                let _ = std::fs::metadata(dir);
            }
        }
        fn touch_unless_quiet(&self) {
            if !self.quiet {
                self.touch();
            }
        }
    }

    impl Running for Fake {
        fn live(&self) -> Arc<dyn Live> {
            self.touch_unless_quiet();
            Arc::new(self.clone())
        }
        fn published_flag(&self) -> Arc<AtomicBool> {
            self.touch_unless_quiet();
            self.published.clone()
        }
        fn halt_handle(&self) -> Box<dyn FnOnce() + Send> {
            self.touch_unless_quiet();
            let (halted, takes) = (self.halted.clone(), self.halt_takes);
            Box::new(move || {
                std::thread::sleep(takes);
                halted.fetch_add(1, Ordering::SeqCst);
            })
        }
        fn cancel(self: Box<Self>) {
            self.touch();
            std::thread::sleep(self.stop_takes);
            self.cancels.fetch_add(1, Ordering::SeqCst);
        }
        fn stop(self: Box<Self>) -> Result<(cast_mux::Summary, Status), String> {
            self.touch();
            std::thread::sleep(self.stop_takes);
            while self.stuck.as_ref().is_some_and(|s| s.load(Ordering::SeqCst)) {
                std::thread::sleep(Duration::from_millis(5));
            }
            self.stopped.fetch_add(1, Ordering::SeqCst);
            assert!(!self.stop_panics, "the stop panicked");
            if let Some(e) = &self.stop_error {
                return Err(e.clone());
            }
            Ok((cast_mux::Summary { duration_ns: 2_500_000_000, ..Default::default() }, Status { path: self.path.clone(), ..Status::default() }))
        }
    }

    impl Live for Fake {
        fn relink(&self) -> Result<Vec<crate::scene::Relinked>, String> {
            Ok(vec![crate::scene::Relinked { source: Source::Monitor { connector: "DP-1".into() }, back: true, error: None, needs_approval: false }])
        }
        fn switch_scene(&self, index: usize, transition: crate::scene::Transition) -> Result<(), String> {
            if index > 2 {
                return Err("no such scene".into());
            }
            self.switches.lock().unwrap().push((index, transition));
            Ok(())
        }
        fn refresh_picture(&self, path: &Path) -> Result<usize, String> {
            self.pictures.lock().unwrap().push(path.to_path_buf());
            Ok(1)
        }
        fn set_muted(&self, desktop: Option<bool>, mic: Option<bool>) -> (bool, bool) {
            self.mutes.set(desktop, mic)
        }
        fn status(&self) -> Status {
            self.touch_unless_quiet();
            let (muted_desktop, muted_mic) = self.mutes.now();
            let error = self.error.lock().unwrap().clone();
            Status {
                recording: true,
                path: self.path.clone(),
                error,
                muted_desktop,
                muted_mic,
                mic_muted_since_ns: self.mutes.mic_muted_since().unwrap_or(0),
                mic_back_ns: self.mutes.mic_back(),
                ..Status::default()
            }
        }
        fn set_paused(&self, paused: bool) -> Result<(), String> {
            self.touch_unless_quiet();
            let was = self.paused.swap(paused, Ordering::SeqCst);
            if was == paused {
                return Err(if paused { "already paused" } else { "not paused" }.into());
            }
            Ok(())
        }
        fn live_start(&self, dests: Vec<crate::live::Destination>, _governor: Option<crate::governor::GovernorAsk>) -> Result<(), String> {
            self.touch_unless_quiet();
            self.live_on.store(true, Ordering::SeqCst);
            self.lives.lock().unwrap().extend(dests.into_iter().map(|d| (d.name, d.url, d.key)));
            Ok(())
        }
        fn live_caption(&self, text: &str, top: bool, spoken: Spoken) -> Result<(), String> {
            if !self.live_on.load(Ordering::SeqCst) {
                return Err(tr("The live is not on").into());
            }
            self.captions.lock().unwrap().push((text.to_string(), top, spoken));
            Ok(())
        }
        fn live_stop(&self) -> Result<Vec<crate::live::DestStatus>, String> {
            self.touch_unless_quiet();
            self.live_stops.fetch_add(1, Ordering::SeqCst);
            self.live_on.store(false, Ordering::SeqCst);
            Ok(Vec::new())
        }
        fn live_status(&self) -> Vec<crate::live::DestStatus> {
            self.touch_unless_quiet();
            if !self.live_on.load(Ordering::SeqCst) {
                return Vec::new();
            }
            vec![crate::live::DestStatus { name: "YouTube".into(), state: "live", ..Default::default() }]
        }
        fn unmark(&self, at_s: f64, label: &str) -> Result<(bool, Saving), String> {
            self.touch_unless_quiet();
            self.unmarks.lock().unwrap().push((at_s, label.to_string()));
            Ok((true, Box::new(|| Ok(()))))
        }
        fn mark(&self, label: &str, at_s: Option<f64>) -> Result<(cast_core::markers::Marker, Saving), String> {
            self.touch_unless_quiet();
            if let Some(t) = at_s {
                self.marks.lock().unwrap().push(format!("{label}@{t}"));
                return Ok((cast_core::markers::Marker { at_s: t, label: label.to_string() }, Box::new(|| Ok(()))));
            }
            let mut m = self.marks.lock().unwrap();
            m.push(label.to_string());
            let (takes, fails) = (self.mark_takes, self.mark_fails.clone());
            let save: Saving = Box::new(move || {
                std::thread::sleep(takes);
                fails.map_or(Ok(()), Err)
            });
            Ok((cast_core::markers::Marker { at_s: m.len() as f64, label: label.to_string() }, save))
        }
        fn replay_snapshot(&self, _last_s: Option<u32>) -> Result<(cast_mux::Config, Vec<crate::replay::Sample>, PathBuf), String> {
            self.touch_unless_quiet();
            self.replay.clone().ok_or_else(|| tr("This recording has no replay buffer").into())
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

    /// Pausing and resuming follow the same rule, the one of the recording's start: the program the person approved it
    /// for (which paused it) and the window may do both; another program neither (a pause it could make and nobody
    /// undo would stop someone's recording in silence).
    #[test]
    fn pause_and_resume_follow_the_rule_of_the_start() {
        let paused = Arc::new(AtomicBool::new(false));
        let d = Daemon::default().with_consent(Consent::Ask).with_handler_secret(SECRET.into());
        let rec = Box::new(Fake { path: "/home/me/Videos/h.mp4".into(), paused: paused.clone(), ..Fake::default() }) as Box<dyn Running>;
        *d.core.slot.lock() = Slot::Running { id: 1, live: rec.live(), rec, notified: false };
        let me = my_uid();
        let (ui, _ui_in) = conn(1, me);
        let (other, _other_in) = conn(2, me);
        let (intruder, _intruder_in) = conn(3, me);
        assert_eq!(call_from(&d, &ui, "consent.handler.register", json!({"secret": SECRET}))["result"]["registered"], true);
        // `other` started it
        *lock(&d.core.started_by) = Some(StartedBy { requester: requester_of(Some(&other)), exe: None, window: false });
        assert_eq!(call_from(&d, &intruder, "record.pause", json!({}))["error"]["code"], NOT_YOURS, "another program may not pause");
        assert!(!paused.load(Ordering::SeqCst));
        assert_eq!(call_from(&d, &other, "record.pause", json!({}))["result"]["paused"], true, "its program may pause");
        assert_eq!(call_from(&d, &intruder, "record.resume", json!({}))["error"]["code"], NOT_YOURS, "nor resume");
        assert!(paused.load(Ordering::SeqCst), "still paused");
        assert_eq!(call_from(&d, &other, "record.resume", json!({}))["result"]["paused"], false, "and what paused it may resume");
        assert!(!paused.load(Ordering::SeqCst));
        assert_eq!(call_from(&d, &other, "record.pause", json!({}))["result"]["paused"], true);
        assert_eq!(call_from(&d, &ui, "record.resume", json!({}))["result"]["paused"], false, "the window may too");
        assert!(!paused.load(Ordering::SeqCst));
    }

    /// Nothing waits on the handler with the daemon's lock held (round 36: whether a caller is the window was asked
    /// under it, and the handler's lock is held while an event is pushed to a handler that does not read): with a push
    /// blocked on a full handler connection, a mark by the recording's program waits for it alone, and a status asked
    /// meanwhile answers at once.
    #[test]
    fn no_call_waits_behind_a_handler_that_does_not_read() {
        use std::io::Write as _;
        let d = Arc::new(Daemon::default().with_consent(Consent::Ask).with_handler_secret(SECRET.into()));
        let rec = Box::new(Fake { path: "/home/me/Videos/h.mp4".into(), ..Fake::default() }) as Box<dyn Running>;
        *d.core.slot.lock() = Slot::Running { id: 1, live: rec.live(), rec, notified: false };
        let me = my_uid();
        let (ui, _ui_in) = conn(1, me);
        let (other, _other_in) = conn(2, me);
        assert_eq!(call_from(&d, &ui, "consent.handler.register", json!({"secret": SECRET}))["result"]["registered"], true);
        *d.core.started_by.lock().unwrap() = Some(StartedBy { requester: requester_of(Some(&other)), exe: None, window: false });
        // the handler's connection full: nothing it is sent goes until it reads (never)
        {
            let out = ui.out.lock().unwrap();
            out.set_nonblocking(true).unwrap();
            let chunk = [b'x'; 4096];
            while (&*out).write(&chunk).is_ok() {}
            out.set_nonblocking(false).unwrap();
            out.set_write_timeout(Some(Duration::from_millis(1500))).unwrap();
        }
        let d1 = d.clone();
        let pushing = std::thread::spawn(move || d1.emit(Event::RecordingStarted { path: "/home/me/Videos/h.mp4".into() }));
        std::thread::sleep(Duration::from_millis(150));
        let d2 = d.clone();
        let marking = std::thread::spawn(move || call_from(&d2, &other, "record.mark", json!({"label": "x"})));
        std::thread::sleep(Duration::from_millis(150));
        let t0 = Instant::now();
        let st = call(&d, "record.status", json!({}));
        assert!(t0.elapsed() < Duration::from_millis(400), "the status waited {:?} behind the handler: {st}", t0.elapsed());
        assert!(marking.join().unwrap().get("result").is_some());
        assert!(!pushing.join().unwrap(), "the push to a handler that does not read fails");
    }

    /// Without the app (a service run by itself), a recording paused by the program the person approved it for is
    /// never stuck: that program resumes it; another program can do neither.
    #[test]
    fn without_the_app_the_program_that_paused_resumes() {
        let paused = Arc::new(AtomicBool::new(false));
        let d = Daemon::default().with_consent(Consent::Ask);
        let rec = Box::new(Fake { path: "/home/me/Videos/n.mp4".into(), paused: paused.clone(), ..Fake::default() }) as Box<dyn Running>;
        *d.core.slot.lock() = Slot::Running { id: 1, live: rec.live(), rec, notified: false };
        let (starter, _in) = conn(7, my_uid());
        let (intruder, _in2) = conn(8, my_uid());
        *lock(&d.core.started_by) = Some(StartedBy { requester: requester_of(Some(&starter)), exe: None, window: false });
        assert_eq!(call_from(&d, &starter, "record.pause", json!({}))["result"]["paused"], true);
        assert_eq!(call_from(&d, &intruder, "record.resume", json!({}))["error"]["code"], NOT_YOURS);
        assert!(paused.load(Ordering::SeqCst), "still paused");
        assert_eq!(call_from(&d, &starter, "record.resume", json!({}))["result"]["paused"], false, "not stuck without the app");
        assert!(!paused.load(Ordering::SeqCst));
    }

    /// Words go on the person's live only from the app that holds the daemon's secret, only while a live is on, and
    /// as they were said (a long one is refused, never cut).
    #[test]
    fn only_the_app_puts_captions_on_the_live() {
        let d = Daemon::default().with_handler_secret(SECRET.into());
        let caption = |p: Value| call(&d, "live.caption", p);
        let then = json!({"from_ns": 5, "to_ns": 9});
        assert_eq!(caption(json!({"text": "Olá", "spoken": then, "secret": SECRET}))["error"]["message"], tr("No recording is running"));
        let fake = Fake::default();
        let (captions, live_on) = (fake.captions.clone(), fake.live_on.clone());
        let rec = Box::new(fake) as Box<dyn Running>;
        *d.core.slot.lock() = Slot::Running { id: 1, live: rec.live(), rec, notified: false };
        assert_eq!(caption(json!({"text": "Olá"}))["error"]["code"], NOT_HANDLER, "without the secret");
        assert_eq!(caption(json!({"text": "Olá", "secret": "outro"}))["error"]["code"], NOT_HANDLER);
        assert_eq!(caption(json!({"text": "Olá", "spoken": then, "secret": SECRET}))["error"]["message"], tr("The live is not on"));
        live_on.store(true, Ordering::SeqCst);
        assert_eq!(caption(json!({"text": "Olá", "secret": SECRET}))["error"]["code"], -32602, "said nobody knows when");
        assert_eq!(caption(json!({"text": "Que porra é essa?", "spoken": then, "secret": SECRET}))["result"]["sent"], true);
        assert_eq!(caption(json!({"text": "No topo", "top": true, "spoken": then, "secret": SECRET}))["result"]["sent"], true);
        assert_eq!(caption(json!({"text": "x".repeat(601), "spoken": then, "secret": SECRET}))["error"]["code"], -32602);
        assert_eq!(caption(json!({"spoken": then, "secret": SECRET}))["error"]["code"], -32602);
        let at = Spoken { from_ns: 5, to_ns: 9 };
        assert_eq!(*captions.lock().unwrap(), vec![("Que porra é essa?".to_string(), false, at), ("No topo".to_string(), true, at)]);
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
        *d.core.slot.lock() = Slot::Running { id: 1, live: rec.live(), rec, notified: false };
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

    /// The bandwidth test publishes to the person's destinations: only the app the person uses asks it (any client under
    /// Allow), never while a live is on the air (they would share the connection), its parameters checked; a
    /// destination nobody listens at says so in the report. The governor's ask is checked as `live.start` takes it.
    #[test]
    fn only_the_persons_app_tests_the_bandwidth_and_never_during_a_live() {
        let d = Daemon::default().with_consent(Consent::Ask).with_handler_secret(SECRET.into());
        let (ui, _ui_in) = conn(1, my_uid());
        let (other, _other_in) = conn(2, my_uid());
        let nobody = json!({"destinations": [{"name": "Ninguém", "url": "rtmp://127.0.0.1:1/live", "key": "k-123"}], "seconds": 2});
        assert_eq!(call_from(&d, &ui, "consent.handler.register", json!({"secret": SECRET}))["result"]["registered"], true);
        assert_eq!(call_from(&d, &other, "live.test", nobody.clone())["error"]["code"], NOT_HANDLER, "another program may not");
        assert_eq!(call(&d, "live.test", nobody.clone())["error"]["code"], NOT_HANDLER, "nor without a connection");
        for bad in [json!({}), json!({"destinations": []}), json!({"destinations": nobody["destinations"], "seconds": 600})] {
            assert_eq!(call_from(&d, &ui, "live.test", bad.clone())["error"]["code"], -32602, "{bad}");
        }
        let r = call_from(&d, &ui, "live.test", nobody.clone());
        let one = &r["result"]["destinations"][0];
        assert_eq!(one["name"], "Ninguém");
        assert!(one["error"].is_string() && one["kbps"] == 0, "{r}");
        assert!(!r.to_string().contains("k-123"), "the key never comes back: {r}");
        // a live on the air: no test
        let rec = Box::new(Fake { path: "/home/me/Videos/b.mp4".into(), ..Fake::default() }) as Box<dyn Running>;
        *d.core.slot.lock() = Slot::Running { id: 1, live: rec.live(), rec, notified: false };
        let dest = json!({"destinations": nobody["destinations"], "governor": {"kbps": 4500, "keep": "smoothness"}});
        assert!(call_from(&d, &ui, "live.start", dest)["result"].is_object());
        let busy = call_from(&d, &ui, "live.test", nobody.clone());
        assert_eq!(busy["error"]["message"], tr("End the live first: the test would share its connection"), "{busy}");
        for bad in [json!({"kbps": 10}), json!({"keep": "sideways"}), json!("yes")] {
            let r = call_from(&d, &ui, "live.start", json!({"destinations": nobody["destinations"], "governor": bad}));
            assert_eq!(r["error"]["code"], -32602, "{r}");
        }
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
        watch();
        d.handle(&json!({"jsonrpc": "2.0", "id": 1, "method": method, "params": params}).to_string()).unwrap()
    }

    /// A preview that is not real: how many times it was stopped, and (a scene preview) the scenes shown in its place.
    struct FakePreview {
        stops: Arc<AtomicUsize>,
        /// Where it says what it shows, and whether it shows a scene (with the cursor or not).
        shown: Arc<Mutex<Vec<String>>>,
        scene: Option<bool>,
        /// The camera nodes it was approved with.
        cameras: Vec<(String, u64)>,
        /// A scene's formats.
        formats: cast_core::FormatSet,
    }

    impl Previewing for FakePreview {
        fn stop(&self) {
            self.stops.fetch_add(1, Ordering::SeqCst);
        }

        fn show(&self, scene: &Scene) -> Result<(), String> {
            let Some(cursor) = self.scene else { return Err("no scene".into()) };
            self.shown.lock().unwrap().push(format!("in place: {}", scene_preview_key(scene, self.formats, cursor, &self.cameras)));
            Ok(())
        }
    }

    /// Previews that are not real: a source's says its key; a scene's says its key and the windows it was given.
    fn fake_previewer(shown: Arc<Mutex<Vec<String>>>, stops: Arc<AtomicUsize>) -> Previewer {
        Arc::new(move |of, cursor, _, _| {
            let (scene, cameras, formats) = match of {
                PreviewOf::Source(source, approved) => {
                    shown.lock().unwrap().push(preview_key(source, cursor, &approved.cameras));
                    (None, approved.cameras.clone(), 0)
                }
                PreviewOf::Scene(scene, formats, approved) => {
                    let key = scene_preview_key(scene, formats, cursor, &approved.cameras);
                    shown.lock().unwrap().push(format!("{key} windows={:?}", approved.windows));
                    (Some(cursor), approved.cameras.clone(), formats)
                }
            };
            Ok(Box::new(FakePreview { stops: stops.clone(), shown: shown.clone(), scene, cameras, formats }) as Box<dyn Previewing>)
        })
    }

    /// What is on offer: monitors DP-1 and HDMI-1, the text editor's window 7 and the test camera.
    fn offered() -> SourceList {
        let mon = |c: &str| cast_capture::Monitor {
            connector: c.into(),
            name: c.into(),
            width: 1920,
            height: 1080,
            refresh_hz: 60.0,
            x: 0,
            y: 0,
            scale: 1.0,
        };
        let monitors = vec![mon("DP-1"), mon("HDMI-1")];
        let windows = vec![cast_capture::screencast::Window { id: 7, title: "notes".into(), app_id: "org.gnome.TextEditor".into() }];
        let cameras = vec![cast_capture::Camera {
            node: "kalango-test-cam".into(),
            name: "Câmera de teste".into(),
            width: 640,
            height: 480,
            program: true,
            serial: 721,
        }];
        Arc::new(move || Ok(cast_capture::Sources { monitors: monitors.clone(), windows: windows.clone(), cameras: cameras.clone() }))
    }

    fn scene_of(layers: &[(Value, u32)]) -> Value {
        let layers: Vec<Value> =
            layers.iter().map(|(src, x)| json!({"source": src, "place": {"x": x, "y": 0, "width": 640, "height": 720}})).collect();
        json!({"width": 1280, "height": 720, "layers": layers})
    }

    fn key_of(scene: &Value, cursor: bool) -> String {
        scene_preview_key(&serde_json::from_value(scene.clone()).unwrap(), cast_core::Format::Landscape.bit(), cursor, &[])
    }

    fn consent_asks(log: &Mutex<Vec<Event>>) -> usize {
        log.lock().unwrap().iter().filter(|e| matches!(e, Event::ConsentRequested { .. })).count()
    }

    /// An area too small to show anything, or not on its monitor, is refused with a reason before anybody is asked:
    /// alone, as a scene's layer, in a scene switched to later, in a preview. It is never recorded or shown as the
    /// whole monitor (the capture draws nothing of an area off the frame: see the GPU tests of `layer_src`/`blit`).
    #[test]
    fn a_tiny_or_off_screen_area_is_refused_before_anything_is_asked() {
        let area = |x: u32, y: u32, w: u32, h: u32| json!({"kind": "area", "connector": "DP-1", "x": x, "y": y, "width": w, "height": h});
        let path = "/home/me/Videos/a.mp4";
        // the request alone: too small (or empty), or past any screen
        for tiny in [area(0, 0, 1, 1), area(0, 0, 0, 0), area(10, 10, 15, 300), area(u32::MAX, 0, 16, 16)] {
            for p in [
                json!({"source": tiny, "path": path}),
                json!({"scene": scene_of(&[(tiny.clone(), 0)]), "path": path}),
                json!({"scene": scene_of(&[(area(0, 0, 640, 360), 0)]), "collection": [scene_of(&[(tiny.clone(), 0)])], "path": path}),
            ] {
                let e = parse_start(&p).unwrap_err();
                assert_eq!(e.0, -32602, "{p}: {e:?}");
            }
        }
        let want = trf(
            "An area of the screen is at least {n}×{n} pixels (this one is {w}×{h})",
            &[("n", "16".into()), ("w", "1".into()), ("h", "1".into())],
        );
        assert_eq!(parse_start(&json!({"source": area(0, 0, 1, 1), "path": path})).unwrap_err().1, want);
        // with the monitor known (1920 × 1080): an area not wholly on it is refused, nobody asked, nothing shown
        let (shown, stops) = (Arc::new(Mutex::new(Vec::new())), Arc::new(AtomicUsize::new(0)));
        let (d, log) = app_daemon(Consent::Ask);
        let d = d.with_sources(offered()).with_previewer(fake_previewer(shown.clone(), stops));
        for off in [area(5000, 0, 640, 360), area(1900, 0, 640, 360), area(0, 1000, 640, 360)] {
            let reqs = [
                ("record.start", json!({"source": off, "path": path, "secret": SECRET})),
                ("record.start", json!({"scene": scene_of(&[(off.clone(), 0)]), "path": path, "secret": SECRET})),
                ("preview.start", json!({"source": off, "secret": SECRET})),
                ("preview.start", json!({"scene": scene_of(&[(off.clone(), 0)]), "secret": SECRET})),
            ];
            for (method, p) in reqs {
                let r = call(&d, method, p.clone());
                let msg = r["error"]["message"].as_str().unwrap_or_default().to_string();
                let want = trf(
                    "The area {w}×{h} at {x},{y} is not on the monitor {name} ({mw}×{mh})",
                    &[
                        ("w", off["width"].to_string()),
                        ("h", off["height"].to_string()),
                        ("x", off["x"].to_string()),
                        ("y", off["y"].to_string()),
                        ("name", quote_short("DP-1")),
                        ("mw", "1920".into()),
                        ("mh", "1080".into()),
                    ],
                );
                assert_eq!(msg, want, "{method} {p}: {r}");
            }
        }
        assert_eq!(consent_asks(&log), 0, "nobody was asked");
        assert!(shown.lock().unwrap().is_empty(), "nothing shown");
        // an area wholly on the monitor is asked about as before
        let r = call(&d, "record.start", json!({"source": area(1280, 720, 640, 360), "path": path, "secret": SECRET}));
        assert_eq!(r["error"]["code"], CONSENT_REQUIRED, "{r}");
    }

    #[test]
    fn a_scene_preview_is_only_for_the_app_checked_and_approved() {
        let (shown, stops) = (Arc::new(Mutex::new(Vec::new())), Arc::new(AtomicUsize::new(0)));
        let (d, log) = app_daemon(Consent::Ask);
        let d = d.with_sources(offered()).with_previewer(fake_previewer(shown.clone(), stops.clone()));
        let (dp1, win) = (json!({"kind": "monitor", "connector": "DP-1"}), json!({"kind": "window", "id": 7}));
        let scene = scene_of(&[(dp1.clone(), 0), (win.clone(), 640)]);
        // another program (without the daemon's secret) is refused before anything is asked or shown
        assert_eq!(call(&d, "preview.start", json!({"scene": scene}))["error"]["code"], NOT_HANDLER);
        assert_eq!(call(&d, "preview.start", json!({"scene": scene, "secret": "x"}))["error"]["code"], NOT_HANDLER);
        // a scene the compositor cannot draw, or whose sources are not all there now: refused, nobody asked
        let mut odd = scene.clone();
        odd["width"] = json!(1281);
        let mut turned = scene.clone();
        turned["layers"][0]["rotation"] = json!(400);
        for bad in [
            odd,
            turned,
            scene_of(&[(json!({"kind": "monitor", "connector": "a\u{202e}b"}), 0)]),
            json!({"width": 1280, "height": 720, "layers": "x"}),
        ] {
            let r = call(&d, "preview.start", json!({"scene": bad, "secret": SECRET}));
            assert_eq!(r["error"]["code"], -32602, "{r}");
        }
        let r = call(&d, "preview.start", json!({"scene": scene_of(&[(json!({"kind": "monitor", "connector": "DP-9"}), 0)]), "secret": SECRET}));
        assert_eq!(r["error"]["message"], trf("Monitor {name} of the scenes is not connected", &[("name", quote_short("DP-9"))]), "{r}");
        let r =
            call(&d, "preview.start", json!({"scene": scene_of(&[(dp1.clone(), 0), (json!({"kind": "window", "id": 99}), 640)]), "secret": SECRET}));
        assert_eq!(r["error"]["message"], trf("Window {id} of the scenes is not open", &[("id", "99".into())]), "{r}");
        assert_eq!(consent_asks(&log), 0, "nobody was asked");
        // the app: the person is asked, told every source (the window by its app and title)
        let r = call(&d, "preview.start", json!({"scene": scene, "secret": SECRET}));
        assert_eq!(r["error"]["code"], CONSENT_REQUIRED, "{r}");
        match log.lock().unwrap().last() {
            Some(Event::ConsentRequested { what, .. }) => {
                for part in ["1280×720", "DP-1", "org.gnome.TextEditor", "notes"] {
                    assert!(what.contains(part), "{part} in {what}");
                }
                assert!(
                    !what.contains("does not ask again") && !what.contains("não pergunta de novo"),
                    "a scene preview lets no recording skip the question: {what}"
                );
            }
            other => panic!("no consent request: {other:?}"),
        }
        assert!(shown.lock().unwrap().is_empty(), "nothing shown before the approval");
        assert!(approve(&d, &token_of(&log)).get("result").is_some());
        assert_eq!(call(&d, "preview.start", json!({"scene": scene, "secret": SECRET}))["result"]["previewing"], true);
        // composed from the scene, its window held to the app it is now
        assert_eq!(*shown.lock().unwrap(), vec![format!("{} windows=[(7, \"org.gnome.TextEditor\")]", key_of(&scene, true))]);
        // the same again changes nothing
        assert_eq!(call(&d, "preview.start", json!({"scene": scene, "secret": SECRET}))["result"]["previewing"], true);
        assert_eq!(shown.lock().unwrap().len(), 1);
        // a recording of its first source is still asked about: a scene preview's approval is not a source's
        let rec = json!({"source": dp1, "path": "/home/me/Videos/p.mp4", "cursor": true, "secret": SECRET});
        assert_eq!(call(&d, "record.start", rec)["error"]["code"], CONSENT_REQUIRED);
        assert_eq!(stops.load(Ordering::SeqCst), 0);
        // only the app stops it; while a recording runs, none starts
        assert_eq!(call(&d, "preview.stop", json!({}))["error"]["code"], NOT_HANDLER);
        assert_eq!(call(&d, "preview.stop", json!({"secret": SECRET}))["result"]["previewing"], false);
        assert_eq!(stops.load(Ordering::SeqCst), 1);
        *d.core.slot.lock() = {
            let rec: Box<dyn Running> = Box::new(Fake::default());
            Slot::Running { id: 1, live: rec.live(), rec, notified: false }
        };
        let r = call(&d, "preview.start", json!({"scene": scene, "secret": SECRET}));
        assert_eq!(r["result"]["recording"], true, "{r}");
        assert_eq!(shown.lock().unwrap().len(), 1);
    }

    /// A preview that is not real: the pictures it showed anew, and a background blur it says it runs.
    struct PicturePreview {
        refreshed: Arc<Mutex<Vec<PathBuf>>>,
    }

    impl Previewing for PicturePreview {
        fn stop(&self) {}

        fn refresh_picture(&self, path: &Path) -> Result<usize, String> {
            self.refreshed.lock().unwrap().push(path.to_path_buf());
            Ok(1)
        }

        fn blur_status(&self) -> Vec<crate::scene::BlurStatus> {
            let stats = crate::blur::SegmentationStats { masks: 40, mask_ms: 18.4, last_mask_ms: 17.0, masks_per_s: 10.0 };
            vec![crate::scene::BlurStatus { source: Source::Monitor { connector: "DP-1".into() }, stats }]
        }
    }

    /// The app's captions drawn again: only the app (its secret) has a picture shown anew, in the recording and the
    /// preview that show it, asking nobody; a request of no picture, too many, or a relative path is refused. The
    /// preview's background blur is told to the app alone.
    #[test]
    fn a_picture_shown_is_shown_anew_for_the_app_only() {
        let dir = scratch("captions");
        let caption = dir.join("legenda.kci");
        std::fs::write(&caption, cast_core::picture::encode(1, 1, &[0, 0, 0, 0])).unwrap();
        std::fs::set_permissions(&caption, std::fs::Permissions::from_mode(0o600)).unwrap();
        let refreshed = Arc::new(Mutex::new(Vec::new()));
        let r2 = refreshed.clone();
        let (d, log) = app_daemon(Consent::Ask);
        let d = d
            .with_sources(offered())
            .with_previewer(Arc::new(move |_, _, _, _| Ok(Box::new(PicturePreview { refreshed: r2.clone() }) as Box<dyn Previewing>)));
        let paths = json!([caption]);
        for who in [json!({"paths": paths}), json!({"paths": paths, "secret": "x"})] {
            assert_eq!(call(&d, "scene.picture", who)["error"]["code"], NOT_HANDLER);
        }
        assert_eq!(call(&d, "preview.status", json!({}))["error"]["code"], NOT_HANDLER);
        assert_eq!(call(&d, "scene.picture", json!({"paths": paths, "secret": SECRET}))["result"]["updated"], 0, "nothing shows it yet");
        let many: Vec<String> = (0..17).map(|i| format!("/p/{i}.kci")).collect();
        for bad in [json!([]), json!(["legenda.kci"]), json!("x"), json!(many)] {
            let r = call(&d, "scene.picture", json!({"paths": bad, "secret": SECRET}));
            assert_eq!(r["error"]["code"], -32602, "{r}");
        }
        // a scene of pictures alone is previewed without asking anybody; the caption shown anew there
        let scene = json!({"width": 1280, "height": 720, "layers": [{"source": {"kind": "image", "path": caption}, "place": {"x": 0, "y": 600, "width": 1280, "height": 120}}]});
        assert_eq!(call(&d, "preview.start", json!({"scene": scene, "secret": SECRET}))["result"]["previewing"], true);
        assert_eq!(consent_asks(&log), 0);
        assert_eq!(call(&d, "scene.picture", json!({"paths": paths, "secret": SECRET}))["result"]["updated"], 1);
        assert_eq!(*refreshed.lock().unwrap(), vec![caption.clone()]);
        let st = call(&d, "preview.status", json!({"secret": SECRET}));
        assert_eq!(st["result"]["previewing"], true);
        assert_eq!(st["result"]["background_blur"][0]["mask_ms"], 18.4, "{st}");
        assert_eq!(st["result"]["background_blur"][0]["source"]["connector"], "DP-1");
        // a recording running shows it too
        let rec = Fake::default();
        let pictures = rec.pictures.clone();
        *d.core.slot.lock() = {
            let rec: Box<dyn Running> = Box::new(rec);
            Slot::Running { id: 1, live: rec.live(), rec, notified: false }
        };
        assert_eq!(call(&d, "scene.picture", json!({"paths": paths, "secret": SECRET}))["result"]["updated"], 2);
        assert_eq!(*pictures.lock().unwrap(), vec![caption.clone()]);
        assert_eq!(consent_asks(&log), 0, "nobody was asked");
        call(&d, "preview.stop", json!({"secret": SECRET}));
        let st = call(&d, "preview.status", json!({"secret": SECRET}));
        assert_eq!((st["result"]["previewing"].clone(), st["result"]["background_blur"].clone()), (json!(false), json!([])));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_different_scene_replaces_the_one_showing() {
        let (shown, stops) = (Arc::new(Mutex::new(Vec::new())), Arc::new(AtomicUsize::new(0)));
        let (d, log) = app_daemon(Consent::Ask);
        let d = d.with_sources(offered()).with_previewer(fake_previewer(shown.clone(), stops.clone()));
        let (dp1, hdmi) = (json!({"kind": "monitor", "connector": "DP-1"}), json!({"kind": "monitor", "connector": "HDMI-1"}));
        let start = |scene: &Value, cursor: bool| call(&d, "preview.start", json!({"scene": scene, "cursor": cursor, "secret": SECRET}));
        let last = || shown.lock().unwrap().last().cloned().unwrap_or_default();
        let a = scene_of(&[(dp1.clone(), 0), (hdmi.clone(), 640)]);
        assert_eq!(start(&a, true)["error"]["code"], CONSENT_REQUIRED);
        assert!(approve(&d, &token_of(&log)).get("result").is_some());
        assert_eq!(start(&a, true)["result"]["previewing"], true);
        assert_eq!(consent_asks(&log), 1);
        // the editor moves a layer and turns it: the same sources, shown in its place at once, nobody asked again
        let mut b = a.clone();
        b["layers"][1]["place"]["x"] = json!(320);
        b["layers"][1]["rotation"] = json!(10);
        assert_ne!(key_of(&a, true), key_of(&b, true), "the whole scene is in the key");
        assert_eq!(start(&b, true)["result"]["previewing"], true);
        assert_eq!(last(), format!("in place: {}", key_of(&b, true)));
        // fewer of those sources: in place too
        let c = scene_of(&[(dp1.clone(), 0)]);
        assert_eq!(start(&c, true)["result"]["previewing"], true);
        assert_eq!(last(), format!("in place: {}", key_of(&c, true)));
        assert_eq!((consent_asks(&log), stops.load(Ordering::SeqCst)), (1, 0), "nothing asked, nothing stopped");
        // what shows now captures DP-1 only: a scene that adds HDMI-1 back is a new capture, asked about
        assert_eq!(start(&a, true)["error"]["code"], CONSENT_REQUIRED);
        assert!(approve(&d, &token_of(&log)).get("result").is_some());
        assert_eq!(start(&a, true)["result"]["previewing"], true);
        assert!(last().starts_with(&key_of(&a, true)), "started anew: {}", last());
        assert_eq!(stops.load(Ordering::SeqCst), 1, "the one showing stopped first");
        // another cursor is another capture: asked
        assert_eq!(start(&a, false)["error"]["code"], CONSENT_REQUIRED);
        // another size cannot be shown in place: started anew, unasked (it captures nothing new)
        let asked = consent_asks(&log);
        let mut big = a.clone();
        big["width"] = json!(1920);
        big["height"] = json!(1080);
        assert_eq!(start(&big, true)["result"]["previewing"], true);
        assert!(last().starts_with(&key_of(&big, true)), "{}", last());
        assert_eq!((consent_asks(&log), stops.load(Ordering::SeqCst)), (asked, 2));
        // a source's preview the person approved, then a scene of only that source: no question, the scene replaces it
        assert_eq!(call(&d, "preview.stop", json!({"secret": SECRET}))["result"]["previewing"], false);
        let src = json!({"source": dp1, "secret": SECRET});
        assert_eq!(call(&d, "preview.start", src.clone())["error"]["code"], CONSENT_REQUIRED);
        assert!(approve(&d, &token_of(&log)).get("result").is_some());
        assert_eq!(call(&d, "preview.start", src)["result"]["previewing"], true);
        let asked = consent_asks(&log);
        assert_eq!(start(&c, true)["result"]["previewing"], true);
        assert!(last().starts_with(&key_of(&c, true)), "{}", last());
        assert_eq!(consent_asks(&log), asked);
        // and the daemon's end stops it
        let before = stops.load(Ordering::SeqCst);
        d.shutdown();
        assert_eq!(stops.load(Ordering::SeqCst), before + 1);
    }

    #[test]
    fn a_scene_is_checked_and_every_source_is_in_the_approval() {
        let layer = |c: &str, x: u32| json!({"source": {"kind": "monitor", "connector": c}, "place": {"x": x, "y": 0, "width": 640, "height": 720}});
        let ok =
            json!({"path": "/home/me/Videos/s.mp4", "scene": {"width": 1280, "height": 720, "layers": [layer("DP-1", 0), layer("HDMI-1", 640)]}});
        let o = parse_start(&ok).unwrap();
        let sc = o.scene.as_ref().expect("the scene");
        assert_eq!(sc.layers.len(), 2);
        assert_eq!(o.source, Source::Monitor { connector: "DP-1".into() }, "the first layer stands for the scene");
        let what = describe_with(&o, None, std::fs::symlink_metadata(&o.path).is_ok(), &Seen::default());
        assert!(what.contains("DP-1") && what.contains("HDMI-1"), "every source is approved: {what}");
        assert!(what.contains("1280×720"), "{what}");
        assert_ne!(
            fingerprint(&o),
            fingerprint(&parse_start(&json!({"path": "/home/me/Videos/s.mp4", "source": {"kind": "monitor", "connector": "DP-1"}})).unwrap()),
            "a scene is a different request than its first source"
        );
        for bad in [
            json!({"path": "/home/me/Videos/s.mp4", "scene": {"width": 1281, "height": 720, "layers": [layer("DP-1", 0)]}}),
            json!({"path": "/home/me/Videos/s.mp4", "scene": {"width": 1280, "height": 720, "layers": []}}),
            json!({"path": "/home/me/Videos/s.mp4", "scene": {"width": 1280, "height": 720, "layers": [layer("a\u{202e}b", 0)]}}),
            json!({"path": "/home/me/Videos/s.mp4", "scene": {"width": 1280, "height": 720, "layers": "x"}}),
        ] {
            assert_eq!(parse_start(&bad).unwrap_err().0, -32602, "{bad}");
        }
    }

    /// The formats a scene recording makes at once: 16:9 always, 9:16 and 1:1 when asked, each file named in the
    /// approval, and a different set of formats is a different request.
    #[test]
    fn the_formats_are_parsed_and_each_file_is_in_the_approval() {
        use cast_core::Format;
        let layer = |x: u32| json!({"source": {"kind": "monitor", "connector": "DP-1"}, "place": {"x": x, "y": 0, "width": 640, "height": 720}});
        let scene = json!({"width": 1280, "height": 720, "layers": [layer(0)]});
        let start = |formats: Value| parse_start(&json!({"path": "/home/me/Videos/s.mp4", "scene": scene, "formats": formats}));
        // by default, and asked for alone: 16:9 only, nothing more said
        let plain = parse_start(&json!({"path": "/home/me/Videos/s.mp4", "scene": scene})).unwrap();
        assert_eq!(plain.format_set(), Format::Landscape.bit());
        assert!(plain.format_paths().is_empty());
        assert!(!describe(&plain).contains(tr("Other formats")));
        assert_eq!(start(json!(["16:9"])).unwrap().formats, [Format::Landscape]);
        // 16:9 is always made, each format once, in their order
        let o = start(json!(["1:1", "9:16", "1:1"])).unwrap();
        assert_eq!(o.formats, [Format::Landscape, Format::Vertical, Format::Square]);
        let what = describe(&o);
        let line = what.lines().find(|l| l.starts_with(tr("Other formats"))).expect("the other formats are said");
        assert!(line.contains("9:16") && line.contains("\"s · 9x16.mp4\"") && line.contains("\"s · 1x1.mp4\""), "{line}");
        assert_ne!(fingerprint(&o), fingerprint(&plain), "more files: another approval");
        // what is refused, with a reason
        assert_eq!(
            start(json!(["4:5"])).unwrap_err(),
            (
                -32602,
                trf(
                    "Unknown value in {where}: {value} (accepted: {accepted})",
                    &[("where", "formats".into()), ("value", "\"4:5\"".into()), ("accepted", "16:9, 9:16, 1:1".into())]
                )
            )
        );
        assert_eq!(start(json!("9:16")).unwrap_err().0, -32602);
        assert_eq!(start(json!([916])).unwrap_err().0, -32602);
        let single = parse_start(&json!({"path": "/home/me/Videos/s.mp4", "source": {"kind": "monitor", "connector": "DP-1"}, "formats": ["9:16"]}));
        assert_eq!(single.unwrap_err(), (-32602, tr("The 9:16 and 1:1 formats are made from a scene").to_string()));
        // a scene whose 9:16 place is off its canvas is refused before anything starts
        let off = json!({"width": 1280, "height": 720, "layers": [{"source": {"kind": "monitor", "connector": "DP-1"},
            "place": {"x": 0, "y": 0, "width": 640, "height": 720}, "places": {"9:16": {"x": 2000, "y": 0, "width": 10, "height": 10}}}]});
        assert_eq!(parse_start(&json!({"path": "/home/me/Videos/s.mp4", "scene": off, "formats": ["9:16"]})).unwrap_err().0, -32602);
    }

    /// A picture file of the test's own (private, as the app writes them).
    fn picture_file(dir: &Path, name: &str, len_ok: bool) -> PathBuf {
        let p = dir.join(name);
        let mut bytes = cast_core::picture::encode(2, 2, &[90; 16]);
        if !len_ok {
            bytes.pop();
        }
        std::fs::write(&p, bytes).unwrap();
        std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o600)).unwrap();
        p
    }

    #[test]
    fn a_picture_is_a_layer_named_in_the_approval_and_needs_no_approval_of_its_own() {
        let dir = scratch("pictures");
        let (tag, background) = (picture_file(&dir, "nome.kci", true), picture_file(&dir, "fundo.kci", true));
        let image = |p: &Path| json!({"kind": "image", "path": p});
        let dp1 = json!({"kind": "monitor", "connector": "DP-1"});
        let alone = tr("A picture is shown only as a layer of a scene").to_string();
        // never a recording of its own
        assert_eq!(parse_start(&json!({"path": "/home/me/Videos/i.mp4", "source": image(&tag)})).unwrap_err(), (-32602, alone.clone()));
        // a layer of a scene: the approval names it by its file
        let o = parse_start(&json!({"path": "/home/me/Videos/i.mp4", "scene": scene_of(&[(dp1.clone(), 0), (image(&tag), 640)])})).unwrap();
        let what = describe_with(&o, None, std::fs::symlink_metadata(&o.path).is_ok(), &Seen::default());
        assert!(what.contains(&trf("image {name}", &[("name", quote_short("nome.kci"))])) && what.contains("DP-1"), "{what}");
        assert_eq!(
            describe_source(&Source::Image { path: "/x/a\"b.kci".into() }, &Seen::default()),
            trf("image {name}", &[("name", quote(r#"a"b.kci"#))])
        );
        // its path: absolute, no hidden characters
        for bad in ["nome.kci", "/home/me/a\u{202e}b.kci"] {
            let r = parse_start(
                &json!({"path": "/home/me/Videos/i.mp4", "scene": scene_of(&[(dp1.clone(), 0), (json!({"kind": "image", "path": bad}), 640)])}),
            );
            assert_eq!(r.unwrap_err().0, -32602, "{bad}");
        }
        let (shown, stops) = (Arc::new(Mutex::new(Vec::new())), Arc::new(AtomicUsize::new(0)));
        let (d, log) = app_daemon(Consent::Ask);
        let d = d.with_sources(offered()).with_previewer(fake_previewer(shown.clone(), stops.clone()));
        // a preview of pictures alone: shown, nobody asked (no screen, no camera, no sound in it)
        let only = scene_of(&[(image(&background), 0), (image(&tag), 640)]);
        assert_eq!(call(&d, "preview.start", json!({"scene": only, "secret": SECRET}))["result"]["previewing"], true);
        assert_eq!(consent_asks(&log), 0);
        assert_eq!(call(&d, "preview.start", json!({"source": image(&tag), "secret": SECRET}))["error"]["message"], alone);
        // with a screen: asked, and the approval names the picture
        let mixed = scene_of(&[(dp1.clone(), 0), (image(&tag), 640)]);
        assert_eq!(call(&d, "preview.start", json!({"scene": mixed, "secret": SECRET}))["error"]["code"], CONSENT_REQUIRED);
        match log.lock().unwrap().last() {
            Some(Event::ConsentRequested { what, .. }) => assert!(what.contains("nome.kci") && what.contains("DP-1"), "{what}"),
            other => panic!("no consent request: {other:?}"),
        }
        assert!(approve(&d, &token_of(&log)).get("result").is_some());
        assert_eq!(call(&d, "preview.start", json!({"scene": mixed, "secret": SECRET}))["result"]["previewing"], true);
        // another picture over the same screen: shown in place, not asked again (it is the person's own file)
        let other = scene_of(&[(dp1.clone(), 0), (image(&background), 640)]);
        assert_eq!(call(&d, "preview.start", json!({"scene": other, "secret": SECRET}))["result"]["previewing"], true);
        assert_eq!(consent_asks(&log), 1);
        assert_eq!(shown.lock().unwrap().last(), Some(&format!("in place: {}", key_of(&other, true))));
        // a bad picture fails the start with its reason, before anybody is asked
        let bad = picture_file(&dir, "curta.kci", false);
        let rec = json!({"path": "/home/me/Videos/i.mp4", "scene": scene_of(&[(dp1.clone(), 0), (image(&bad), 640)])});
        let r = call(&d, "record.start", rec);
        assert_eq!(r["error"]["message"], trf("The picture {name} is not as long as its size says", &[("name", "curta.kci".into())]), "{r}");
        let r = call(&d, "preview.start", json!({"scene": scene_of(&[(dp1, 0), (image(&dir.join("nada.kci")), 640)]), "secret": SECRET}));
        assert!(
            r["error"]["message"].as_str().unwrap().starts_with(&trf("The picture {name} could not be opened", &[("name", "nada.kci".into())])),
            "{r}"
        );
        assert_eq!(consent_asks(&log), 1, "nobody was asked about a bad picture");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// What is covered of the screens is the handler's to say (another program neither shows what was hidden nor learns
    /// what the person hides); marks are bounded; and without a compositor that tells, hiding private windows is refused.
    #[test]
    fn only_the_handler_hides_and_shows_the_screens() {
        let covers = crate::privacy::Covers::default();
        crate::privacy::with(&covers, || {
            let d = Daemon::default().with_consent(Consent::Ask).with_handler_secret(SECRET.into());
            let (ui, _ui_in) = conn(1, my_uid());
            let (other, _other_in) = conn(2, my_uid());
            assert_eq!(call_from(&d, &ui, "consent.handler.register", json!({"secret": SECRET}))["result"]["registered"], true);
            let screen = Source::Monitor { connector: "DP-1".into() };
            assert_eq!(call_from(&d, &ui, "privacy.now", json!({"on": true}))["result"]["now"], true);
            assert!(covers.covers(&screen));
            for (m, p) in [("privacy.now", json!({"on": false})), ("privacy.set", json!({"on": false})), ("privacy.status", json!({}))] {
                assert_eq!(call_from(&d, &other, m, p.clone())["error"]["code"], NOT_HANDLER, "{m}");
                assert_eq!(call(&d, m, p)["error"]["code"], NOT_HANDLER, "{m}");
            }
            assert!(covers.covers(&screen), "still covered");
            for bad in [
                json!({}),
                json!({"on": "yes"}),
                json!({"on": false, "marked": "x"}),
                json!({"on": false, "marked": [1]}),
                json!({"on": false, "marked": vec!["x"; 65]}),
                json!({"on": false, "marked": ["x".repeat(200)]}),
            ] {
                assert_eq!(call_from(&d, &ui, "privacy.set", bad.clone())["error"]["code"], -32602, "{bad}");
            }
            assert_eq!(call_from(&d, &ui, "privacy.now", json!({"on": false}))["result"]["now"], false);
            assert!(!covers.covers(&screen));
            if !crate::focus::available() {
                assert!(call_from(&d, &ui, "privacy.set", json!({"on": true}))["error"].is_object(), "refused, never left to chance");
                assert!(!covers.covers(&screen));
            }
        });
    }

    #[test]
    fn only_the_handler_switches_scenes_within_the_approved_collection() {
        let switches = Arc::new(Mutex::new(Vec::new()));
        let d = Daemon::default().with_consent(Consent::Ask).with_handler_secret(SECRET.into());
        let (ui, _ui_in) = conn(1, my_uid());
        let (other, _other_in) = conn(2, my_uid());
        assert_eq!(call_from(&d, &ui, "consent.handler.register", json!({"secret": SECRET}))["result"]["registered"], true);
        assert_eq!(call_from(&d, &ui, "scene.switch", json!({"index": 1}))["error"]["message"], tr("No recording is running"));
        let rec = Box::new(Fake { path: "/home/me/Videos/c.mp4".into(), switches: switches.clone(), ..Fake::default() }) as Box<dyn Running>;
        *d.core.slot.lock() = Slot::Running { id: 1, live: rec.live(), rec, notified: false };
        let fade = json!({"index": 1, "transition": {"kind": "fade", "ms": 300}});
        assert_eq!(
            call_from(&d, &other, "scene.switch", fade.clone())["error"]["code"],
            NOT_HANDLER,
            "another program may not change what is captured"
        );
        assert_eq!(call(&d, "scene.switch", fade.clone())["error"]["code"], NOT_HANDLER, "nor without a connection");
        assert!(switches.lock().unwrap().is_empty());
        assert_eq!(call_from(&d, &ui, "scene.switch", fade)["result"]["scene"], 1);
        assert_eq!(call_from(&d, &ui, "scene.switch", json!({"index": 0}))["result"]["scene"], 0, "a cut when no transition is said");
        assert_eq!(*switches.lock().unwrap(), vec![(1, crate::scene::Transition::Fade { ms: 300 }), (0, crate::scene::Transition::Cut)]);
        // out of the collection, or malformed: refused
        assert!(call_from(&d, &ui, "scene.switch", json!({"index": 7}))["error"].is_object());
        assert_eq!(call_from(&d, &ui, "scene.switch", json!({}))["error"]["code"], -32602);
        assert_eq!(call_from(&d, &ui, "scene.switch", json!({"index": 1, "transition": {"kind": "spin"}}))["error"]["code"], -32602);
        assert_eq!(switches.lock().unwrap().len(), 2);
        // capturing again the sources it lost: the same rule (the person's app only), and what came of it is said
        assert_eq!(call_from(&d, &other, "scene.relink", json!({}))["error"]["code"], NOT_HANDLER);
        assert_eq!(call(&d, "scene.relink", json!({}))["error"]["code"], NOT_HANDLER);
        assert_eq!(call_from(&d, &ui, "scene.relink", json!({}))["result"]["relinked"][0]["back"], true);
        *d.core.slot.lock() = Slot::Idle;
        assert_eq!(call_from(&d, &ui, "scene.relink", json!({}))["error"]["message"], tr("No recording is running"));
    }

    /// The panic key's mute: only the person's app mutes or unmutes (unmuting captures again), each sound on its own,
    /// and a malformed ask is refused before anything changes.
    #[test]
    fn only_the_handler_mutes_and_unmutes_the_sound() {
        let mutes = crate::recorder::MuteSwitch::default();
        let d = Daemon::default().with_consent(Consent::Ask).with_handler_secret(SECRET.into());
        let (ui, _ui_in) = conn(1, my_uid());
        let (other, _other_in) = conn(2, my_uid());
        assert_eq!(call_from(&d, &ui, "consent.handler.register", json!({"secret": SECRET}))["result"]["registered"], true);
        let both = json!({"desktop": true, "mic": true});
        assert_eq!(call_from(&d, &ui, "audio.mute", both.clone())["error"]["message"], tr("No recording is running"));
        let rec = Box::new(Fake { path: "/home/me/Videos/m.mp4".into(), mutes: mutes.clone(), ..Fake::default() }) as Box<dyn Running>;
        *d.core.slot.lock() = Slot::Running { id: 1, live: rec.live(), rec, notified: false };
        assert_eq!(call_from(&d, &other, "audio.mute", both.clone())["error"]["code"], NOT_HANDLER, "another program may not mute");
        assert_eq!(call(&d, "audio.mute", json!({"mic": false}))["error"]["code"], NOT_HANDLER, "nor unmute");
        assert_eq!(mutes.now(), (false, false));
        let r = call_from(&d, &ui, "audio.mute", both);
        assert_eq!((r["result"]["muted_desktop"].clone(), r["result"]["muted_mic"].clone()), (json!(true), json!(true)), "{r}");
        let r = call_from(&d, &ui, "audio.mute", json!({"mic": false}));
        assert_eq!((r["result"]["muted_desktop"].clone(), r["result"]["muted_mic"].clone()), (json!(true), json!(false)), "only the mic back: {r}");
        assert_eq!(call_from(&d, &ui, "audio.mute", json!({}))["error"]["code"], -32602, "nothing asked");
        assert_eq!(call_from(&d, &ui, "audio.mute", json!({"desktop": "yes"}))["error"]["code"], -32602);
        assert_eq!(mutes.now(), (true, false), "a refused ask changed nothing");
    }

    /// The panic key while a recording still starts: the mute is that recording's from its first sample (the very switch
    /// it starts with), asked meanwhile or with the start itself; the next start is not muted; and what was said to a
    /// muted microphone is known after the stop too (the captions leave it out).
    #[test]
    fn a_recording_still_starting_is_muted_from_its_first_sample() {
        let seen: Arc<Mutex<Option<crate::recorder::MuteSwitch>>> = Arc::default();
        let go = Arc::new(AtomicBool::new(false));
        let (seen2, go2) = (seen.clone(), go.clone());
        let d = Daemon::default().with_consent(Consent::Allow).with_starter(Arc::new(move |o, _| {
            *seen2.lock().unwrap() = Some(o.mutes.clone());
            while !go2.load(Ordering::SeqCst) {
                std::thread::sleep(Duration::from_millis(5));
            }
            Ok(Box::new(Fake { path: "/home/me/Videos/p.mp4".into(), mutes: o.mutes.clone(), ..Fake::default() }) as Box<dyn Running>)
        }));
        let params = start_params(Path::new("/home/me/Videos/p.mp4"));
        let both = json!({"muted_desktop": true, "muted_mic": true});
        std::thread::scope(|sc| {
            let starting = sc.spawn(|| call(&d, "record.start", params.clone()));
            let until = Instant::now() + Duration::from_secs(5);
            while seen.lock().unwrap().is_none() {
                assert!(Instant::now() < until, "the start began");
                std::thread::sleep(Duration::from_millis(5));
            }
            assert_eq!(call(&d, "audio.mute", json!({"desktop": true, "mic": true}))["result"], both);
            assert_eq!(seen.lock().unwrap().as_ref().unwrap().now(), (true, true), "the recording being started");
            go.store(true, Ordering::SeqCst);
            assert!(starting.join().unwrap().get("error").is_none());
        });
        let st = call(&d, "record.status", json!({}))["result"].clone();
        assert_eq!((st["muted_desktop"].clone(), st["muted_mic"].clone()), (json!(true), json!(true)), "{st}");
        assert!(st["mic_muted_since_ns"].as_u64().is_some_and(|t| t > 0), "muted since then: {st}");
        assert!(call(&d, "record.stop", json!({})).get("error").is_none());
        let last = call(&d, "record.status", json!({}))["result"]["last"].clone();
        assert_eq!(last["mic_muted_since_ns"], st["mic_muted_since_ns"], "known after the stop");
        // with the start itself
        let mut muted = params.clone();
        muted["muted"] = json!({"desktop": true, "mic": true});
        assert!(call(&d, "record.start", muted.clone()).get("error").is_none());
        assert_eq!(seen.lock().unwrap().as_ref().unwrap().now(), (true, true));
        assert!(call(&d, "record.stop", json!({})).get("error").is_none());
        muted["muted"] = json!({"mic": "yes"});
        assert_eq!(call(&d, "record.start", muted)["error"]["code"], -32602);
        // the next one is not
        assert!(call(&d, "record.start", params).get("error").is_none());
        assert_eq!(seen.lock().unwrap().as_ref().unwrap().now(), (false, false));
        assert!(call(&d, "record.stop", json!({})).get("error").is_none());
        // muted or not, it is the same request to the person
        let o = RecordOptions::new(Source::Monitor { connector: "DP-1".into() }, "/home/me/Videos/p.mp4".into());
        let fp = fingerprint(&o);
        o.mutes.set(Some(true), Some(true));
        assert_eq!(fingerprint(&o), fp);
    }

    #[test]
    fn a_collection_is_checked_and_all_its_sources_are_approved() {
        let full = |c: &str| json!({"width": 1280, "height": 720, "layers": [{"source": {"kind": "monitor", "connector": c}, "place": {"x": 0, "y": 0, "width": 1280, "height": 720}}]});
        let ok = json!({"path": "/home/me/Videos/c.mp4", "scene": full("DP-1"), "collection": [full("DP-1"), full("HDMI-1"), {"width": 1280, "height": 720, "layers": [{"source": {"kind": "window", "id": 7}, "place": {"x": 0, "y": 0, "width": 640, "height": 360}}]}]});
        let o = parse_start(&ok).unwrap();
        assert_eq!(o.collection.len(), 3);
        let what = describe_with(&o, None, false, &Seen { windows: vec![(7, ("org.gnome.TextEditor".into(), "notes".into()))], ..Seen::default() });
        assert!(what.contains("DP-1") && what.contains("HDMI-1"), "every scene's sources: {what}");
        assert!(what.contains("org.gnome.TextEditor") && what.contains("notes"), "a scene's window is named: {what}");
        assert_eq!(what.matches("DP-1").count(), 1, "each source once: {what}");
        assert_ne!(fingerprint(&o), fingerprint(&parse_start(&json!({"path": "/home/me/Videos/c.mp4", "scene": full("DP-1")})).unwrap()));
        for bad in [
            json!({"path": "/home/me/Videos/c.mp4", "collection": [full("DP-1")]}),
            json!({"path": "/home/me/Videos/c.mp4", "scene": full("DP-1"), "collection": [{"width": 640, "height": 360, "layers": [{"source": {"kind": "monitor", "connector": "DP-1"}, "place": {"x": 0, "y": 0, "width": 640, "height": 360}}]}]}),
            json!({"path": "/home/me/Videos/c.mp4", "scene": full("DP-1"), "collection": vec![full("DP-1"); 17]}),
            json!({"path": "/home/me/Videos/c.mp4", "scene": full("DP-1"), "collection": [full("a\u{202e}b")]}),
        ] {
            assert_eq!(parse_start(&bad).unwrap_err().0, -32602, "{bad}");
        }
    }

    #[test]
    fn a_preview_is_only_for_the_app_and_the_person_approves_it() {
        let (shown, stops) = (Arc::new(Mutex::new(Vec::new())), Arc::new(AtomicUsize::new(0)));
        let (d, log) = app_daemon(Consent::Ask);
        let d = d.with_previewer(fake_previewer(shown.clone(), stops.clone()));
        let src = json!({"kind": "monitor", "connector": "DP-1"});
        // another program (without the daemon's secret) is refused before anything is asked or shown
        assert_eq!(call(&d, "preview.start", json!({"source": src}))["error"]["code"], NOT_HANDLER);
        assert_eq!(call(&d, "preview.start", json!({"source": src, "secret": "x"}))["error"]["code"], NOT_HANDLER);
        assert!(log.lock().unwrap().is_empty(), "nobody was asked");
        // the app: the person is asked, and told what the approval also allows
        let r = call(&d, "preview.start", json!({"source": src, "secret": SECRET}));
        assert_eq!(r["error"]["code"], CONSENT_REQUIRED, "{r}");
        match log.lock().unwrap().last() {
            Some(Event::ConsentRequested { what, .. }) => {
                assert!(what.contains("DP-1"), "{what}");
                assert!(what.contains("recording this same source") || what.contains("gravar esta mesma fonte"), "{what}");
            }
            other => panic!("no consent request: {other:?}"),
        }
        assert!(shown.lock().unwrap().is_empty(), "nothing shown before the approval");
        assert!(approve(&d, &token_of(&log)).get("result").is_some());
        assert_eq!(call(&d, "preview.start", json!({"source": src, "secret": SECRET}))["result"]["previewing"], true);
        assert_eq!(*shown.lock().unwrap(), vec![preview_key(&Source::Monitor { connector: "DP-1".into() }, true, &[])]);
        // the same again changes nothing; a bad source is refused
        assert_eq!(call(&d, "preview.start", json!({"source": src, "secret": SECRET}))["result"]["previewing"], true);
        assert_eq!(shown.lock().unwrap().len(), 1);
        let bad = json!({"source": {"kind": "monitor", "connector": "a\u{202e}b"}, "secret": SECRET});
        assert!(call(&d, "preview.start", bad)["error"].is_object());
        // only the app stops it
        assert_eq!(call(&d, "preview.stop", json!({}))["error"]["code"], NOT_HANDLER);
        assert_eq!(stops.load(Ordering::SeqCst), 0);
        assert_eq!(call(&d, "preview.stop", json!({"secret": SECRET}))["result"]["previewing"], false);
        assert_eq!(stops.load(Ordering::SeqCst), 1);
        // and a new one asks again (an approval is used once)
        assert_eq!(call(&d, "preview.start", json!({"source": src, "secret": SECRET}))["error"]["code"], CONSENT_REQUIRED);
    }

    #[test]
    fn recording_what_the_approved_preview_shows_does_not_ask_twice() {
        let (shown, stops) = (Arc::new(Mutex::new(Vec::new())), Arc::new(AtomicUsize::new(0)));
        let recs = Arc::new(AtomicUsize::new(0));
        let r2 = recs.clone();
        let (d, log) = app_daemon(Consent::Ask);
        // the monitors on offer (a scene recording checks its sources are there)
        let mon = |c: &str| cast_capture::Monitor {
            connector: c.into(),
            name: c.into(),
            width: 1920,
            height: 1080,
            refresh_hz: 60.0,
            x: 0,
            y: 0,
            scale: 1.0,
        };
        let monitors = vec![mon("DP-1"), mon("HDMI-1")];
        let d = d.with_sources(Arc::new(move || Ok(cast_capture::Sources { monitors: monitors.clone(), windows: vec![], cameras: vec![] })));
        let d = d.with_previewer(fake_previewer(shown.clone(), stops.clone())).with_starter(Arc::new(move |_, _| {
            r2.fetch_add(1, Ordering::SeqCst);
            Ok(Box::new(Fake { path: "/home/me/Videos/p.mp4".into(), ..Fake::default() }) as Box<dyn Running>)
        }));
        let src = json!({"kind": "monitor", "connector": "DP-1"});
        assert_eq!(call(&d, "preview.start", json!({"source": src, "secret": SECRET}))["error"]["code"], CONSENT_REQUIRED);
        assert!(approve(&d, &token_of(&log)).get("result").is_some());
        assert_eq!(call(&d, "preview.start", json!({"source": src, "secret": SECRET}))["result"]["previewing"], true);
        let with = |connector: &str, cursor: bool, secret: bool| {
            let mut p = json!({"source": {"kind": "monitor", "connector": connector}, "path": "/home/me/Videos/p.mp4", "cursor": cursor,
                "desktop_audio": false, "mic": false});
            if secret {
                p["secret"] = json!(SECRET);
            }
            p
        };
        // another program recording the same monitor: asked (the preview's approval is the app's)
        assert_eq!(call(&d, "record.start", with("DP-1", true, false))["error"]["code"], CONSENT_REQUIRED);
        // the app recording another monitor, or the same one without the cursor the preview shows: asked
        assert_eq!(call(&d, "record.start", with("HDMI-1", true, true))["error"]["code"], CONSENT_REQUIRED);
        assert_eq!(call(&d, "record.start", with("DP-1", false, true))["error"]["code"], CONSENT_REQUIRED);
        // the same monitor with sound (the preview had none), or replacing a recording: asked, and told all of it
        let what = |log: &Mutex<Vec<Event>>| match log.lock().unwrap().last() {
            Some(Event::ConsentRequested { what, .. }) => what.clone(),
            other => panic!("no consent request: {other:?}"),
        };
        for (field, value, told) in [
            ("mic", json!(true), format!("{}: {}", tr("Microphone"), tr("ON — the default device"))),
            ("desktop_audio", json!(true), format!("{}: {}", tr("Desktop sound"), tr("ON — the default device"))),
            ("mic", json!("lab-mic"), format!("{}: {}", tr("Microphone"), trf("ON — device {name}", &[("name", quote_short("lab-mic"))]))),
            ("overwrite", json!(true), tr("Mode").to_string()),
            // a program's sound is sound too (round 40: it was not counted, and was captured with nobody asked)
            ("app_audio", json!([{"name": "Firefox"}]), tr("Programs' sound").to_string()),
        ] {
            let mut p = with("DP-1", true, true);
            p[field] = value;
            assert_eq!(call(&d, "record.start", p)["error"]["code"], CONSENT_REQUIRED, "{field}");
            let w = what(&log);
            assert!(w.contains(&told) && w.contains("DP-1"), "{field}: everything listed: {w}");
        }
        assert_eq!(recs.load(Ordering::SeqCst), 0, "none of them started");
        assert_eq!(stops.load(Ordering::SeqCst), 0, "the preview goes on");
        // a scene that starts with the previewed monitor captures more than the preview showed: asked
        let scene = json!({"source": src, "path": "/home/me/Videos/p.mp4", "cursor": true, "secret": SECRET,
            "scene": {"width": 1280, "height": 720, "layers": [
                {"source": {"kind": "monitor", "connector": "DP-1"}, "place": {"x": 0, "y": 0, "width": 1280, "height": 720}},
                {"source": {"kind": "monitor", "connector": "HDMI-1"}, "place": {"x": 640, "y": 360, "width": 640, "height": 360}}]}});
        assert_eq!(call(&d, "record.start", scene)["error"]["code"], CONSENT_REQUIRED, "a scene is never covered by a preview's approval");
        let gone = json!({"path": "/home/me/Videos/p.mp4", "secret": SECRET,
            "scene": {"width": 1280, "height": 720, "layers": [{"source": {"kind": "window", "id": 99}, "place": {"x": 0, "y": 0, "width": 1280, "height": 720}}]}});
        let r = call(&d, "record.start", gone);
        assert_eq!(
            r["error"]["message"],
            trf("Window {id} of the scenes is not open", &[("id", "99".into())]),
            "a source not there now is refused: {r}"
        );
        assert_eq!(recs.load(Ordering::SeqCst), 0);
        // the app recording exactly what the preview shows: no question, and the preview's capture stops first
        let r = call(&d, "record.start", with("DP-1", true, true));
        assert!(r.get("result").is_some(), "{r}");
        assert_eq!(recs.load(Ordering::SeqCst), 1);
        assert_eq!(stops.load(Ordering::SeqCst), 1);
        // while it records, no preview starts (the recording shows its own picture)
        let r = call(&d, "preview.start", json!({"source": src, "secret": SECRET}));
        assert_eq!(r["result"]["recording"], true, "{r}");
        assert_eq!(shown.lock().unwrap().len(), 1);
    }

    /// A window request held for the person's answer is recorded as the app the person was asked about: asked again
    /// once approved, the compositor is not asked again (telas's bound on what a program asking again costs), and the
    /// capture is held to the app named in the question, never to the app that has the id when the answer comes (the
    /// capture then refuses another app's window, [`crate::recorder`]).
    #[test]
    fn a_held_window_request_records_the_app_the_person_was_asked_about() {
        let dir = scratch("held-window");
        let asked = Arc::new(AtomicUsize::new(0));
        let window = |app: &str| cast_capture::Window { id: 7, title: "Notes".into(), app_id: app.into() };
        let open = Arc::new(Mutex::new(vec![window("org.lab.Editor")]));
        let (a2, o2) = (asked.clone(), open.clone());
        let started: Arc<Mutex<Vec<RecordOptions>>> = Arc::default();
        let s2 = started.clone();
        let (d, log) = daemon(Consent::Ask);
        let d = d
            .with_sources(Arc::new(move || {
                a2.fetch_add(1, Ordering::SeqCst);
                Ok(cast_capture::Sources { monitors: vec![], windows: o2.lock().unwrap().clone(), cameras: Vec::new() })
            }))
            .with_starter(Arc::new(move |o, _| {
                s2.lock().unwrap().push(o);
                Ok(Box::new(Fake::default()) as Box<dyn Running>)
            }));
        let request = json!({"source": {"kind": "window", "id": 7}, "path": dir.join("w.mp4"), "desktop_audio": false, "mic": false});
        let (asker, _a) = conn(1, my_uid());
        let first = call_from(&d, &asker, "record.start", request.clone());
        assert_eq!(first["error"]["code"], CONSENT_REQUIRED, "{first}");
        assert_eq!(asked.load(Ordering::SeqCst), 1, "the compositor named the window for the question");
        // while the person reads, the editor's window closes and the compositor gives id 7 to the bank's
        *open.lock().unwrap() = vec![window("org.other.Bank")];
        assert!(approve(&d, &token_of(&log)).get("result").is_some());
        let r = call_from(&d, &asker, "record.start", request);
        assert!(r.get("result").is_some(), "{r}");
        assert_eq!(asked.load(Ordering::SeqCst), 1, "the held request asked again is not asked of the compositor");
        let started = started.lock().unwrap();
        assert_eq!(started.len(), 1);
        assert_eq!(started[0].approved_windows, vec![(7, "org.lab.Editor".to_string())], "held to the app the person approved");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_previewed_window_whose_id_went_to_another_app_is_asked_about_again() {
        let (shown, stops) = (Arc::new(Mutex::new(Vec::new())), Arc::new(AtomicUsize::new(0)));
        let started: Arc<Mutex<Vec<RecordOptions>>> = Arc::default();
        let s2 = started.clone();
        let (d, log) = app_daemon(Consent::Ask);
        let window = |app: &str, title: &str| cast_capture::screencast::Window { id: 7, title: title.into(), app_id: app.into() };
        let open = Arc::new(Mutex::new(vec![window("org.example.Editor", "Doc")]));
        let o2 = open.clone();
        let d = d
            .with_sources(Arc::new(move || Ok(cast_capture::Sources { monitors: vec![], windows: o2.lock().unwrap().clone(), cameras: vec![] })))
            .with_previewer(fake_previewer(shown.clone(), stops.clone()))
            .with_starter(Arc::new(move |o, _| {
                s2.lock().unwrap().push(o);
                Ok(Box::new(Fake { path: "/home/me/Videos/w.mp4".into(), ..Fake::default() }) as Box<dyn Running>)
            }));
        let win = json!({"kind": "window", "id": 7});
        assert_eq!(call(&d, "preview.start", json!({"source": win, "secret": SECRET}))["error"]["code"], CONSENT_REQUIRED);
        assert!(approve(&d, &token_of(&log)).get("result").is_some());
        assert_eq!(call(&d, "preview.start", json!({"source": win, "secret": SECRET}))["result"]["previewing"], true);
        // the editor's window closes and the compositor gives id 7 to the bank's: recording "window 7" now asks, naming it
        *open.lock().unwrap() = vec![window("org.other.Bank", "Saldo")];
        let rec = json!({"source": win, "path": "/home/me/Videos/w.mp4", "desktop_audio": false, "mic": false, "secret": SECRET});
        let r = call(&d, "record.start", rec.clone());
        assert_eq!(r["error"]["code"], CONSENT_REQUIRED, "{r}");
        match log.lock().unwrap().last() {
            Some(Event::ConsentRequested { what, .. }) => assert!(what.contains("org.other.Bank") && what.contains("Saldo"), "{what}"),
            other => panic!("no consent request: {other:?}"),
        }
        assert!(started.lock().unwrap().is_empty(), "nothing recorded without the approval");
        let token = token_of(&log);
        assert!(call(&d, "consent.deny", json!({"token": token}))["result"]["denied"].as_bool().unwrap());
        // the editor's window again under that id: exactly what the person saw, no question, held to that app
        *open.lock().unwrap() = vec![window("org.example.Editor", "Doc")];
        let asked = consent_asks(&log);
        let r = call(&d, "record.start", rec);
        assert!(r.get("result").is_some(), "{r}");
        assert_eq!(consent_asks(&log), asked);
        assert_eq!(started.lock().unwrap()[0].approved_windows, vec![(7, "org.example.Editor".to_string())], "checked again at its capture");
    }

    #[test]
    fn a_camera_is_the_one_node_the_person_approved() {
        let (shown, stops) = (Arc::new(Mutex::new(Vec::new())), Arc::new(AtomicUsize::new(0)));
        let started: Arc<Mutex<Vec<RecordOptions>>> = Arc::default();
        let s2 = started.clone();
        let (d, log) = app_daemon(Consent::Ask);
        let cam = |node: &str, name: &str, serial: u64, program: bool| cast_capture::Camera {
            node: node.into(),
            name: name.into(),
            width: 0,
            height: 0,
            program,
            serial,
        };
        let emeet = "v4l2_input.pci-0000_30_00.4-usb-0_2.3.1_1.0";
        let now = Arc::new(Mutex::new(vec![cam(emeet, "EMEET SmartCam S600", 53, false), cam("kalango-test-cam", "Câmera de teste", 721, true)]));
        let n2 = now.clone();
        let d = d
            .with_sources(Arc::new(move || Ok(cast_capture::Sources { monitors: vec![], windows: vec![], cameras: n2.lock().unwrap().clone() })))
            .with_previewer(fake_previewer(shown.clone(), stops.clone()))
            .with_starter(Arc::new(move |o, _| {
                s2.lock().unwrap().push(o);
                Ok(Box::new(Fake { path: "/home/me/Videos/c.mp4".into(), ..Fake::default() }) as Box<dyn Running>)
            }));
        let what = |log: &Mutex<Vec<Event>>| match log.lock().unwrap().last() {
            Some(Event::ConsentRequested { what, .. }) => what.clone(),
            other => panic!("no consent request: {other:?}"),
        };
        // a device's camera is named as it is; a program's says it is one
        let device = json!({"source": {"kind": "camera", "node": emeet}, "path": "/home/me/Videos/c.mp4", "secret": SECRET});
        assert_eq!(call(&d, "record.start", device)["error"]["code"], CONSENT_REQUIRED);
        let w = what(&log);
        let emeet_named = [("name", quote_short("EMEET SmartCam S600"))];
        assert!(w.contains(&trf("camera {name}", &emeet_named)) && !w.contains(&trf("camera {name} (from a program)", &emeet_named)), "{w}");
        // two nodes of one name: refused before anybody is asked (the approval could name one while the other is captured)
        now.lock().unwrap().push(cam("kalango-test-cam", "Câmera de teste", 722, true));
        let asked = consent_asks(&log);
        let several = trf(
            "Several cameras are called {name}: none is taken (which one would be recorded could not be told)",
            &[("name", quote_short("kalango-test-cam"))],
        );
        let one = json!({"source": {"kind": "camera", "node": "kalango-test-cam"}, "secret": SECRET});
        assert_eq!(call(&d, "preview.start", one.clone())["error"]["message"], json!(several));
        let rec = json!({"source": {"kind": "camera", "node": "kalango-test-cam"}, "path": "/home/me/Videos/c.mp4", "secret": SECRET,
            "desktop_audio": false, "mic": false});
        assert_eq!(call(&d, "record.start", rec.clone())["error"]["message"], json!(several));
        let in_scene = json!({"scene": scene_of(&[(json!({"kind": "camera", "node": "kalango-test-cam"}), 0)]), "secret": SECRET});
        assert_eq!(call(&d, "preview.start", in_scene)["error"]["message"], json!(several));
        assert_eq!(consent_asks(&log), asked);
        // one again: its preview is approved for that node (serial 721)
        now.lock().unwrap().pop();
        assert_eq!(call(&d, "preview.start", one.clone())["error"]["code"], CONSENT_REQUIRED);
        assert!(approve(&d, &token_of(&log)).get("result").is_some());
        assert_eq!(call(&d, "preview.start", one)["result"]["previewing"], true);
        // the camera goes and another node of the same name comes (serial 900): recording it is asked about again
        *now.lock().unwrap() = vec![cam("kalango-test-cam", "Câmera de teste", 900, true)];
        assert_eq!(call(&d, "record.start", rec.clone())["error"]["code"], CONSENT_REQUIRED);
        assert!(started.lock().unwrap().is_empty());
        let token = token_of(&log);
        assert!(call(&d, "consent.deny", json!({"token": token}))["result"]["denied"].as_bool().unwrap());
        // the node the person saw: no question, and its capture is held to that node's serial
        *now.lock().unwrap() = vec![cam("kalango-test-cam", "Câmera de teste", 721, true)];
        let r = call(&d, "record.start", rec);
        assert!(r.get("result").is_some(), "{r}");
        assert_eq!(started.lock().unwrap()[0].approved_cameras, vec![("kalango-test-cam".to_string(), 721)]);
    }

    #[test]
    fn sources_list_answers_the_cameras_with_their_size() {
        let d = Daemon::default().with_consent(Consent::Ask).with_handler_secret(SECRET.into()).with_sources(offered());
        let r = call(&d, "sources.list", json!({}));
        let result = &r["result"];
        // a program's camera says so (its serial is no part of the list)
        assert_eq!(
            result["cameras"],
            json!([{"node": "kalango-test-cam", "name": "Câmera de teste", "width": 640, "height": 480, "program": true}]),
            "{r}"
        );
        assert_eq!(result["monitors"][0]["connector"], "DP-1");
        assert_eq!(result["windows"][0]["id"], 7);
        // a camera's name is not what the person does: it goes to every caller, unlike window titles
        assert_eq!(result["windows"][0]["title"], "", "{r}");
        assert_eq!(call(&d, "sources.list", json!({"secret": SECRET}))["result"]["cameras"][0]["name"], "Câmera de teste");
    }

    #[test]
    fn a_camera_always_needs_the_persons_approval_which_names_it() {
        let (shown, stops) = (Arc::new(Mutex::new(Vec::new())), Arc::new(AtomicUsize::new(0)));
        let recs = Arc::new(AtomicUsize::new(0));
        let r2 = recs.clone();
        let (d, log) = app_daemon(Consent::Ask);
        let d = d.with_sources(offered()).with_previewer(fake_previewer(shown.clone(), stops.clone())).with_starter(Arc::new(move |_, _| {
            r2.fetch_add(1, Ordering::SeqCst);
            Ok(Box::new(Fake { path: "/home/me/Videos/c.mp4".into(), ..Fake::default() }) as Box<dyn Running>)
        }));
        let cam = json!({"kind": "camera", "node": "kalango-test-cam"});
        // a program's camera (the test one): said to be a program's
        let named = trf("camera {name} (from a program)", &[("name", quote_short("Câmera de teste"))]);
        let what = |log: &Mutex<Vec<Event>>| match log.lock().unwrap().last() {
            Some(Event::ConsentRequested { what, .. }) => what.clone(),
            other => panic!("no consent request: {other:?}"),
        };
        // a scene of the camera alone: asked, never shown before the approval, the camera named as PipeWire names it
        let scene = scene_of(&[(cam.clone(), 0)]);
        assert_eq!(call(&d, "preview.start", json!({"scene": scene, "secret": SECRET}))["error"]["code"], CONSENT_REQUIRED);
        assert!(what(&log).contains(&named), "{}", what(&log));
        assert!(shown.lock().unwrap().is_empty());
        // recorded in a scene with a picture: asked, both named
        let dir = scratch("camera-scene");
        let tag = picture_file(&dir, "nome.kci", true);
        let rec = json!({"path": "/home/me/Videos/c.mp4", "scene": scene_of(&[(cam.clone(), 0), (json!({"kind": "image", "path": tag}), 640)])});
        assert_eq!(call(&d, "record.start", rec)["error"]["code"], CONSENT_REQUIRED);
        let w = what(&log);
        assert!(w.contains(&named) && w.contains("nome.kci"), "{w}");
        // alone: asked too, and named
        let alone = json!({"source": cam, "path": "/home/me/Videos/c.mp4", "secret": SECRET, "desktop_audio": false, "mic": false});
        assert_eq!(call(&d, "record.start", alone.clone())["error"]["code"], CONSENT_REQUIRED);
        assert!(what(&log).contains(&named), "{}", what(&log));
        assert_eq!(recs.load(Ordering::SeqCst), 0, "nothing started without the approval");
        // a camera that is not there: refused before anybody is asked
        let asked = consent_asks(&log);
        let gone = json!({"kind": "camera", "node": "v4l2_input.gone"});
        let not_there = trf("The camera {name} is not connected", &[("name", quote_short("v4l2_input.gone"))]);
        let r = call(&d, "record.start", json!({"source": gone, "path": "/home/me/Videos/c.mp4"}));
        assert_eq!(r["error"]["message"], not_there, "{r}");
        let r = call(&d, "preview.start", json!({"scene": scene_of(&[(gone.clone(), 0)]), "secret": SECRET}));
        assert_eq!(r["error"]["message"], not_there, "{r}");
        let r = call(&d, "preview.start", json!({"source": gone, "secret": SECRET}));
        assert_eq!(r["error"]["message"], not_there, "{r}");
        assert_eq!(consent_asks(&log), asked);
        // a node name with hidden characters: refused
        let r = call(&d, "record.start", json!({"source": {"kind": "camera", "node": "a\u{202e}b"}, "path": "/home/me/Videos/c.mp4"}));
        assert_eq!(r["error"]["code"], -32602, "{r}");
        // its preview: asked, then shown; recording exactly it from the app then does not ask again
        let one = json!({"source": cam, "secret": SECRET});
        assert_eq!(call(&d, "preview.start", one.clone())["error"]["code"], CONSENT_REQUIRED);
        assert!(what(&log).contains(&named), "{}", what(&log));
        assert!(approve(&d, &token_of(&log)).get("result").is_some());
        assert_eq!(call(&d, "preview.start", one)["result"]["previewing"], true);
        assert_eq!(
            *shown.lock().unwrap(),
            vec![preview_key(&Source::Camera { node: "kalango-test-cam".into() }, true, &[("kalango-test-cam".into(), 721)])]
        );
        let r = call(&d, "record.start", alone);
        assert!(r.get("result").is_some(), "{r}");
        assert_eq!(recs.load(Ordering::SeqCst), 1);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_preview_nobody_looks_at_stops_by_itself() {
        let (shown, stops) = (Arc::new(Mutex::new(Vec::new())), Arc::new(AtomicUsize::new(0)));
        let d = Daemon::default()
            .with_consent(Consent::Allow)
            .with_handler_secret(SECRET.into())
            .with_preview_unseen(Duration::from_millis(1500))
            .with_previewer(fake_previewer(shown.clone(), stops.clone()));
        let src = json!({"kind": "monitor", "connector": "DP-1"});
        assert_eq!(call(&d, "preview.start", json!({"source": src, "secret": SECRET}))["result"]["previewing"], true);
        // the app looks (it renews this while the picture is on screen): it goes on
        let region = d.core.preview_region().expect("region");
        let until = Instant::now() + Duration::from_secs(3);
        while Instant::now() < until {
            region.want_until(cast_core::clock::monotonic_ns() + 1_000_000_000);
            std::thread::sleep(Duration::from_millis(200));
        }
        assert_eq!(stops.load(Ordering::SeqCst), 0, "seen: still showing");
        // nobody looks any more: it stops within the limit (and the watcher's step)
        let end = Instant::now() + Duration::from_secs(10);
        while stops.load(Ordering::SeqCst) == 0 && Instant::now() < end {
            std::thread::sleep(Duration::from_millis(100));
        }
        assert_eq!(stops.load(Ordering::SeqCst), 1, "unseen: stopped");
        assert!(lock(&d.core.previewing).is_none());
        // the daemon's end stops one that shows
        assert_eq!(call(&d, "preview.start", json!({"source": src, "secret": SECRET}))["result"]["previewing"], true);
        d.shutdown();
        assert_eq!(stops.load(Ordering::SeqCst), 2);
    }

    /// A daemon whose starts take `fakes` in turn; the last start's failure notice goes to the returned slot.
    #[allow(clippy::type_complexity)]
    fn daemon_of(fakes: Vec<Fake>) -> (Arc<Daemon>, Arc<Mutex<Vec<Event>>>, Arc<Mutex<Option<FailNotify>>>) {
        let log = Arc::new(Mutex::new(Vec::new()));
        let out: Arc<Mutex<Option<FailNotify>>> = Arc::default();
        let (l2, o2) = (log.clone(), out.clone());
        let fakes = Arc::new(Mutex::new(std::collections::VecDeque::from(fakes)));
        let d = Daemon::default().with_consent(Consent::Allow).with_hook(Box::new(move |e| l2.lock().unwrap().push(e.clone()))).with_starter(
            Arc::new(move |_, notify| {
                *o2.lock().unwrap() = Some(notify);
                fakes.lock().unwrap().pop_front().map(|f| Box::new(f) as Box<dyn Running>).ok_or_else(|| StartError::environment("no encoder"))
            }),
        );
        (Arc::new(d), log, out)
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

    /// A start nobody waits for any more never records (round "serviço congelado": with the service stopped by
    /// `kill -STOP`, the window gave up on Record and said it failed; when the service came back, the recording started
    /// anyway). Past its program's deadline (`deadline_ms`) when it is read, it is refused before anything is asked or
    /// started; past it at the end of the slow start, what started is undone before it is published; a start whose
    /// program closed its connection is refused too. A deadline still ahead starts as always.
    #[test]
    fn a_start_nobody_waits_for_never_records() {
        let dir = scratch("nobody-waits");
        let now_ms = || cast_core::clock::monotonic_ns() / 1_000_000;
        let params = |deadline: Option<u64>| {
            let mut p = json!({"source": {"kind": "monitor", "connector": "DP-1"}, "path": dir.join("a.mp4")});
            if let Some(d) = deadline {
                p["deadline_ms"] = json!(d);
            }
            p
        };
        let cancels = Arc::new(AtomicUsize::new(0));
        let fake = Fake { path: dir.join("a.mp4").display().to_string(), cancels: cancels.clone(), ..Fake::default() };
        let daemon = |delay: Duration| {
            let (calls, fake) = (Arc::new(AtomicUsize::new(0)), fake.clone());
            let c2 = calls.clone();
            let d = Daemon::default().with_consent(Consent::Allow).with_starter(Arc::new(move |_, _| {
                c2.fetch_add(1, Ordering::SeqCst);
                std::thread::sleep(delay);
                Ok(Box::new(fake.clone()) as Box<dyn Running>)
            }));
            (d, calls)
        };
        let gave_up = |r: &Value| r["error"]["code"] == NOBODY_WAITS;
        // read after its deadline (the service was stopped meanwhile): refused, nothing started
        let (d, calls) = daemon(Duration::ZERO);
        let r = call(&d, "record.start", params(Some(now_ms().saturating_sub(1))));
        assert!(gave_up(&r), "{r}");
        assert_eq!(calls.load(Ordering::SeqCst), 0, "nothing was started");
        assert_eq!(call(&d, "record.status", json!({}))["result"]["recording"], false);
        // its deadline passes during the slow start: undone, never published
        let (d, calls) = daemon(Duration::from_millis(400));
        let r = call(&d, "record.start", params(Some(now_ms() + 150)));
        assert!(gave_up(&r), "{r}");
        assert_eq!((calls.load(Ordering::SeqCst), cancels.load(Ordering::SeqCst)), (1, 1), "started, then undone");
        assert_eq!(call(&d, "record.status", json!({}))["result"]["recording"], false);
        // its program closed the connection before the service read it: refused, nothing started
        let (d, calls) = daemon(Duration::ZERO);
        let (gone, peer) = conn(1, my_uid());
        drop(peer);
        let r = call_from(&d, &gone, "record.start", params(None));
        assert!(gave_up(&r), "{r}");
        assert_eq!(calls.load(Ordering::SeqCst), 0);
        // a deadline still ahead (and a connection open): recorded as always
        let (d, calls) = daemon(Duration::ZERO);
        let (here, _peer) = conn(2, my_uid());
        let r = call_from(&d, &here, "record.start", params(Some(now_ms() + 60_000)));
        assert!(r.get("result").is_some(), "{r}");
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        assert_eq!(call(&d, "record.status", json!({}))["result"]["recording"], true);
        let _ = call(&d, "record.stop", json!({}));
        assert!(call(&d, "record.start", json!({"deadline_ms": "soon"}))["error"]["code"] == -32602, "a deadline is a number");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn status_and_stop_answer_while_a_start_is_under_way() {
        let (stopped, cancels, published) = (Arc::new(AtomicUsize::new(0)), Arc::new(AtomicUsize::new(0)), Arc::new(AtomicBool::new(false)));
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
        assert!(!published.load(Ordering::SeqCst), "a cancelled start is never published (its replacement never in place)");
        assert_eq!(call(&d, "record.status", json!({}))["result"]["recording"], false);
    }

    /// A failed recording is finished on a thread of its own and never holds the place: the status says why and that
    /// it is being finished, a stop waits for it (a while) and says its final word (where what was recorded was kept),
    /// the event carries that word, and a new recording starts at once (round 34: the place held until it was finished,
    /// for good on a stuck disk).
    #[test]
    fn a_failed_recording_is_finished_without_holding_the_place() {
        let error = Arc::new(Mutex::new(None));
        let word = "Disco cheio: o que foi gravado ficou em /home/me/Videos/a · incompleta.mp4";
        let fake = Fake {
            path: "/home/me/Videos/a.mp4".into(),
            error: error.clone(),
            stop_error: Some(word.into()),
            stop_takes: Duration::from_millis(400),
            ..Fake::default()
        };
        let (d, log, out) = daemon_of(vec![fake, Fake { path: "/home/me/Videos/b.mp4".into(), ..Fake::default() }]);
        assert!(call(&d, "record.start", start_params(Path::new("/home/me/Videos/a.mp4"))).get("error").is_none());
        *error.lock().unwrap() = Some("Disco cheio".into());
        (out.lock().unwrap().clone().unwrap())("Disco cheio".into());
        let st = call(&d, "record.status", json!({}));
        assert_eq!(st["result"]["error"], "Disco cheio", "the reason, not \"it ended elsewhere\": {st}");
        assert_eq!(st["result"]["finishing"], json!([{"path": "/home/me/Videos/a.mp4", "error": "Disco cheio"}]), "{st}");
        let t0 = Instant::now();
        let stop = call(&d, "record.stop", json!({}));
        assert_eq!(stop["error"]["message"], word, "the stop says the final word, not the first reason");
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
        assert_eq!(failed(), vec![word.to_string()], "the final word");
        let st = call(&d, "record.status", json!({}));
        assert_eq!((st["result"]["recording"].clone(), st["result"]["last_error"].clone()), (json!(false), json!(word)), "{st}");
        assert!(st["result"].get("finishing").is_none(), "{st}");
        // and while one that failed is still being finished, a new recording starts at once
        let error = Arc::new(Mutex::new(None));
        let slow = Fake { path: "/home/me/Videos/c.mp4".into(), error: error.clone(), stop_takes: Duration::from_secs(2), ..Fake::default() };
        let (d, _log, out) = daemon_of(vec![slow, Fake { path: "/home/me/Videos/d.mp4".into(), ..Fake::default() }]);
        assert!(call(&d, "record.start", start_params(Path::new("/home/me/Videos/c.mp4"))).get("error").is_none());
        *error.lock().unwrap() = Some("Disco cheio".into());
        (out.lock().unwrap().clone().unwrap())("Disco cheio".into());
        let t0 = Instant::now();
        let again = call(&d, "record.start", start_params(Path::new("/home/me/Videos/d.mp4")));
        assert!(again.get("result").is_some() && t0.elapsed() < Duration::from_secs(1), "a new one starts at once: {again}");
        let st = call(&d, "record.status", json!({}));
        assert_eq!(st["result"]["path"], "/home/me/Videos/d.mp4", "{st}");
        assert_eq!(st["result"]["finishing"][0]["path"], "/home/me/Videos/c.mp4", "{st}");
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

    /// A stop holds the place only while the capture halts (never the disk): the status says it is being stopped, a new
    /// recording and a second stop wait for that; then the file is finished on a thread of its own, listed in the
    /// status, the stop answers what it holds, and the daemon's end waits for it.
    #[test]
    fn a_stop_holds_the_place_only_while_the_capture_halts() {
        let stopped = Arc::new(AtomicUsize::new(0));
        let fake = Fake {
            path: "/x/a.mp4".into(),
            stopped: stopped.clone(),
            halt_takes: Duration::from_millis(500),
            stop_takes: Duration::from_millis(800),
            ..Fake::default()
        };
        let (d, log, _out) = daemon_of(vec![fake, Fake { path: "/x/b.mp4".into(), ..Fake::default() }]);
        assert!(call(&d, "record.start", start_params(Path::new("/x/a.mp4"))).get("error").is_none());
        let d2 = d.clone();
        let stopper = std::thread::spawn(move || call(&d2, "record.stop", json!({})));
        let end = Instant::now() + Duration::from_secs(2);
        while call(&d, "record.status", json!({}))["result"]["stopping"] != true && Instant::now() < end {
            std::thread::sleep(Duration::from_millis(5));
        }
        assert_eq!(call(&d, "record.status", json!({}))["result"]["stopping"], true);
        assert!(call(&d, "record.start", start_params(Path::new("/x/b.mp4")))["error"].is_object(), "a new one waits for the halt");
        let d3 = d.clone();
        let second = std::thread::spawn(move || call(&d3, "record.stop", json!({})));
        // the halt ended: the place is free while the file is finished
        let end = Instant::now() + Duration::from_secs(2);
        while call(&d, "record.status", json!({}))["result"]["stopping"] == true && Instant::now() < end {
            std::thread::sleep(Duration::from_millis(5));
        }
        let st = call(&d, "record.status", json!({}));
        assert_eq!(st["result"]["finishing"], json!([{"path": "/x/a.mp4"}]), "{st}");
        assert_eq!(st["result"].get("stopping"), None, "the place is free while the file is finished: {st}");
        // a new recording starts while the first stop still waits for its file
        assert!(call(&d, "record.start", start_params(Path::new("/x/b.mp4"))).get("result").is_some(), "the place is free");
        assert!(!stopper.is_finished(), "the first stop still waits for its file");
        assert_eq!(second.join().unwrap()["error"]["message"], tr("The recording was already being stopped"));
        let r = stopper.join().unwrap();
        assert_eq!((r["result"]["path"].clone(), r["result"]["duration_s"].clone()), (json!("/x/a.mp4"), json!(2.5)), "{r}");
        assert_eq!(stopped.load(Ordering::SeqCst), 1);
        assert!(log.lock().unwrap().iter().any(|e| matches!(e, Event::RecordingStopped { path, duration_ms: 2500 } if path == "/x/a.mp4")));
        assert!(call(&d, "record.status", json!({}))["result"].get("finishing").is_none());
        // the end waits for a file being finished
        let stopped = Arc::new(AtomicUsize::new(0));
        let fake = Fake { path: "/x/c.mp4".into(), stopped: stopped.clone(), stop_takes: Duration::from_millis(600), ..Fake::default() };
        let (d, _log, _out) = daemon_of(vec![fake]);
        assert!(call(&d, "record.start", start_params(Path::new("/x/c.mp4"))).get("error").is_none());
        let t0 = Instant::now();
        d.shutdown();
        assert_eq!(stopped.load(Ordering::SeqCst), 1, "the process waited for the file to be finished");
        assert!(t0.elapsed() < Duration::from_secs(3));
    }

    /// No call waits on a disk that does not finish anything (round 34: `record.stop` did not answer, and every start, on
    /// any disk, was refused "still being stopped" until the disk came back). With one recording's disk stuck: its stop
    /// answers within its bound that it is being finished; the status answers and lists it; a recording elsewhere, and
    /// another on the same disk (its limit is the writer's, docs/GRAVADOR-TEMPO.md item 5), start and stop at once; one
    /// that fails on the stuck disk frees the place at once too; when the disk comes back, the person is told the file
    /// really ended (with its length); and the daemon's end waits for what is still stuck only its bound.
    #[test]
    fn a_stuck_disk_never_holds_a_call() {
        let quick = Duration::from_secs(1);
        let bound = STOP_ANSWER_WAIT + Duration::from_secs(1);
        let (stuck_a, stuck_d) = (Arc::new(AtomicBool::new(true)), Arc::new(AtomicBool::new(true)));
        let error = Arc::new(Mutex::new(None));
        let fakes = vec![
            Fake { path: "/stuck/a.mp4".into(), stuck: Some(stuck_a.clone()), ..Fake::default() },
            Fake { path: "/other/b.mp4".into(), ..Fake::default() },
            Fake { path: "/stuck/c.mp4".into(), ..Fake::default() },
            Fake { path: "/stuck/d.mp4".into(), stuck: Some(stuck_d.clone()), error: error.clone(), ..Fake::default() },
            Fake { path: "/other/e.mp4".into(), ..Fake::default() },
        ];
        let (d, log, out) = daemon_of(fakes);
        let timed = |method: &str, params: Value, within: Duration| {
            let t0 = Instant::now();
            let r = call(&d, method, params);
            assert!(t0.elapsed() < within, "{method} took {:?}: {r}", t0.elapsed());
            r
        };
        assert!(timed("record.start", start_params(Path::new("/stuck/a.mp4")), quick).get("result").is_some());
        let stop = timed("record.stop", json!({}), bound);
        assert_eq!((stop["result"]["finishing"].clone(), stop["result"]["path"].clone()), (json!(true), json!("/stuck/a.mp4")), "{stop}");
        let st = timed("record.status", json!({}), quick);
        assert_eq!((st["result"]["recording"].clone(), st["result"]["finishing"].clone()), (json!(false), json!([{"path": "/stuck/a.mp4"}])));
        // elsewhere, and on the same disk
        for path in ["/other/b.mp4", "/stuck/c.mp4"] {
            assert!(timed("record.start", start_params(Path::new(path)), quick).get("result").is_some(), "{path}");
            let st = timed("record.status", json!({}), quick);
            assert_eq!((st["result"]["path"].clone(), st["result"]["finishing"][0]["path"].clone()), (json!(path), json!("/stuck/a.mp4")));
            let stop = timed("record.stop", json!({}), quick);
            assert_eq!(stop["result"]["path"], path, "{stop}");
        }
        // one that fails on the stuck disk
        assert!(timed("record.start", start_params(Path::new("/stuck/d.mp4")), quick).get("result").is_some());
        *error.lock().unwrap() = Some("Disco cheio".into());
        let t0 = Instant::now();
        (out.lock().unwrap().clone().unwrap())("Disco cheio".into());
        assert!(t0.elapsed() < quick, "the failure notice waited");
        let st = timed("record.status", json!({}), quick);
        assert_eq!(st["result"]["error"], "Disco cheio", "{st}");
        assert!(timed("record.start", start_params(Path::new("/other/e.mp4")), quick).get("result").is_some(), "a new one after a failure");
        assert!(timed("record.stop", json!({}), quick).get("result").is_some());
        // the disk comes back for the first: the person is told it really ended, with its length
        stuck_a.store(false, Ordering::SeqCst);
        let end = Instant::now() + Duration::from_secs(5);
        let told = || log.lock().unwrap().iter().any(|e| matches!(e, Event::RecordingStopped { path, duration_ms: 2500 } if path == "/stuck/a.mp4"));
        while !told() && Instant::now() < end {
            std::thread::sleep(Duration::from_millis(5));
        }
        assert!(told(), "{:?}", log.lock().unwrap());
        let st = timed("record.status", json!({}), quick);
        assert_eq!(st["result"]["finishing"], json!([{"path": "/stuck/d.mp4", "error": "Disco cheio"}]), "{st}");
        // the end waits for what is still stuck only its bound (it stays for the recovery)
        let mut d = Arc::try_unwrap(d).ok().expect("one owner");
        d.shutdown_wait = Some(Duration::from_millis(500));
        let t0 = Instant::now();
        d.shutdown();
        assert!(t0.elapsed() < Duration::from_secs(2), "the end waited {:?}", t0.elapsed());
        stuck_d.store(false, Ordering::SeqCst);
    }

    /// A replay buffer's copy for a fake recording: two seconds of frames, its clip in `dir`.
    fn a_replay(dir: &Path) -> (cast_mux::Config, Vec<crate::replay::Sample>, PathBuf) {
        const PARAMS: &[u8] =
            &[0, 0, 0, 1, 0x67, 0x64, 0x00, 0x28, 0xac, 0xd9, 0x40, 0x78, 0x02, 0x27, 0xe5, 0x84, 0, 0, 0, 1, 0x68, 0xeb, 0xe3, 0xcb, 0x22, 0xc0];
        let video =
            cast_mux::VideoTrack { codec: cast_core::VideoCodec::H264, width: 640, height: 360, config: cast_mux::avc::avcc(PARAMS).unwrap() };
        let config = cast_mux::Config { video: Some(video), audio: vec![], fragment_ns: 2_000_000_000, sync: false };
        let samples = (0..60u64)
            .map(|i| crate::replay::Sample::Video {
                data: vec![0, 0, 0, 4, if i == 0 { 0x65 } else { 0x41 }, 1, 2, 3],
                pts_ns: i * 33_333_333,
                key: i == 0,
            })
            .collect();
        (config, samples, dir.join("a · replay 00-00-02.mp4"))
    }

    /// No call waits on the recorder or the disk while another one is under way (round 35: with the disk stuck, a
    /// replay held the daemon's lock 5 s waiting for the mux, said "the buffer is empty", and status, mark and stop
    /// waited behind it). With a clip's disk stuck: the replay answers within its bound that the clip is being finished
    /// (listed as such); a status, a mark, a stop and a start elsewhere asked meanwhile answer within theirs; a mark
    /// whose save waits on its disk holds no other call; and when the disk comes back, `replay_saved` says the clip
    /// ended, with its length.
    #[test]
    fn no_call_waits_behind_a_replay_or_a_mark_on_a_stuck_disk() {
        let quick = Duration::from_millis(500);
        let dir = cast_core::testing::path("cast-rpc-replay");
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let replay = a_replay(&dir);
        let clip = replay.2.display().to_string();
        let fakes = vec![
            Fake { path: dir.join("a.mp4").display().to_string(), replay: Some(replay), mark_takes: Duration::from_millis(1500), ..Fake::default() },
            Fake { path: "/other/b.mp4".into(), ..Fake::default() },
        ];
        let (d, log, _out) = daemon_of(fakes);
        let mut d = Arc::try_unwrap(d).ok().expect("one owner");
        let stuck = Arc::new(AtomicBool::new(true));
        d.clip_stuck = Some(stuck.clone());
        let d = Arc::new(d);
        let timed = |d: &Arc<Daemon>, method: &str, params: Value, within: Duration| {
            let t0 = Instant::now();
            let r = call(d, method, params);
            assert!(t0.elapsed() < within, "{method} took {:?}: {r}", t0.elapsed());
            r
        };
        assert!(timed(&d, "record.start", start_params(&dir.join("a.mp4")), quick).get("result").is_some());
        // a mark whose save waits on its disk: nothing waits behind it
        let d2 = d.clone();
        let marking = std::thread::spawn(move || call(&d2, "record.mark", json!({"label": "x"})));
        std::thread::sleep(Duration::from_millis(200));
        assert_eq!(timed(&d, "record.status", json!({}), quick)["result"]["path"], dir.join("a.mp4").display().to_string());
        assert_eq!(marking.join().unwrap()["result"]["label"], "x");
        // a replay on the stuck disk, and every other call while it is under way
        let d3 = d.clone();
        let replaying = std::thread::spawn(move || {
            let t0 = Instant::now();
            (call(&d3, "record.replay", json!({})), t0.elapsed())
        });
        std::thread::sleep(Duration::from_millis(300));
        let st = timed(&d, "record.status", json!({}), quick);
        let listed = &st["result"]["finishing"][0];
        assert_eq!((listed["path"].clone(), listed["clip"].clone()), (json!(clip), json!(true)), "{st}");
        assert!(listed["id"].is_u64(), "{st}");
        assert!(timed(&d, "record.mark", json!({"label": "y"}), Duration::from_secs(2)).get("result").is_some());
        assert!(timed(&d, "record.stop", json!({}), quick).get("result").is_some(), "the stop waits for nothing of the clip");
        assert!(timed(&d, "record.start", start_params(Path::new("/other/b.mp4")), quick).get("result").is_some());
        let (r, took) = replaying.join().unwrap();
        assert!(took < STOP_ANSWER_WAIT + Duration::from_secs(1), "the replay took {took:?}");
        assert_eq!((r["result"]["finishing"].clone(), r["result"]["path"].clone()), (json!(true), json!(clip)), "said truly: being finished: {r}");
        // the disk comes back: the clip is told saved, with its length, and leaves the list (its end is the disk's: a
        // loaded machine may take a while, never a call's answer)
        stuck.store(false, Ordering::SeqCst);
        let end = Instant::now() + Duration::from_secs(30);
        let saved =
            || log.lock().unwrap().iter().any(|e| matches!(e, Event::ReplaySaved { path, duration_ms, .. } if *path == clip && *duration_ms >= 1900));
        while !saved() && Instant::now() < end {
            std::thread::sleep(Duration::from_millis(5));
        }
        assert!(saved(), "{:?}", log.lock().unwrap());
        let st = call(&d, "record.status", json!({}));
        assert!(st["result"].get("finishing").is_none());
        // and the status says it too (a window that did not hear the event learns it there, never from the file)
        let said = &st["result"]["clips"][0];
        assert_eq!((said["path"].clone(), said["saved"].clone()), (json!(clip), json!(true)), "{st}");
        assert!(cast_mux::inspect::inspect_file(Path::new(&clip)).is_ok_and(|i| !i.is_unfinished()), "the clip finished");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Nothing reachable with the daemon's lock held touches the filesystem (round 36: a replay looked whether its clip's
    /// name was taken, with the lock held, and with the disk's metadata stalled every call waited 6 s behind it). Every
    /// call into these recordings looks at their folder first (as a real one may, at its disk); a seccomp filter on the
    /// threads of this test sees every filesystem syscall, and one made with the lock held fails it. Each way through
    /// the daemon goes: start, status, mark, pause, resume, replay, a start over a recording that failed, a failure
    /// from the writer, stop, and the end.
    #[test]
    fn nothing_touches_the_disk_with_the_daemons_lock_held() {
        let dir = cast_core::testing::path("cast-rpc-lockwatch");
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let d2 = dir.clone();
        let (seen, under_lock) = std::thread::spawn(move || {
            let dir = d2;
            let w = crate::lockwatch::watch_this_thread().expect("seccomp's user notification (the test needs it)");
            let error = Arc::new(Mutex::new(None));
            let fake = |name: &str| Fake { path: dir.join(name).display().to_string(), touches: Some(dir.clone()), ..Fake::default() };
            let fakes =
                vec![Fake { replay: Some(a_replay(&dir)), error: error.clone(), ..fake("a.mp4") }, fake("b.mp4"), fake("c.mp4"), fake("e.mp4")];
            let (d, log, out) = daemon_of(fakes);
            // the watch sees what is done with the lock held
            {
                let _held = d.core.slot.lock();
                let _ = std::fs::metadata(&dir);
            }
            assert!(!w.under_lock.lock().unwrap().is_empty(), "the watch sees a call made with the lock held");
            w.under_lock.lock().unwrap().clear();
            let ok = |method: &str, params: Value| {
                let r = call(&d, method, params);
                assert!(r.get("result").is_some(), "{method}: {r}");
                r
            };
            ok("record.start", start_params(&dir.join("a.mp4")));
            ok("record.status", json!({}));
            ok("record.mark", json!({"label": "x"}));
            ok("record.pause", json!({}));
            ok("record.resume", json!({}));
            assert!(ok("record.replay", json!({}))["result"]["bytes"].as_u64().is_some_and(|b| b > 0));
            // it failed: a new start takes its place
            *error.lock().unwrap() = Some("Disco cheio".into());
            ok("record.start", start_params(&dir.join("b.mp4")));
            ok("record.stop", json!({}));
            // a failure told by the writer
            ok("record.start", start_params(&dir.join("c.mp4")));
            let notify = out.lock().unwrap().clone().unwrap();
            notify("Disco cheio".into());
            ok("record.status", json!({}));
            // the end, with one running
            ok("record.start", start_params(&dir.join("e.mp4")));
            d.shutdown();
            assert!(log.lock().unwrap().iter().any(|e| matches!(e, Event::ReplaySaved { .. })));
            let under_lock = w.under_lock.lock().unwrap().clone();
            (w.seen.load(Ordering::Relaxed), under_lock)
        })
        .join()
        .unwrap();
        assert!(seen > 20, "the watch saw the recordings' filesystem calls ({seen})");
        assert!(under_lock.is_empty(), "filesystem syscalls (number, thread) with the daemon's lock held: {under_lock:?}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Every filesystem syscall stalled (a disk that does not answer, its metadata too: the critic's round-36 shim):
    /// a replay says at its bound that its clip is being finished, a stop says so of its file, and a status and a mark
    /// asked meanwhile answer at once; when the disk comes back both end and are told.
    #[test]
    fn every_call_keeps_its_bound_with_every_filesystem_call_stalled() {
        let dir = cast_core::testing::path("cast-rpc-stalled");
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let d2 = dir.clone();
        std::thread::spawn(move || {
            let dir = d2;
            let w = crate::lockwatch::watch_this_thread().expect("seccomp's user notification (the test needs it)");
            let path = dir.join("a.mp4");
            let fake =
                Fake { path: path.display().to_string(), touches: Some(dir.clone()), quiet: true, replay: Some(a_replay(&dir)), ..Fake::default() };
            let (d, log, _out) = daemon_of(vec![fake]);
            assert!(call(&d, "record.start", start_params(&path)).get("result").is_some());
            w.stuck.store(true, Ordering::Release);
            let timed = |method: &str, within: Duration| {
                let t0 = Instant::now();
                let r = call(&d, method, json!({}));
                assert!(t0.elapsed() < within, "{method} took {:?}: {r}", t0.elapsed());
                r
            };
            let d3 = d.clone();
            let replaying = std::thread::spawn(move || {
                let t0 = Instant::now();
                (call(&d3, "record.replay", json!({})), t0.elapsed())
            });
            std::thread::sleep(Duration::from_millis(300));
            let quick = Duration::from_millis(300);
            let st = timed("record.status", quick);
            assert_eq!(st["result"]["finishing"][0]["clip"], true, "{st}");
            assert!(timed("record.mark", quick).get("result").is_some());
            let stop = timed("record.stop", STOP_ANSWER_WAIT + Duration::from_secs(1));
            assert_eq!(stop["result"]["finishing"], true, "{stop}");
            assert!(timed("record.status", quick).get("result").is_some());
            let (r, took) = replaying.join().unwrap();
            assert!(took < STOP_ANSWER_WAIT + Duration::from_secs(1), "the replay took {took:?}: {r}");
            assert_eq!(r["result"]["finishing"], true, "{r}");
            // the disk comes back
            w.stuck.store(false, Ordering::Release);
            let end = Instant::now() + Duration::from_secs(10);
            let told = || {
                let log = log.lock().unwrap();
                log.iter().any(|e| matches!(e, Event::ReplaySaved { .. })) && log.iter().any(|e| matches!(e, Event::RecordingStopped { .. }))
            };
            while !told() && Instant::now() < end {
                std::thread::sleep(Duration::from_millis(10));
            }
            assert!(told(), "{:?}", log.lock().unwrap());
        })
        .join()
        .unwrap();
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Clips asked in the same second never collide (round 36: the second one failed "File exists (os error 17)", and
    /// its name was told both failed and saved): each goes by a name of its own, made exclusively; a file already at
    /// the name is never touched; each end is told once, by that name, and never two of one name.
    #[test]
    fn clips_in_the_same_second_each_go_by_a_name_of_their_own() {
        let dir = cast_core::testing::path("cast-rpc-same-second");
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let replay = a_replay(&dir);
        let meant = replay.2.clone();
        std::fs::write(&meant, b"someone's").unwrap();
        let fake = Fake { path: dir.join("a.mp4").display().to_string(), replay: Some(replay), ..Fake::default() };
        let (d, log, _out) = daemon_of(vec![fake]);
        assert!(call(&d, "record.start", start_params(&dir.join("a.mp4"))).get("result").is_some());
        // one after the other, then three at once (the copy names the same second each time)
        let mut answers: Vec<Value> = (0..2).map(|_| call(&d, "record.replay", json!({}))).collect();
        let at_once: Vec<_> = (0..3)
            .map(|_| {
                let d = d.clone();
                std::thread::spawn(move || call(&d, "record.replay", json!({})))
            })
            .collect();
        answers.extend(at_once.into_iter().map(|t| t.join().unwrap()));
        let paths: Vec<String> = answers.iter().map(|r| r["result"]["path"].as_str().unwrap_or_else(|| panic!("{r}")).to_string()).collect();
        let distinct: std::collections::HashSet<&String> = paths.iter().collect();
        assert_eq!(distinct.len(), 5, "{paths:?}");
        assert!(!distinct.contains(&meant.display().to_string()), "the file already there is not the clip's");
        assert_eq!(std::fs::read(&meant).unwrap(), b"someone's", "never touched");
        for p in &paths {
            assert!(cast_mux::inspect::inspect_file(Path::new(p)).is_ok_and(|i| !i.is_unfinished()), "{p}");
        }
        let log = log.lock().unwrap();
        let told: Vec<&String> = log
            .iter()
            .filter_map(|e| match e {
                Event::ReplaySaved { path, .. } | Event::ReplayFailed { path, .. } => Some(path),
                _ => None,
            })
            .collect();
        assert!(!log.iter().any(|e| matches!(e, Event::ReplayFailed { .. })), "{log:?}");
        assert_eq!(told.len(), 5, "{told:?}");
        assert_eq!(told.iter().collect::<std::collections::HashSet<_>>().len(), 5, "never two ends of one name: {told:?}");
        drop(log);
        // ended: their names are free again (round 37: the set only grew); the files keep them taken on disk
        assert!(lock(&d.core.clip_names).is_empty(), "{:?}", lock(&d.core.clip_names));
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Clip ids are not the same in two daemons (round 38: each counted from 0, the first clip of each was 2, and the
    /// window took a new daemon's clip for the earlier one's, saved): two daemons, one clip each, two ids (exact in any
    /// JSON); a clip that fails names its id in the error reply, and its `replay_failed` the same.
    #[test]
    fn clip_ids_are_never_the_same_in_two_daemons() {
        let dir = cast_core::testing::path("cast-rpc-two-daemons");
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let ids: Vec<u64> = (0..2)
            .map(|_| {
                let fake = Fake { path: dir.join("a.mp4").display().to_string(), replay: Some(a_replay(&dir)), ..Fake::default() };
                let (d, _log, _out) = daemon_of(vec![fake]);
                assert!(call(&d, "record.start", start_params(&dir.join("a.mp4"))).get("result").is_some());
                let r = call(&d, "record.replay", json!({}));
                r["result"]["id"].as_u64().unwrap_or_else(|| panic!("{r}"))
            })
            .collect();
        assert_ne!(ids[0], ids[1], "{ids:?}");
        assert!(ids.iter().all(|id| *id < 1 << 53), "{ids:?}");
        // a clip that fails: its id in the error reply, and in its event
        let gone = dir.join("not-there");
        let (config, samples, _) = a_replay(&gone);
        let fake = Fake { path: gone.join("a.mp4").display().to_string(), replay: Some((config, samples, gone.join("c.mp4"))), ..Fake::default() };
        let (d, log, _out) = daemon_of(vec![fake]);
        assert!(call(&d, "record.start", start_params(&gone.join("a.mp4"))).get("result").is_some());
        let r = call(&d, "record.replay", json!({}));
        let id = r["error"]["data"]["id"].as_u64().unwrap_or_else(|| panic!("{r}"));
        assert!(!r["error"]["message"].as_str().unwrap().contains('\u{1}'), "{r}");
        assert!(log.lock().unwrap().iter().any(|e| matches!(e, Event::ReplayFailed { clip, .. } if *clip == id)));
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A clip's events carry its id on the wire, as the window reads them (round 37: the id is what names the clip).
    #[test]
    fn a_clips_events_carry_its_id() {
        let saved = event_json(&Event::ReplaySaved { clip: 7, path: "/v/a · replay (2).mp4".into(), duration_ms: 6000 });
        assert_eq!(
            (saved["type"].clone(), saved["id"].clone(), saved["path"].clone()),
            (json!("replay_saved"), json!(7), json!("/v/a · replay (2).mp4"))
        );
        assert_eq!(saved["duration_s"], json!(6.0));
        let failed = event_json(&Event::ReplayFailed { clip: 8, path: "/v/b.mp4".into(), error: "x".into() });
        assert_eq!((failed["type"].clone(), failed["id"].clone(), failed["error"].clone()), (json!("replay_failed"), json!(8), json!("x")));
    }

    /// A clip is named by its id, whatever name it ends up with (round 37: the answer named it by the name it was to
    /// have, it was renamed on its thread, and the window, matching by path, never heard how it ended): the answer, the
    /// list of what is being finished, the event and the status's list of ends all carry the same id; the path is only
    /// where it is, or is to be.
    #[test]
    fn a_clip_is_named_by_its_id_whatever_name_it_ends_up_with() {
        let dir = cast_core::testing::path("cast-rpc-clip-id");
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let replay = a_replay(&dir);
        let meant = replay.2.clone();
        std::fs::write(&meant, b"someone's").unwrap();
        let names: Vec<PathBuf> = crate::replay::names(&meant).take(3).collect();
        let fake = Fake { path: dir.join("a.mp4").display().to_string(), replay: Some(replay), ..Fake::default() };
        let (d, log, _out) = daemon_of(vec![fake]);
        let mut d = Arc::try_unwrap(d).ok().expect("one owner");
        let stuck = Arc::new(AtomicBool::new(true));
        d.clip_stuck = Some(stuck.clone());
        let d = Arc::new(d);
        assert!(call(&d, "record.start", start_params(&dir.join("a.mp4"))).get("result").is_some());
        lock(&d.core.clip_names).insert(names[1].clone(), u64::MAX);
        let r = call(&d, "record.replay", json!({}));
        let id = r["result"]["id"].as_u64().unwrap_or_else(|| panic!("{r}"));
        assert_eq!((r["result"]["finishing"].clone(), r["result"]["path"].clone()), (json!(true), json!(meant.display().to_string())), "{r}");
        let st = call(&d, "record.status", json!({}));
        assert_eq!(st["result"]["finishing"][0]["id"], json!(id), "{st}");
        stuck.store(false, Ordering::SeqCst);
        let end = Instant::now() + Duration::from_secs(30);
        let told = || {
            log.lock().unwrap().iter().find_map(|e| match e {
                Event::ReplaySaved { clip, path, .. } if *clip == id => Some(path.clone()),
                _ => None,
            })
        };
        while told().is_none() && Instant::now() < end {
            std::thread::sleep(Duration::from_millis(10));
        }
        assert_eq!(told(), Some(names[2].display().to_string()), "told by its id, at the name it ended up with");
        let said = call(&d, "record.status", json!({}))["result"]["clips"][0].clone();
        assert_eq!(
            (said["id"].clone(), said["path"].clone(), said["saved"].clone()),
            (json!(id), json!(names[2].display().to_string()), json!(true))
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A name another clip of this service holds (asked, its file not made yet) is never taken by the next one, even
    /// when that one moves on from a name taken on disk: two clips never go by one name, in the list or in the events.
    #[test]
    fn a_name_another_clip_holds_is_never_taken() {
        let dir = cast_core::testing::path("cast-rpc-held-name");
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let replay = a_replay(&dir);
        let meant = replay.2.clone();
        std::fs::write(&meant, b"someone's").unwrap();
        let names: Vec<PathBuf> = crate::replay::names(&meant).take(3).collect();
        let fake = Fake { path: dir.join("a.mp4").display().to_string(), replay: Some(replay), ..Fake::default() };
        let (d, _log, _out) = daemon_of(vec![fake]);
        assert!(call(&d, "record.start", start_params(&dir.join("a.mp4"))).get("result").is_some());
        // another clip holds the second name
        lock(&d.core.clip_names).insert(names[1].clone(), u64::MAX);
        let r = call(&d, "record.replay", json!({}));
        assert_eq!(r["result"]["path"], json!(names[2].display().to_string()), "{r}");
        assert!(!names[1].exists(), "the held name is not taken");
        assert_eq!(std::fs::read(&meant).unwrap(), b"someone's");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A clip that cannot be written is said so: in the answer, in `replay_failed`, and in the status's list of how the
    /// last clips ended (round 36: the window judged the file, and said "Saved" of one the service said was not).
    #[test]
    fn a_clip_that_fails_is_said_so_in_the_status_too() {
        let gone = cast_core::testing::path("cast-rpc-no-folder").join("x");
        let (config, samples, _) = a_replay(&gone);
        let path = gone.join("a · replay 00-00-02.mp4");
        let fake = Fake { path: gone.join("a.mp4").display().to_string(), replay: Some((config, samples, path.clone())), ..Fake::default() };
        let (d, log, _out) = daemon_of(vec![fake]);
        assert!(call(&d, "record.start", start_params(&gone.join("a.mp4"))).get("result").is_some());
        let r = call(&d, "record.replay", json!({}));
        assert!(r["error"]["message"].as_str().is_some_and(|m| m.starts_with(tr("The clip could not be saved"))), "{r}");
        let shown = path.display().to_string();
        assert!(log.lock().unwrap().iter().any(|e| matches!(e, Event::ReplayFailed { path, .. } if *path == shown)), "{:?}", log.lock().unwrap());
        let st = call(&d, "record.status", json!({}));
        let said = &st["result"]["clips"][0];
        assert_eq!((said["path"].clone(), said["saved"].clone()), (json!(shown), json!(false)), "{st}");
        assert!(said["error"].as_str().is_some_and(|e| !e.is_empty()));
        // said in plain words everywhere (round 36: "No such file or directory (os error 2)"): the folder's own rule says
        // which folder is missing
        let plain = trf("The folder {path} does not exist", &[("path", gone.display().to_string())]);
        let error_of = |e: &Event| match e {
            Event::ReplayFailed { error, .. } => Some(error.clone()),
            _ => None,
        };
        let told = log.lock().unwrap().iter().find_map(error_of).unwrap();
        for text in [r["error"]["message"].as_str().unwrap().to_string(), said["error"].as_str().unwrap().to_string(), told] {
            assert!(text.contains(&plain) && !text.contains("os error"), "{text}");
        }
        // a clip that failed frees its name too
        assert!(lock(&d.core.clip_names).is_empty(), "{:?}", lock(&d.core.clip_names));
    }

    /// With no thread to finish a clip on, it is told as a clip that failed: `replay_failed`, never `recording_stopped`
    /// (round 36); and a recording stopped with none is told as a recording that failed.
    #[test]
    fn with_no_thread_to_finish_on_each_is_told_as_what_it_is() {
        let dir = cast_core::testing::path("cast-rpc-no-thread");
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let replay = a_replay(&dir);
        let clip = replay.2.display().to_string();
        let fake = Fake { path: dir.join("a.mp4").display().to_string(), replay: Some(replay), ..Fake::default() };
        let (d, log, _out) = daemon_of(vec![fake]);
        assert!(call(&d, "record.start", start_params(&dir.join("a.mp4"))).get("result").is_some());
        NO_FINISHER.with(|n| n.set(true));
        let r = call(&d, "record.replay", json!({}));
        assert!(r["error"]["message"].as_str().is_some_and(|m| m.starts_with(tr("The clip could not be saved"))), "{r}");
        let stop = call(&d, "record.stop", json!({}));
        NO_FINISHER.with(|n| n.set(false));
        assert!(stop.get("error").is_some(), "{stop}");
        let log = log.lock().unwrap();
        assert!(log.iter().any(|e| matches!(e, Event::ReplayFailed { path, .. } if *path == clip)), "{log:?}");
        assert!(!log.iter().any(|e| matches!(e, Event::RecordingStopped { path, .. } if *path == clip)), "{log:?}");
        assert!(log.iter().any(|e| matches!(e, Event::RecordingFailed { .. })), "{log:?}");
        drop(log);
        assert_eq!(call(&d, "record.status", json!({}))["result"]["clips"][0]["saved"], false);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A stopped recording whose file cannot be finished in the end is told as failed (round 35: no test said so).
    #[test]
    fn a_stopped_file_whose_end_fails_is_told_failed() {
        let fake = Fake { path: "/x/a.mp4".into(), stop_error: Some("Disco cheio".into()), ..Fake::default() };
        let (d, log, _out) = daemon_of(vec![fake]);
        assert!(call(&d, "record.start", start_params(Path::new("/x/a.mp4"))).get("error").is_none());
        let stop = call(&d, "record.stop", json!({}));
        assert_eq!(stop["error"]["message"], "Disco cheio", "{stop}");
        let told =
            log.lock().unwrap().iter().any(|e| matches!(e, Event::RecordingFailed { path, error } if path == "/x/a.mp4" && error == "Disco cheio"));
        assert!(told, "{:?}", log.lock().unwrap());
        assert!(!log.lock().unwrap().iter().any(|e| matches!(e, Event::RecordingStopped { .. })), "never said stopped");
    }

    /// A mark whose markers cannot be saved says so (round 35: no test said so).
    #[test]
    fn a_mark_that_cannot_be_saved_says_so() {
        let fake = Fake { path: "/x/a.mp4".into(), mark_fails: Some("Os marcadores não foram salvos: disco cheio".into()), ..Fake::default() };
        let (d, _log, _out) = daemon_of(vec![fake]);
        assert!(call(&d, "record.start", start_params(Path::new("/x/a.mp4"))).get("error").is_none());
        let r = call(&d, "record.mark", json!({"label": "x"}));
        assert_eq!(r["error"]["message"], "Os marcadores não foram salvos: disco cheio", "{r}");
    }

    /// The event goes out while the finish is still listed (a SIGTERM waiting on what is being finished sees it
    /// delivered), and the daemon's end waits for the answers being written.
    #[test]
    fn the_event_goes_out_before_the_finish_leaves_the_list() {
        let seen: Arc<Mutex<Vec<(String, bool)>>> = Arc::default();
        let weak: Arc<std::sync::OnceLock<std::sync::Weak<Daemon>>> = Arc::default();
        let (seen2, weak2) = (seen.clone(), weak.clone());
        let published = Arc::new(AtomicBool::new(false));
        let fake = Arc::new(Mutex::new(Some(Fake { path: "/x/a.mp4".into(), published: published.clone(), ..Fake::default() })));
        let d = Arc::new(
            Daemon::default()
                .with_consent(Consent::Allow)
                .with_hook(Box::new(move |e| {
                    let held = weak2.get().and_then(std::sync::Weak::upgrade).is_some_and(|d| !lock(&d.core.finishing).is_empty());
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
        assert!(published.load(Ordering::SeqCst), "a started recording is published (its replacement may take the place)");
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

    /// After a recording failed, the status keeps saying why (and where what was recorded is) until the next start: a
    /// client that only polls `record.status` learns it.
    #[test]
    fn the_status_keeps_the_last_failure_until_the_next_start() {
        let notify_out: Arc<Mutex<Option<FailNotify>>> = Arc::default();
        let n2 = notify_out.clone();
        let first = Arc::new(AtomicBool::new(true));
        let d = Daemon::default().with_consent(Consent::Allow).with_starter(Arc::new(move |_, notify| {
            *n2.lock().unwrap() = Some(notify);
            let failing = first.swap(false, Ordering::SeqCst);
            let stop_error = failing.then(|| "Disco cheio: o que foi gravado está em /x/a.mp4".to_string());
            Ok(Box::new(Fake { path: "/x/a.mp4".into(), stop_error, ..Fake::default() }) as Box<dyn Running>)
        }));
        assert!(call(&d, "record.start", start_params(Path::new("/x/a.mp4"))).get("error").is_none());
        let fail = notify_out.lock().unwrap().take().unwrap();
        fail("Disco cheio".into());
        let until = Instant::now() + Duration::from_secs(20);
        let st = loop {
            let st = call(&d, "record.status", json!({}))["result"].clone();
            if st == json!({"recording": false}) || st.get("last_error").is_some() || Instant::now() > until {
                break st;
            }
            std::thread::sleep(Duration::from_millis(5));
        };
        assert_eq!(st["recording"], false, "{st}");
        assert!(st["last_error"].as_str().is_some_and(|e| e.contains("/x/a.mp4")), "the final word, with where: {st}");
        assert_eq!(call(&d, "record.status", json!({}))["result"], st, "and it stays");
        // the next start: the old failure is no longer said (what the stopped recording covered is, see `last`)
        assert!(call(&d, "record.start", start_params(Path::new("/x/a.mp4"))).get("error").is_none());
        assert!(call(&d, "record.stop", json!({})).get("error").is_none());
        let mut st = call(&d, "record.status", json!({}))["result"].clone();
        assert_eq!(st["last"]["path"], "/x/a.mp4", "{st}");
        st.as_object_mut().unwrap().remove("last");
        assert_eq!(st, json!({"recording": false}));
    }

    /// The daemon's end waits for an answer being written over a real connection: the stop's caller hears how it ended
    /// before the process goes. Nothing is timed: the end is asked for once the stop is under way, and when it returns
    /// the answer is in the caller's socket already (read without waiting).
    #[test]
    fn the_end_waits_for_the_answer_on_the_wire() {
        use std::io::Write as _;
        // (a short name: the socket's path must fit in sun_path under any temporary folder)
        let dir = scratch("wire");
        let sock = dir.join("kalango").join("cast.sock");
        let stopped = Arc::new(AtomicUsize::new(0));
        let fake = Fake { path: "/x/a.mp4".into(), stopped: stopped.clone(), stop_takes: Duration::from_millis(100), ..Fake::default() };
        let (d, _log) = slow_daemon(Duration::ZERO, fake, Arc::default());
        let mut d = Arc::try_unwrap(d).ok().expect("one owner");
        // the answer goes out well after the stop ended (a slow write): the end waits for it all the same
        d.answer_delay = Duration::from_millis(300);
        let d = Arc::new(d);
        assert!(call(&d, "record.start", start_params(Path::new("/x/a.mp4"))).get("error").is_none());
        // the daemon's own socket (each piece of a request says who sent it, from the first byte)
        let listener = bind(&sock).unwrap();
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

    /// A panic while a failed recording is finished takes it off the list and still tells the person why it failed.
    #[test]
    fn a_panic_while_finishing_still_ends_the_finish() {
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
        let d = d
            .with_limits(Limits { ttl, prompt_gap: Duration::ZERO, read_time: Duration::ZERO, deny_backoff: Duration::ZERO, ..Limits::default() })
            .with_starter(Arc::new(move |_, _| {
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
            cameras: vec![],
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
        // not left starting; to whoever asked, its failed start is its newest error
        assert_eq!(call(&d, "record.status", json!({}))["result"], json!({"recording": false, "last_error": tr("The start failed unexpectedly")}));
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
            cameras: vec![],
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
        let t = describe_with(&o, Some(("org.mozilla.firefox", "Bank \"login\"\u{202e}")), false, &Seen::default());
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
        poison(&d.core.slot.0);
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
        // the connection died with the panic; its slot is free for the next one (given back as its thread ends, a moment
        // after the connection closed: a connection made in between is told "too many" and closed, and is made again)
        let end = Instant::now() + Duration::from_secs(10);
        let reply = loop {
            let mut c = UnixStream::connect(&sock).unwrap();
            let sent = c.write_all(b"{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"record.status\"}\n");
            let mut line = String::new();
            let _ = c.set_read_timeout(Some(Duration::from_secs(5)));
            let got = sent.and_then(|_| BufReader::new(c).read_line(&mut line));
            let v: Value = serde_json::from_str(&line).unwrap_or(Value::Null);
            if got.is_ok() && v.get("result").is_some() {
                break v;
            }
            assert!(Instant::now() < end, "the slot never came back: {line:?}");
            std::thread::sleep(Duration::from_millis(20));
        };
        assert_eq!(reply["result"]["recording"], false);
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

    /// An area too small to show anything, past any screen, or not wholly on its monitor is refused with a reason
    /// before anybody is asked (it is never recorded as the whole monitor: the capture also fails closed, see
    /// `recorder`'s test); an area wholly on its monitor is asked about as before.
    #[test]
    fn a_tiny_or_off_screen_area_alone_is_refused_before_anything_is_asked() {
        let area = |x: u32, y: u32, w: u32, h: u32| json!({"kind": "area", "connector": "DP-1", "x": x, "y": y, "width": w, "height": h});
        let path = "/home/me/Videos/a.mp4";
        for tiny in [area(0, 0, 1, 1), area(0, 0, 0, 0), area(10, 10, 15, 300), area(u32::MAX, 0, 16, 16)] {
            let e = parse_start(&json!({"source": tiny, "path": path})).unwrap_err();
            assert_eq!(e.0, -32602, "{tiny}: {e:?}");
        }
        let want = trf(
            "An area of the screen is at least {n}×{n} pixels (this one is {w}×{h})",
            &[("n", "16".into()), ("w", "1".into()), ("h", "1".into())],
        );
        assert_eq!(parse_start(&json!({"source": area(0, 0, 1, 1), "path": path})).unwrap_err().1, want);
        // with the monitor known (1920 × 1080): an area not wholly on it is refused, nobody asked
        let list: SourceList = Arc::new(|| {
            Ok(cast_capture::Sources {
                monitors: vec![cast_capture::screencast::Monitor {
                    connector: "DP-1".into(),
                    name: "Lab".into(),
                    width: 1920,
                    height: 1080,
                    refresh_hz: 60.0,
                    x: 0,
                    y: 0,
                    scale: 1.0,
                }],
                windows: vec![],
                cameras: Vec::new(),
            })
        });
        let (d, log) = daemon(Consent::Ask);
        let d = d.with_sources(list);
        for tiny in [area(0, 0, 1, 1), area(5000, 0, 640, 360)] {
            let r = call(&d, "record.start", json!({"source": tiny, "path": path}));
            assert_eq!(r["error"]["code"], -32602, "{r}");
        }
        for off in [area(5000, 0, 640, 360), area(1900, 0, 640, 360), area(0, 1000, 640, 360)] {
            let r = call(&d, "record.start", json!({"source": off.clone(), "path": path}));
            let want = trf(
                "The area {w}×{h} at {x},{y} is not on the monitor {name} ({mw}×{mh})",
                &[
                    ("w", off["width"].to_string()),
                    ("h", off["height"].to_string()),
                    ("x", off["x"].to_string()),
                    ("y", off["y"].to_string()),
                    ("name", quote_short("DP-1")),
                    ("mw", "1920".into()),
                    ("mh", "1080".into()),
                ],
            );
            assert_eq!(r["error"]["message"], json!(want), "{off}: {r}");
        }
        assert_eq!(log.lock().unwrap().iter().filter(|e| matches!(e, Event::ConsentRequested { .. })).count(), 0, "nobody was asked");
        let r = call(&d, "record.start", json!({"source": area(1280, 720, 640, 360), "path": path}));
        assert_eq!(r["error"]["code"], CONSENT_REQUIRED, "{r}");
    }

    #[test]
    fn sources_list_end_to_end_hides_titles_from_whoever_lacks_the_secret() {
        let list: SourceList = Arc::new(|| {
            Ok(cast_capture::Sources {
                monitors: vec![],
                windows: vec![cast_capture::screencast::Window { id: 3, title: "Bank".into(), app_id: "firefox".into() }],
                cameras: vec![],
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
        let text = describe_with(&o, Some((&huge, &huge)), false, &Seen::default());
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
        let lines: Vec<_> = text.lines().collect();
        assert!(!lines[..2].iter().any(|l| l.contains('…')), "nothing cut in mode or file");
        assert!(lines.last().unwrap().starts_with(&format!("{}: ", tr("Folder"))), "the folder last: {text}");
        assert!(!lines.last().unwrap().contains('…'), "the folder whole");
    }

    /// The longest description a request can make (a 4096-character folder of characters that need escaping, the
    /// longest window title and device names) fits in what the window lays out without cutting (its `MAX_WHAT_CHARS`,
    /// 12 000), and the source and the sounds come before the folder, so even a window that cut it would show them.
    #[test]
    fn the_longest_description_fits_the_window_and_the_folder_is_last() {
        let folder = format!("/{}", "\\".repeat(4000));
        let mut o = opts(json!({"source": {"kind": "window", "id": 3}}));
        o.path = PathBuf::from(format!("{folder}/{}.mp4", "\"".repeat(250)));
        o.mic = Some(AudioChoice::Named("\\".repeat(300)));
        o.desktop_audio = Some(AudioChoice::Named("\"".repeat(300)));
        o.iso_audio = true;
        o.replay_s = 120;
        let long = "\\".repeat(10_000);
        // and the longest program path (PATH_MAX, all needing escape) and pid
        let program = trf("pid {pid} · {exe}", &[("exe", quote_short(&"\\".repeat(4095))), ("pid", u32::MAX.to_string())]);
        let text = describe_request(&program, &o, Some((&long, &long)), false, &Seen::default());
        assert!(text.chars().count() < 12_000, "{} characters", text.chars().count());
        let labels: Vec<_> = text.lines().map(|l| l.split(": ").next().unwrap_or_default().to_string()).collect();
        let at = |label: &str| labels.iter().position(|l| l == label).unwrap_or_else(|| panic!("{label} missing: {labels:?}"));
        for label in [tr("Source"), tr("Desktop sound"), tr("Microphone"), tr("Video")] {
            assert!(at(label) < at(tr("Folder")), "{label} before the folder");
        }
        assert_eq!(at(tr("Folder")), labels.len() - 1);
        assert!(text.lines().last().unwrap().contains(&quote(&folder)), "the folder whole");
    }

    /// Only a window that is open can be asked for: a request for a window the compositor does not list (one that does
    /// not exist yet, as the next id) is refused before anyone is asked; an open one is described with its app and title.
    #[test]
    fn a_window_that_does_not_exist_cannot_be_asked_for() {
        let dir = scratch("no-window");
        let list: SourceList = Arc::new(|| {
            Ok(cast_capture::Sources {
                monitors: vec![],
                windows: vec![cast_capture::Window { id: 7, title: "Notes".into(), app_id: "editor".into() }],
                cameras: Vec::new(),
            })
        });
        let (d, log) = daemon(Consent::Ask);
        let d = d.with_sources(list);
        let window = |id: u64| json!({"source": {"kind": "window", "id": id}, "path": dir.join("w.mp4")});
        let r = start(&d, &window(8));
        assert_eq!(r["error"]["code"], -32602, "{r}");
        assert!(log.lock().unwrap().is_empty(), "nobody was asked");
        assert!(lock(&d.pending).is_none());
        assert_eq!(start(&d, &window(7))["error"]["code"], CONSENT_REQUIRED);
        match log.lock().unwrap().last() {
            Some(Event::ConsentRequested { what, .. }) => assert!(what.contains("\"editor\"") && what.contains("\"Notes\""), "{what}"),
            other => panic!("{other:?}"),
        }
        // a compositor that cannot be asked cannot say the window exists: refused too
        let (d, _) = daemon(Consent::Ask);
        assert_eq!(start(&d, &window(7))["error"]["code"], -32602);
        let _ = std::fs::remove_dir_all(&dir);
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
        // a scene's: each video source in a file of its own too, said with how many and each file
        assert!(!describe(&o).contains(tr("Each source in its own file (ISO)")), "one source: the recording is it");
        let r = cast_core::Rect { x: 0, y: 0, width: 640, height: 360 };
        let layers =
            [Source::Monitor { connector: "DP-1".into() }, Source::Camera { node: "c".into() }].map(|s| crate::scene::Layer::plain(s, r)).to_vec();
        o.scene = Some(crate::scene::Scene { width: 1920, height: 1080, layers });
        let text = describe(&o);
        assert!(text.contains(&trf("one per sound and one per video source ({n}), next to the file", &[("n", "2".into())])), "{text}");
        let files = text.lines().find(|l| l.starts_with(tr("Each source in its own file (ISO)"))).unwrap_or_else(|| panic!("{text}"));
        for (_, name, p) in o.video_isos().0 {
            let file = quote(&p.file_name().unwrap().to_string_lossy());
            assert!(files.contains(&trf("{format} in {file}", &[("format", name), ("file", file)])), "{files}");
        }
        o.iso_audio = false;
        assert!(!describe(&o).contains(tr("Each source in its own file (ISO)")), "ISO off: none");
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
            line("Desktop sound", tr("ON — the default device").into()),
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
        let limits = Limits {
            ttl: Duration::from_millis(150),
            prompt_gap: Duration::ZERO,
            read_time: Duration::ZERO,
            deny_backoff: Duration::ZERO,
            ..Limits::default()
        };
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
        let why = trf("The folder {path} is not yours: record into a folder you own (for example ~/Videos)", &[("path", "/usr".into())]);
        assert!(msg.ends_with(&why), "{msg}");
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
        c.write_all(format!("{ok}\n").as_bytes()).unwrap();
        assert_eq!(read_reply(&c)["result"]["recording"], false);
        // one byte more is refused (the service may close before the newline is taken: a broken pipe is that too)
        let long = format!("{{\"id\":1,\"method\":\"record.status\"{}}}", " ".repeat(64 - 32));
        assert_eq!(long.len(), 65);
        if let Err(e) = c.write_all(format!("{long}\n").as_bytes()) {
            assert_eq!(e.kind(), std::io::ErrorKind::BrokenPipe, "{e}");
        }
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
            // (still full: the service may have told it why and closed it before this write)
            if writeln!(d, r#"{{"id":1,"method":"record.status"}}"#).is_ok() && read_reply(&d).get("result").is_some() {
                break;
            }
            assert!(Instant::now() < end, "the slot was never freed");
            std::thread::sleep(Duration::from_millis(20));
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A connection that asks nothing for `idle` is closed (it frees its place); the window's registered one stays.
    /// One program holds at most `per_peer` connections; the next is told why and closed.
    #[test]
    fn idle_connections_are_closed_and_one_program_does_not_take_every_place() {
        let dir = scratch("idle");
        let sock = dir.join("kalango").join("cast.sock");
        let listener = bind(&sock).unwrap();
        let idle = Duration::from_millis(300);
        let (d, _log) = spawned_daemon();
        let d = Arc::new(d.with_limits(Limits {
            idle,
            per_peer: 3,
            prompt_gap: Duration::ZERO,
            read_time: Duration::ZERO,
            deny_backoff: Duration::ZERO,
            ..Limits::default()
        }));
        let d2 = d.clone();
        std::thread::spawn(move || d2.serve(listener));
        let mut ui = UnixStream::connect(&sock).unwrap();
        writeln!(ui, "{}", json!({"jsonrpc":"2.0","id":1,"method":"consent.handler.register","params":{"secret": SECRET}})).unwrap();
        assert_eq!(read_reply(&ui)["result"]["registered"], true);
        // an idle one (another place of this same process, before it is known as the window's)
        let quiet = UnixStream::connect(&sock).unwrap();
        let t = Instant::now();
        let mut rest = Vec::new();
        quiet.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        let _ = (&quiet).read_to_end(&mut rest);
        assert!(t.elapsed() >= idle && t.elapsed() < idle * 5, "closed after {:?}", t.elapsed());
        // the registered one is still served after being idle
        std::thread::sleep(idle * 2);
        writeln!(ui, "{}", json!({"jsonrpc":"2.0","id":2,"method":"record.status"})).unwrap();
        assert_eq!(read_reply(&ui)["result"]["recording"], false);
        // per program: the window's process is not limited, another's is (here a stand-in: this process is the window's,
        // so the limit is checked on a daemon with no window registered)
        let dir2 = scratch("per-peer");
        let sock2 = dir2.join("kalango").join("cast.sock");
        let listener2 = bind(&sock2).unwrap();
        let d3 = Arc::new(daemon(Consent::Ask).0.with_limits(Limits { per_peer: 3, ..Limits::default() }));
        std::thread::spawn(move || d3.serve(listener2));
        let held: Vec<_> = (0..3).map(|_| UnixStream::connect(&sock2).unwrap()).collect();
        for c in &held {
            writeln!(&*c, "{}", json!({"jsonrpc":"2.0","id":1,"method":"record.status"})).unwrap();
            assert_eq!(read_reply(c)["result"]["recording"], false);
        }
        let fourth = UnixStream::connect(&sock2).unwrap();
        let r = read_reply(&fourth);
        assert_eq!(r["error"]["message"], tr("Too many connections from one program"), "{r}");
        drop(held);
        let end = Instant::now() + Duration::from_secs(5);
        loop {
            let c = UnixStream::connect(&sock2).unwrap();
            writeln!(&c, "{}", json!({"jsonrpc":"2.0","id":1,"method":"record.status"})).unwrap();
            if read_reply(&c).get("result").is_some() {
                break;
            }
            assert!(Instant::now() < end, "the places were never given back");
            std::thread::sleep(Duration::from_millis(20));
        }
        let _ = (std::fs::remove_dir_all(&dir), std::fs::remove_dir_all(&dir2));
    }

    /// Events and replies go out in one write each: a handler that reads them a moment later finds many of them waiting,
    /// none dropped (writing every piece of the JSON on its own filled the socket after three or four).
    #[test]
    fn many_pushed_events_wait_for_a_handler_that_reads_later() {
        let dir = scratch("many-events");
        let (d, _log) = spawned_daemon();
        let (ui, mut ui_in) = conn(1, my_uid());
        assert_eq!(reg(&d, &ui, Some(SECRET))["result"]["registered"], true);
        let (asker, _a) = conn(2, my_uid());
        // 60 requests, each replacing the last: 119 events, none read until the end
        for i in 0..60 {
            let r = call_from(&d, &asker, "record.start", start_params(&dir.join(format!("{i}.mp4"))));
            assert_eq!(r["error"]["code"], CONSENT_REQUIRED, "{i}: {r}");
        }
        assert!(lock(&d.core.handler).is_some(), "the handler was never dropped");
        let mut n = 0;
        while n < 119 {
            next_event(&mut ui_in);
            n += 1;
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Who gets a place: the window may use every one; where there is a window, all the other programs together (a
    /// program that forks is still one of them) never take the last `WINDOW_PLACES`, and each at most `per_peer`.
    #[test]
    fn places_are_kept_for_the_window_and_a_fork_does_not_double_a_program() {
        let limits = Limits { connections: 16, per_peer: 8, ..Limits::default() };
        let mut places = Places::default();
        // a program (pid 100) and its fork (pid 101), eight places each as they can
        for pid in [100, 101] {
            for _ in 0..8 {
                if admit(false, true, &places, pid, &limits).is_none() {
                    places.take(false, pid);
                }
            }
        }
        assert_eq!(places.others, 16 - WINDOW_PLACES, "together they stop short of the window's places");
        assert_eq!(admit(false, true, &places, 102, &limits), Some(tr("Too many connections")), "a third process too");
        // the window still gets in, up to the last place
        for _ in 0..WINDOW_PLACES {
            assert_eq!(admit(true, true, &places, 1, &limits), None);
            places.take(true, 1);
        }
        assert_eq!(admit(true, true, &places, 1, &limits), Some(tr("Too many connections")), "16 in all");
        // one program alone stops at per_peer
        let mut places = Places::default();
        for _ in 0..8 {
            places.take(false, 7);
        }
        assert_eq!(admit(false, true, &places, 7, &limits), Some(tr("Too many connections from one program")));
        assert_eq!(admit(false, true, &places, 8, &limits), None);
        // a daemon with no window (started by hand) keeps no places
        let mut places = Places::default();
        for pid in 0..14u32 {
            places.take(false, pid);
        }
        assert_eq!(admit(false, false, &places, 99, &limits), None);
        assert_eq!(admit(false, true, &places, 99, &limits), Some(tr("Too many connections")));
        // places given back
        places.give_back(false, 3);
        assert_eq!(places.others, 13);
        assert!(!places.per_pid.contains_key(&3));
    }

    /// Idleness is about whole requests: a connection that sends a byte now and then without ever ending the line is
    /// closed when `idle` has passed since its last whole request (or since it connected), not kept by each byte; one that
    /// sends whole requests stays.
    #[test]
    fn a_line_that_never_ends_does_not_hold_a_place() {
        let dir = scratch("drip");
        let sock = dir.join("kalango").join("cast.sock");
        let listener = bind(&sock).unwrap();
        let idle = Duration::from_millis(400);
        let (d, _) = daemon(Consent::Ask);
        let d = Arc::new(d.with_limits(Limits {
            idle,
            prompt_gap: Duration::ZERO,
            read_time: Duration::ZERO,
            deny_backoff: Duration::ZERO,
            ..Limits::default()
        }));
        std::thread::spawn(move || d.serve(listener));
        // a byte every 100 ms, never a newline
        let mut drip = UnixStream::connect(&sock).unwrap();
        let t = Instant::now();
        let closed = loop {
            if drip.write_all(b" ").is_err() {
                break t.elapsed();
            }
            let mut b = [0u8; 1];
            drip.set_read_timeout(Some(Duration::from_millis(100))).unwrap();
            if matches!((&drip).read(&mut b), Ok(0)) {
                break t.elapsed();
            }
            assert!(t.elapsed() < idle * 5, "still open after {:?}", t.elapsed());
        };
        assert!(closed >= idle && closed < idle * 3, "closed after {closed:?}");
        // whole requests every 150 ms: served for longer than `idle`
        let talker = UnixStream::connect(&sock).unwrap();
        for _ in 0..8 {
            writeln!(&talker, "{}", json!({"jsonrpc":"2.0","id":1,"method":"record.status"})).unwrap();
            assert_eq!(read_reply(&talker)["result"]["recording"], false);
            std::thread::sleep(Duration::from_millis(150));
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A folder that never answers (a FUSE or network mount that hangs) stalls nobody: the file check runs off every
    /// lock with a deadline, so its request is refused in `fs_wait` ("does not answer"), and another program's request
    /// meanwhile is answered at once. Programs other than the window have at most `MAX_FS_CHECKS` checks stuck at once;
    /// past that they are refused without waiting, while the window's own still goes.
    #[test]
    fn a_folder_that_never_answers_stalls_nobody() {
        let dir = scratch("hang");
        let fs: FileExists = Arc::new(|p: &Path| {
            if p.to_string_lossy().contains("/hang/") {
                std::thread::sleep(Duration::from_secs(3));
            }
            false
        });
        let (d, log) = daemon(Consent::Ask);
        let fs_wait = Duration::from_millis(300);
        let d = Arc::new(d.with_file_exists(fs).with_limits(Limits {
            fs_wait,
            prompt_gap: Duration::ZERO,
            read_time: Duration::ZERO,
            ..Limits::default()
        }));
        // A asks for a file in the folder that hangs
        let d2 = d.clone();
        let a_params = start_params(&dir.join("hang").join("a.mp4"));
        let a = std::thread::spawn(move || {
            let t = Instant::now();
            let (who, _w) = conn(1, my_uid());
            (call_from(&d2, &who, "record.start", a_params), t.elapsed())
        });
        std::thread::sleep(Duration::from_millis(50));
        // B, meanwhile: answered at once
        let t = Instant::now();
        let (b, _b) = conn(2, my_uid());
        let r = call_from(&d, &b, "record.start", start_params(&dir.join("b.mp4")));
        assert_eq!(r["error"]["code"], CONSENT_REQUIRED, "{r}");
        assert!(t.elapsed() < Duration::from_millis(200), "B waited {:?}", t.elapsed());
        let (r, took) = a.join().unwrap();
        assert!(r["error"]["message"].as_str().unwrap().contains(&quote_short(&dir.join("hang").join("a.mp4").display().to_string())), "{r}");
        assert!(took >= fs_wait && took < fs_wait * 4, "A was refused after {took:?}");
        assert_eq!(log.lock().unwrap().iter().filter(|e| matches!(e, Event::ConsentRequested { .. })).count(), 1, "only B's question");
        // stuck checks are bounded: with MAX_FS_CHECKS stuck (A's included), the next program is refused at once
        let mut stuck = Vec::new();
        for i in 0..MAX_FS_CHECKS - 1 {
            let d2 = d.clone();
            stuck.push(std::thread::spawn(move || {
                let (who, _w) = conn(10 + i as u64, my_uid());
                call_from(&d2, &who, "record.start", start_params(&scratch("hang-more").join("hang").join(format!("{i}.mp4"))))
            }));
        }
        std::thread::sleep(fs_wait * 2);
        let t = Instant::now();
        let (c, _c) = conn(20, my_uid());
        let r = call_from(&d, &c, "record.start", start_params(&dir.join("c.mp4")));
        assert_eq!(r["error"]["code"], -32000, "{r}");
        assert!(t.elapsed() < Duration::from_millis(100), "refused without waiting: {:?}", t.elapsed());
        for h in stuck {
            let _ = h.join();
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A peer that sends requests and never reads the replies does not hold a daemon thread for ever: a reply that cannot
    /// be written within `write_wait` drops the connection, and its place is given back.
    #[test]
    fn a_peer_that_never_reads_is_dropped() {
        let dir = scratch("no-read");
        let sock = dir.join("kalango").join("cast.sock");
        let listener = bind(&sock).unwrap();
        let big: SourceList = Arc::new(|| {
            let windows = (0..2000).map(|id| cast_capture::Window { id, title: "x".repeat(200), app_id: "y".repeat(50) }).collect();
            Ok(cast_capture::Sources { monitors: vec![], windows, cameras: Vec::new() })
        });
        let (d, _) = daemon(Consent::Allow);
        let write_wait = Duration::from_millis(300);
        let d = Arc::new(d.with_sources(big).with_limits(Limits { write_wait, ..Limits::default() }));
        let d2 = d.clone();
        std::thread::spawn(move || d2.serve(listener));
        let mut quiet = UnixStream::connect(&sock).unwrap();
        quiet.set_write_timeout(Some(Duration::from_secs(5))).unwrap();
        for _ in 0..40 {
            if writeln!(quiet, "{}", json!({"jsonrpc":"2.0","id":1,"method":"sources.list"})).is_err() {
                break;
            }
        }
        let t = Instant::now();
        loop {
            if lock(&d.places).others == 0 {
                break;
            }
            assert!(t.elapsed() < Duration::from_secs(5), "the connection was never dropped");
            std::thread::sleep(Duration::from_millis(20));
        }
        drop(quiet);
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

    /// A connection `id` from a process of its own (pid 10 000 + id).
    fn conn(id: u64, uid: u32) -> (ConnCtx, BufReader<UnixStream>) {
        conn_of(id, uid, Some((10_000 + id as u32, 1)))
    }

    /// A connection `id` whose other end stays open for good, for a test that builds its own [`ConnCtx`] from it (a
    /// connection its program closed is one nobody waits on: a start on it never records).
    fn open_conn(id: u64, uid: u32) -> ConnCtx {
        let (c, peer) = conn(id, uid);
        std::mem::forget(peer);
        c
    }

    /// A connection `id` from `process` (its pid and start; None: a process the kernel did not name).
    fn conn_of(id: u64, uid: u32, process: Option<(u32, u64)>) -> (ConnCtx, BufReader<UnixStream>) {
        watch();
        let (a, b) = UnixStream::pair().unwrap();
        b.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        (
            ConnCtx {
                id,
                uid: Some(uid),
                pid: process.map(|p| p.0),
                start: process.map(|p| p.1),
                exe: None,
                pidfd: None,
                out: Arc::new(Mutex::new(a)),
            },
            BufReader::new(b),
        )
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
        let (d, log) = spawned_daemon();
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

    /// A recording that could not be written where it is asked (a folder that does not exist or may not be written in,
    /// a file already there or a link, without `overwrite`) is refused before the person is asked anything; the program
    /// that asked reads its refusal as its newest error, while the window still reads the last recording's failure.
    #[test]
    fn a_path_that_cannot_be_written_is_refused_before_the_person_is_asked() {
        use std::os::unix::fs::PermissionsExt;
        let dir = scratch("path-before-consent");
        let (d, log) = spawned_daemon();
        let me = my_uid();
        let (ui, _ui_in) = conn(1, me);
        let (program, _p) = conn(2, me);
        assert_eq!(call_from(&d, &ui, "consent.handler.register", json!({"secret": SECRET}))["result"]["registered"], true);
        let shut = dir.join("fechada");
        std::fs::create_dir(&shut).unwrap();
        std::fs::set_permissions(&shut, std::fs::Permissions::from_mode(0o500)).unwrap();
        std::fs::write(dir.join("existe.mp4"), b"x").unwrap();
        std::os::unix::fs::symlink(dir.join("nada"), dir.join("elo.mp4")).unwrap();
        // a folder that is a symbolic link (round F8: asked, approved, and only then refused)
        std::fs::create_dir(dir.join("Videos")).unwrap();
        std::os::unix::fs::symlink(dir.join("Videos"), dir.join("link")).unwrap();
        let shown = |p: &Path| p.display().to_string();
        let real = std::fs::canonicalize(dir.join("Videos")).unwrap();
        let cases = [
            (
                dir.join("link/y.mp4"),
                trf(
                    "The folder {path} is a symbolic link: record into the folder it points to, {real}",
                    &[("path", shown(&dir.join("link"))), ("real", shown(&real))],
                ),
            ),
            (shut.join("a.mp4"), trf("You may not write in the folder {path}", &[("path", shown(&shut))])),
            (dir.join("nao/existe/a.mp4"), trf("The folder {path} does not exist", &[("path", shown(&dir.join("nao/existe")))])),
            (dir.join("existe.mp4"), tr("The file already exists").to_string()),
            (dir.join("elo.mp4"), tr("The file already exists").to_string()),
            (dir.join("existe.mp4/a.mp4"), trf("{path} is not a folder", &[("path", shown(&dir.join("existe.mp4")))])),
        ];
        for (path, said) in cases {
            disk_full(&d);
            let r = call_from(&d, &program, "record.start", start_params(&path));
            assert_eq!(r["error"]["message"], json!(said), "{}: {r}", path.display());
            assert!(lock(&d.pending).is_none(), "nothing held for the person: {}", path.display());
            let st = call_from(&d, &program, "record.status", json!({}));
            assert_eq!(st["result"], json!({"recording": false, "last_error": said}), "its newest error: {st}");
            let st = call_from(&d, &ui, "record.status", json!({}));
            assert_eq!(st["result"]["last_error"], "Disco cheio", "the window's is still the recording's failure: {st}");
        }
        assert!(!log.lock().unwrap().iter().any(|e| matches!(e, Event::ConsentRequested { .. })), "the person was never asked");
        // a folder that can be written in: asked, as always
        let r = call_from(&d, &program, "record.start", start_params(&dir.join("boa.mp4")));
        assert_eq!(r["error"]["code"], CONSENT_REQUIRED, "{r}");
        let _ = std::fs::set_permissions(&shut, std::fs::Permissions::from_mode(0o700));
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The last recording failed ("Disco cheio").
    fn disk_full(d: &Daemon) {
        *lock(&d.core.last_failed) = Some((1, "Disco cheio".into(), d.core.error_seq.fetch_add(1, Ordering::Relaxed)));
    }

    /// No request hides a recording's failure from whoever reads the status (round F8's review: a request cleared it for
    /// everybody, so any program could hide another's failure by asking for a recording that is refused). Each way a
    /// request ends without a recording — refused for its folder, denied by the person, expired, refused because another
    /// program's request waits, asked again by an id that is another program's — × each reader (the recording's
    /// program, the window, a process the kernel did not name, the program that asked): the failure stays said to all
    /// but the asker, which reads its own newest error; a held request changes nothing; only a recording that starts
    /// takes the failure away.
    #[test]
    fn a_request_never_hides_another_programs_failure() {
        use std::os::unix::fs::PermissionsExt;
        let dir = scratch("failure-per-reader");
        let shut = dir.join("fechada");
        std::fs::create_dir(&shut).unwrap();
        std::fs::set_permissions(&shut, std::fs::Permissions::from_mode(0o500)).unwrap();
        let ttl = Duration::from_millis(400);
        let (d, _log) = spawned_daemon();
        let mut d = d
            .with_limits(Limits {
                ttl,
                handler_wait: TEST_HANDLER_WAIT,
                prompt_gap: Duration::ZERO,
                read_time: Duration::ZERO,
                deny_backoff: Duration::ZERO,
                ..Limits::default()
            })
            .with_starter(Arc::new(|o, _| Ok(Box::new(Fake { path: o.path.display().to_string(), ..Fake::default() }) as Box<dyn Running>)));
        // the folders are real here: they are checked as the service checks them
        d.file_exists = None;
        let me = my_uid();
        let (ui, mut ui_in) = conn(1, me);
        let (owner, _o) = conn(2, me);
        let (asker, _a) = conn(3, me);
        let (nameless, _n) = conn_of(4, me, None);
        assert_eq!(call_from(&d, &ui, "consent.handler.register", json!({"secret": SECRET}))["result"]["registered"], true);
        let mut code = || loop {
            let ev = next_event(&mut ui_in);
            if ev["type"] == "consent_requested" {
                return ev["token"].as_str().unwrap().to_string();
            }
        };
        let said_to = |who: &ConnCtx| call_from(&d, who, "record.status", json!({}))["result"]["last_error"].clone();
        let held = |who: &ConnCtx, name: &str| {
            let r = call_from(&d, who, "record.start", start_params(&dir.join(name)));
            assert_eq!(r["error"]["code"], CONSENT_REQUIRED, "{r}");
            r["error"]["data"]["request_id"].as_str().unwrap().to_string()
        };
        let again = |who: &ConnCtx, id: &str, name: &str| {
            let mut p = start_params(&dir.join(name));
            p["request_id"] = json!(id);
            call_from(&d, who, "record.start", p)
        };
        // every reader but the asker still reads the recording's failure; the asker reads `own`
        let check = |case: &str, own: &Value| {
            for (who, name) in [(&owner, "the recording's program"), (&ui, "the window"), (&nameless, "a nameless process")] {
                assert_eq!(said_to(who), json!("Disco cheio"), "{case}: {name}");
            }
            assert_eq!(&said_to(&asker), own, "{case}: the asker");
        };
        disk_full(&d);
        check("nothing asked yet", &json!("Disco cheio"));
        // refused for its folder, before the person is asked
        let r = call_from(&d, &asker, "record.start", start_params(&shut.join("a.mp4")));
        assert_ne!(r["error"]["code"], CONSENT_REQUIRED, "{r}");
        check("refused", &r["error"]["message"]);
        // held for the person: its own old error is not its newest any more, and nobody else's changes
        let id = held(&asker, "b.mp4");
        let _ = code();
        check("held", &json!("Disco cheio"));
        // another program's request takes the place of the held one (each program its own newest; nobody else's changes)
        let theirs = held(&owner, "c.mp4");
        let their_token = code();
        let r = again(&asker, &id, "b.mp4");
        assert_eq!(r["error"]["code"], REPLACED, "{r}");
        let asker_own = r["error"]["message"].clone();
        check("replaced", &asker_own);
        // asked again by an id that is another program's: refused, and said to that program alone
        let r = again(&owner, &id, "b.mp4");
        assert!(r.get("error").is_some_and(|e| e["code"] != CONSENT_REQUIRED), "{r}");
        assert_eq!(said_to(&owner), r["error"]["message"], "the owner's own refusal is its newest");
        assert_eq!((said_to(&ui), said_to(&nameless), said_to(&asker)), (json!("Disco cheio"), json!("Disco cheio"), asker_own.clone()));
        // denied by the person (the owner's request, asked again by the owner)
        let theirs_again = held(&owner, "c.mp4");
        assert_eq!(theirs_again, theirs, "the same request, still held");
        let r = call_from(&d, &ui, "consent.deny", json!({"token": their_token}));
        assert_eq!(r["result"]["denied"], true, "{r}");
        let r = again(&owner, &theirs, "c.mp4");
        assert_eq!(r["error"]["code"], DENIED, "{r}");
        assert_eq!(said_to(&owner), r["error"]["message"], "denied: the program that asked");
        assert_eq!((said_to(&ui), said_to(&nameless)), (json!("Disco cheio"), json!("Disco cheio")), "denied");
        assert_eq!(said_to(&asker), asker_own, "another's denial changes nothing of the asker's");
        // expired without an answer
        let id = held(&asker, "d.mp4");
        let _ = code();
        std::thread::sleep(ttl + Duration::from_millis(150));
        let r = again(&asker, &id, "d.mp4");
        assert_eq!(r["error"]["code"], EXPIRED, "{r}");
        assert_eq!((said_to(&ui), said_to(&nameless)), (json!("Disco cheio"), json!("Disco cheio")), "expired");
        assert_eq!(said_to(&asker), r["error"]["message"], "expired: the asker");
        // a failure newer than the asker's own error is said to it too
        disk_full(&d);
        check("a newer failure", &json!("Disco cheio"));
        // only a recording that starts takes the failure away, for everybody
        let params = start_params(&dir.join("e.mp4"));
        assert_eq!(call_from(&d, &ui, "record.start", params.clone())["error"]["code"], CONSENT_REQUIRED);
        assert_eq!(call_from(&d, &ui, "consent.approve", json!({"token": code()}))["result"]["approved"], true);
        assert!(call_from(&d, &ui, "record.start", params)["result"].is_object());
        // a start asked while it records is refused; once the recording ends that refusal is not said either
        for who in [&ui, &asker] {
            let r = call_from(&d, who, "record.start", start_params(&shut.join("f.mp4")));
            assert!(r.get("error").is_some(), "{r}");
        }
        assert!(call_from(&d, &ui, "record.stop", json!({}))["result"].is_object());
        for who in [&owner, &ui, &nameless, &asker] {
            assert_eq!(said_to(who), Value::Null, "a recording started: no old failure");
        }
        let _ = std::fs::set_permissions(&shut, std::fs::Permissions::from_mode(0o700));
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Only the program that started a recording, or the window, may pause, resume, mark, save a replay of or stop it:
    /// any other program of the person is refused (round 20: a python3 with no approval put a mark in the app's file,
    /// saved a replay in the person's folder and paused it). A recording another program started is that program's
    /// (and the window's); a later process of the same executable may control it (a terminal's stop after its start).
    #[test]
    fn only_who_started_a_recording_or_the_window_controls_it() {
        let dir = scratch("owner-controls");
        let marks = Arc::new(Mutex::new(Vec::new()));
        let paused = Arc::new(AtomicBool::new(false));
        let (m2, p2) = (marks.clone(), paused.clone());
        let (d, _log) = spawned_daemon();
        let d = d.with_starter(Arc::new(move |o, _| {
            Ok(Box::new(Fake { path: o.path.display().to_string(), marks: m2.clone(), paused: p2.clone(), ..Fake::default() }) as Box<dyn Running>)
        }));
        let me = my_uid();
        let (ui, mut ui_in) = conn(1, me);
        let (intruder, _i) = conn(2, me);
        let mut code = || loop {
            let ev = next_event(&mut ui_in);
            if ev["type"] == "consent_requested" {
                return ev["token"].as_str().unwrap().to_string();
            }
        };
        assert_eq!(call_from(&d, &ui, "consent.handler.register", json!({"secret": SECRET}))["result"]["registered"], true);
        // the window's own recording (asked, and allowed by the person)
        let params = start_params(&dir.join("a.mp4"));
        assert_eq!(call_from(&d, &ui, "record.start", params.clone())["error"]["code"], CONSENT_REQUIRED);
        let token = code();
        assert_eq!(call_from(&d, &ui, "consent.approve", json!({"token": token}))["result"]["approved"], true);
        assert!(call_from(&d, &ui, "record.start", params.clone())["result"].is_object());
        for (method, p) in
            [("record.mark", json!({"label": "intruso"})), ("record.replay", json!({})), ("record.pause", json!({})), ("record.stop", json!({}))]
        {
            let r = call_from(&d, &intruder, method, p);
            assert_eq!(r["error"]["code"], NOT_YOURS, "{method}: {r}");
        }
        assert_eq!(call_from(&d, &intruder, "record.resume", json!({}))["error"]["code"], NOT_YOURS, "nor resuming");
        assert!(marks.lock().unwrap().is_empty(), "no mark written");
        assert!(!paused.load(Ordering::SeqCst), "not paused");
        assert_eq!(call_from(&d, &intruder, "record.status", json!({}))["result"]["recording"], true, "still recording");
        // the window may
        assert!(call_from(&d, &ui, "record.mark", json!({"label": "meu"}))["result"].is_object());
        assert_eq!(call_from(&d, &ui, "record.pause", json!({}))["result"]["paused"], true);
        assert_eq!(call_from(&d, &ui, "record.resume", json!({}))["result"]["paused"], false);
        assert!(call_from(&d, &ui, "record.stop", json!({}))["result"].is_object());
        // another program's recording: it, and the window, control it; a third program does not
        let (other, _o) = conn(3, me);
        let params = start_params(&dir.join("b.mp4"));
        assert_eq!(call_from(&d, &other, "record.start", params.clone())["error"]["code"], CONSENT_REQUIRED);
        let token = code();
        assert_eq!(call_from(&d, &ui, "consent.approve", json!({"token": token}))["result"]["approved"], true);
        assert!(call_from(&d, &other, "record.start", params)["result"].is_object());
        assert_eq!(call_from(&d, &intruder, "record.pause", json!({}))["error"]["code"], NOT_YOURS);
        assert_eq!(call_from(&d, &other, "record.pause", json!({}))["result"]["paused"], true);
        assert_eq!(call_from(&d, &ui, "record.resume", json!({}))["result"]["paused"], false, "the window may");
        assert!(call_from(&d, &other, "record.stop", json!({}))["result"].is_object());
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// "The same executable" lets a later process of a program control the recording that program started (a
    /// terminal's stop after its start), never the window's: another process running the window's executable (a second
    /// copy of the app, or anything run as it) controls nothing of the window's recording. Real processes here (two
    /// `sleep`s: the same executable), since what a process runs is read from the kernel.
    #[test]
    fn the_windows_executable_does_not_make_a_program_the_window() {
        let dir = scratch("same-exe");
        let sleep = ["/usr/bin/sleep", "/bin/sleep"].into_iter().find(|p| Path::new(p).exists()).expect("sleep");
        let mut kids: Vec<std::process::Child> = (0..4).map(|_| std::process::Command::new(sleep).arg("30").spawn().unwrap()).collect();
        let me = my_uid();
        // a child just spawned may not have run `sleep` yet (it is still a copy of this test binary): waited for
        let sleep_real = std::fs::canonicalize(sleep).unwrap();
        for k in &kids {
            let end = Instant::now() + Duration::from_secs(10);
            while std::fs::read_link(format!("/proc/{}/exe", k.id())).ok().as_deref() != Some(sleep_real.as_path()) {
                assert!(Instant::now() < end, "the child never ran sleep");
                std::thread::sleep(Duration::from_millis(5));
            }
        }
        let real = |id: u64, k: &std::process::Child| {
            let (mut c, r) = conn(id, me);
            c.pid = Some(k.id());
            c.start = process_start(k.id());
            c.exe = exe_of(k.id());
            assert!(c.start.is_some() && c.exe.is_some(), "a real process");
            (c, r)
        };
        let (window, mut window_in) = real(1, &kids[0]);
        let (twin, _t) = real(2, &kids[1]);
        let (starter, _s) = real(3, &kids[2]);
        let (later, _l) = real(4, &kids[3]);
        assert_eq!(twin.exe, window.exe);
        let (d, _log) = spawned_daemon();
        let d =
            d.with_starter(Arc::new(move |o, _| Ok(Box::new(Fake { path: o.path.display().to_string(), ..Fake::default() }) as Box<dyn Running>)));
        assert_eq!(call_from(&d, &window, "consent.handler.register", json!({"secret": SECRET}))["result"]["registered"], true);
        let mut code = || loop {
            let ev = next_event(&mut window_in);
            if ev["type"] == "consent_requested" {
                return ev["token"].as_str().unwrap().to_string();
            }
        };
        // the window's recording: a process of the same executable is not the window
        let p = start_params(&dir.join("w.mp4"));
        assert_eq!(call_from(&d, &window, "record.start", p.clone())["error"]["code"], CONSENT_REQUIRED);
        let token = code();
        assert_eq!(call_from(&d, &window, "consent.approve", json!({"token": token}))["result"]["approved"], true);
        assert!(call_from(&d, &window, "record.start", p)["result"].is_object());
        for method in ["record.mark", "record.pause", "record.stop"] {
            assert_eq!(call_from(&d, &twin, method, json!({}))["error"]["code"], NOT_YOURS, "{method} by the window's twin");
        }
        assert!(call_from(&d, &window, "record.stop", json!({}))["result"].is_object());
        // another program's recording: a later process of its executable may (a terminal's stop after its start)
        let p = start_params(&dir.join("s.mp4"));
        assert_eq!(call_from(&d, &starter, "record.start", p.clone())["error"]["code"], CONSENT_REQUIRED);
        let token = code();
        assert_eq!(call_from(&d, &window, "consent.approve", json!({"token": token}))["result"]["approved"], true);
        assert!(call_from(&d, &starter, "record.start", p)["result"].is_object());
        assert!(call_from(&d, &later, "record.stop", json!({}))["result"].is_object(), "the same program, a later process");
        for k in &mut kids {
            let _ = (k.kill(), k.wait());
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The owner is known from the moment the recording's place is taken (set with the slot, under its lock): while the
    /// window's start is under way, and the instant it is running, another program's stop (which would cancel the start),
    /// mark or pause is refused; nothing ever reads "owner unknown" as "anyone".
    #[test]
    fn the_owner_is_known_from_the_start_on() {
        let dir = scratch("owner-from-start");
        let (go_tx, go_rx) = std::sync::mpsc::channel::<()>();
        let go_rx = Arc::new(Mutex::new(go_rx));
        let marks = Arc::new(Mutex::new(Vec::new()));
        let m2 = marks.clone();
        let (d, _log) = spawned_daemon();
        let d = Arc::new(d.with_starter(Arc::new(move |o, _| {
            // the start takes as long as the test wants
            let _ = go_rx.lock().unwrap().recv_timeout(Duration::from_secs(30));
            Ok(Box::new(Fake { path: o.path.display().to_string(), marks: m2.clone(), ..Fake::default() }) as Box<dyn Running>)
        })));
        let me = my_uid();
        let (ui, mut ui_in) = conn(1, me);
        let (intruder, _i) = conn(2, me);
        assert_eq!(call_from(&d, &ui, "consent.handler.register", json!({"secret": SECRET}))["result"]["registered"], true);
        // before anything was ever started: nobody's, so only the window
        assert_eq!(call_from(&d, &intruder, "record.stop", json!({}))["error"]["code"], NOT_YOURS);
        let params = start_params(&dir.join("a.mp4"));
        assert_eq!(call_from(&d, &ui, "record.start", params.clone())["error"]["code"], CONSENT_REQUIRED);
        let token = loop {
            let ev = next_event(&mut ui_in);
            if ev["type"] == "consent_requested" {
                break ev["token"].as_str().unwrap().to_string();
            }
        };
        assert_eq!(call_from(&d, &ui, "consent.approve", json!({"token": token}))["result"]["approved"], true);
        let starting = {
            let ui = ConnCtx { id: ui.id, uid: ui.uid, pid: ui.pid, start: ui.start, exe: ui.exe.clone(), pidfd: None, out: ui.out.clone() };
            let d = d.clone();
            std::thread::spawn(move || call_from(&d, &ui, "record.start", params))
        };
        let end = Instant::now() + Duration::from_secs(5);
        while !matches!(*d.core.slot.lock(), Slot::Starting { .. }) {
            assert!(Instant::now() < end, "the start never began");
            std::thread::sleep(Duration::from_millis(1));
        }
        // mid start: the place is taken and its owner known
        for method in ["record.stop", "record.mark", "record.pause"] {
            assert_eq!(call_from(&d, &intruder, method, json!({}))["error"]["code"], NOT_YOURS, "{method} mid start");
        }
        go_tx.send(()).unwrap();
        assert!(starting.join().unwrap()["result"].is_object(), "the start was not cancelled by the intruder");
        assert_eq!(call_from(&d, &intruder, "record.mark", json!({"label": "x"}))["error"]["code"], NOT_YOURS);
        assert!(marks.lock().unwrap().is_empty());
        assert!(call_from(&d, &ui, "record.stop", json!({}))["result"].is_object());
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A second window (another Kalango Cast) cannot be the handler while the first is, and is told so with its own code,
    /// with or without a secret, so it can tell the person that the questions go to the other window.
    #[test]
    fn a_second_window_is_told_another_one_is_the_handler() {
        let (d, _log) = spawned_daemon();
        let (first, _f) = conn(1, my_uid());
        let (second, _s) = conn(2, my_uid());
        let (nobody, _n) = conn(3, my_uid());
        assert_eq!(call_from(&d, &nobody, "consent.handler.register", json!({}))["error"]["code"], NOT_HANDLER, "no handler yet, no secret");
        assert_eq!(call_from(&d, &first, "consent.handler.register", json!({"secret": SECRET}))["result"]["registered"], true);
        assert_eq!(call_from(&d, &second, "consent.handler.register", json!({}))["error"]["code"], HANDLER_TAKEN);
        assert_eq!(call_from(&d, &second, "consent.handler.register", json!({"secret": SECRET}))["error"]["code"], HANDLER_TAKEN);
        assert_eq!(call_from(&d, &first, "consent.handler.register", json!({"secret": SECRET}))["result"]["registered"], true, "again, itself");
    }

    #[test]
    fn denying_drops_the_request_and_the_next_start_asks_again() {
        let dir = scratch("deny");
        let (d, _log) = spawned_daemon();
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

    /// A "no" is for the request whose code it carries: a stale code (of a request that another one replaced since, as
    /// when the person denies what the dialog showed a moment ago) neither drops nor touches the request held now.
    #[test]
    fn a_deny_with_a_stale_code_does_not_drop_the_request_that_replaced_it() {
        let dir = scratch("deny-stale");
        let (d, _log) = spawned_daemon();
        let (ui, mut ui_in) = conn(1, my_uid());
        assert_eq!(reg(&d, &ui, Some(SECRET))["result"]["registered"], true);
        let (asker, _a) = conn(2, my_uid());
        call_from(&d, &asker, "record.start", start_params(&dir.join("a.mp4")));
        let old = next_event(&mut ui_in)["token"].as_str().unwrap().to_string();
        let b = call_from(&d, &asker, "record.start", start_params(&dir.join("b.mp4")));
        assert_eq!(next_event(&mut ui_in)["type"], "consent_superseded");
        let new = next_event(&mut ui_in);
        assert_eq!(new["request_id"], b["error"]["data"]["request_id"]);
        // the stale "no"
        assert_eq!(call_from(&d, &ui, "consent.deny", json!({"token": old}))["error"]["code"], -32002);
        assert!(lock(&d.pending).as_ref().is_some_and(|p| p.id == new["request_id"].as_str().unwrap()), "the new request is still held");
        // and it is still the person's to answer
        assert_eq!(call_from(&d, &ui, "consent.approve", json!({"token": new["token"]}))["result"]["approved"], true);
        // the same on a daemon without a handler (the terminal)
        let (d, log) = daemon(Consent::Ask);
        start(&d, &start_params(&dir.join("a.mp4")));
        let old = token_of(&log);
        start(&d, &start_params(&dir.join("b.mp4")));
        let new = token_of(&log);
        assert_eq!(call(&d, "consent.deny", json!({"token": old}))["error"]["code"], -32002);
        assert_eq!(approve(&d, &new)["result"]["approved"], true);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn only_the_daemons_own_user_can_register_and_only_one_handler_at_a_time() {
        let (d, _log) = spawned_daemon();
        let me = my_uid();
        let (stranger, _s) = conn(1, me.wrapping_add(1));
        assert_eq!(call_from(&d, &stranger, "consent.handler.register", json!({"secret": SECRET}))["error"]["code"], NOT_HANDLER);
        let unknown = ConnCtx { uid: None, ..open_conn(3, me) };
        assert_eq!(call_from(&d, &unknown, "consent.handler.register", json!({"secret": SECRET}))["error"]["code"], NOT_HANDLER);
        assert_eq!(d.handle(r#"{"jsonrpc":"2.0","id":1,"method":"consent.handler.register"}"#).unwrap()["error"]["code"], NOT_HANDLER);
        assert_eq!(call_from(&d, &stranger, "capabilities", json!({}))["result"]["consent_handler"], false, "nothing registered");
        let (first, _f) = conn(4, me);
        let (second, _g) = conn(5, me);
        assert_eq!(call_from(&d, &first, "consent.handler.register", json!({"secret": SECRET}))["result"]["registered"], true);
        assert_eq!(
            call_from(&d, &second, "consent.handler.register", json!({"secret": SECRET}))["error"]["code"],
            HANDLER_TAKEN,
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
        // the watcher stops the live before it tells (the event goes out after its turn is let go): waited for, on a slow
        // machine it comes a moment later
        let told = || log.lock().unwrap().iter().any(|e| matches!(e, Event::LiveEnded { why: w } if *w == why));
        let end = Instant::now() + Duration::from_secs(5);
        while !told() && Instant::now() < end {
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(told(), "and the terminal and the app are told");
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
        let (d2, ui2) = (d.clone(), open_conn(1, my_uid()));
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

    /// The live picture's region goes only to the person's app (its secret), with the answer, over its connection; a
    /// request without the secret gets no descriptor.
    #[test]
    fn the_live_picture_goes_only_to_the_persons_app() {
        let d = Daemon::default().with_consent(Consent::Ask).with_handler_secret(SECRET.into());
        let req = |params: Value| json!({"jsonrpc": "2.0", "id": 5, "method": "preview.open", "params": params}).to_string();
        let (refused, fd) = d.preview_open(&req(json!({}))).unwrap();
        assert_eq!(refused["error"]["code"], NOT_HANDLER);
        assert!(fd.is_none());
        let (ok, fd) = d.preview_open(&req(json!({"secret": SECRET}))).unwrap();
        assert_eq!(ok["result"]["size"], cast_core::preview::SIZE);
        let region = cast_core::preview::Shared::from_fd(fd.unwrap()).unwrap();
        // the same region the recordings write into
        d.core.preview_region().unwrap().write(4, 2, 16, &[7u8; 32], 1);
        let mut out = Vec::new();
        assert_eq!(region.read(&mut out).map(|f| (f.width, f.height)), Some((4, 2)));
        assert!(d.preview_open(&json!({"jsonrpc": "2.0", "id": 1, "method": "record.status"}).to_string()).is_none());
        // the descriptor crosses a real connection with its line
        let (a, b) = UnixStream::pair().unwrap();
        send_with_fd(&a, "{\"ok\":1}\n", region.fd()).unwrap();
        let mut buf = [0u8; 64];
        let mut iov = libc::iovec { iov_base: buf.as_mut_ptr().cast(), iov_len: buf.len() };
        // SAFETY: CMSG_SPACE only computes a size
        let space = unsafe { libc::CMSG_SPACE(std::mem::size_of::<libc::c_int>() as u32) } as usize;
        let mut control = vec![0u8; space];
        // SAFETY: a zeroed msghdr over local buffers; recvmsg fills them; the descriptor read is owned from here on
        let (n, got) = unsafe {
            use std::os::fd::{AsRawFd, FromRawFd};
            let mut msg: libc::msghdr = std::mem::zeroed();
            msg.msg_iov = &mut iov;
            msg.msg_iovlen = 1;
            msg.msg_control = control.as_mut_ptr().cast();
            msg.msg_controllen = space as _;
            let n = libc::recvmsg(b.as_raw_fd(), &mut msg, 0);
            let c = libc::CMSG_FIRSTHDR(&msg);
            assert!(!c.is_null() && (*c).cmsg_type == libc::SCM_RIGHTS);
            (n, OwnedFd::from_raw_fd(std::ptr::read_unaligned(libc::CMSG_DATA(c).cast::<libc::c_int>())))
        };
        assert_eq!(&buf[..n as usize], b"{\"ok\":1}\n");
        let again = cast_core::preview::Shared::from_fd(got).unwrap();
        assert_eq!(again.read(&mut out).map(|f| f.width), Some(4), "the same region on the other side");
    }

    /// The person's approval is for the program that asked: another program sending the very same request neither uses
    /// it, nor replaces it, nor learns its id; the one that asked can, and so can whoever shows the id (only it was
    /// given it).
    #[test]
    fn an_approval_is_for_who_asked() {
        let dir = scratch("approval-owner");
        let (d, log) = daemon(Consent::Ask);
        let busy = tr("Another recording request was allowed and is about to start: try again in a moment");
        let params = start_params(&dir.join("a.mp4"));
        let (asker, _a) = conn(1, my_uid());
        let (other, _o) = conn(2, my_uid());
        let first = call_from(&d, &asker, "record.start", params.clone());
        assert_eq!(first["error"]["code"], CONSENT_REQUIRED);
        let id = first["error"]["data"]["request_id"].as_str().unwrap().to_string();
        assert_eq!(approve(&d, &token_of(&log))["result"]["approved"], true);
        // after the yes: the other program does not get to use it, nor to replace it, nor its id
        let stolen = call_from(&d, &other, "record.start", params.clone());
        assert_eq!(stolen["error"]["message"], busy, "{stolen}");
        assert!(!stolen.to_string().contains(&id), "{stolen}");
        assert!(lock(&d.pending).as_ref().is_some_and(|p| p.approved && p.id == id), "the approved request stays");
        let mut with_wrong = params.clone();
        with_wrong["request_id"] = json!("0123456789abcdef");
        let wrong = call_from(&d, &other, "record.start", with_wrong);
        assert_eq!(
            wrong["error"]["message"],
            tr("This request is no longer waiting: it was answered, replaced or has expired. Ask again"),
            "{wrong}"
        );
        // whoever shows the id (the program that asked, run again) does
        let mut shown = params.clone();
        shown["request_id"] = json!(id);
        let ok = call_from(&d, &other, "record.start", shown);
        // past the person's consent (it goes on to the compositor, absent in a test)
        assert_ne!(ok["error"]["code"], CONSENT_REQUIRED, "{ok}");
        // a start that failed for the environment gives the approval back once: still the asker's (same id)
        assert!(lock(&d.pending).as_ref().is_some_and(|p| p.restored && p.id == id), "given back to who asked");
        // the program that asked uses it again with no id: it is its own (a third program never gets it, nor waits for
        // it: `a_failed_start_makes_nobody_else_wait`)
        assert_ne!(call_from(&d, &asker, "record.start", params.clone())["error"]["code"], CONSENT_REQUIRED);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The approval given back after a start that failed (round "pedido preso": the encoder failed at the start, and for
    /// the rest of the approval's 2 minutes every request — the window's too — was told another one "was allowed and is
    /// about to start", while nobody was waiting: the program that asked had its failure and was gone) is for its own
    /// program to try again, and never makes anybody else wait: another program's question, and the window's, go to the
    /// person at once (the given-back one replaced, announced), and neither gets the approval. An approval whose program
    /// has ended (its pidfd says so) waits for nobody either.
    #[test]
    fn a_failed_start_makes_nobody_else_wait() {
        let dir = scratch("failed-start-nobody-waits");
        let (d, _log) = spawned_daemon();
        let mut d = d
            .with_limits(Limits {
                handler_wait: TEST_HANDLER_WAIT,
                prompt_gap: Duration::ZERO,
                read_time: Duration::ZERO,
                deny_backoff: Duration::ZERO,
                ..Limits::default()
            })
            .with_starter(Arc::new(|_, _| Err(StartError::environment("NVENC: status 21"))));
        d.file_exists = None;
        let me = my_uid();
        let (ui, mut ui_in) = conn(1, me);
        assert_eq!(reg(&d, &ui, Some(SECRET))["result"]["registered"], true);
        let (asker, _a) = conn(2, me);
        let (other, _o) = conn(3, me);
        let params = start_params(&dir.join("a.mp4"));
        // asked, allowed by the person, and the start fails for the environment
        let approve_next = |ui_in: &mut BufReader<UnixStream>, id: &str| loop {
            let ev = next_event(ui_in);
            if ev["type"] == "consent_requested" && ev["request_id"] == id {
                let token = ev["token"].as_str().unwrap().to_string();
                assert_eq!(call_from(&d, &ui, "consent.approve", json!({"token": token}))["result"]["approved"], true);
                break;
            }
        };
        let held = call_from(&d, &asker, "record.start", params.clone());
        let id = held["error"]["data"]["request_id"].as_str().unwrap().to_string();
        approve_next(&mut ui_in, &id);
        assert_eq!(call_from(&d, &asker, "record.start", params.clone())["error"]["message"], "NVENC: status 21");
        assert!(lock(&d.pending).as_ref().is_some_and(|p| p.restored && p.approved), "given back to its program");
        // another program: asked about at once (its own question), never "about to start", never given the approval
        let r = call_from(&d, &other, "record.start", start_params(&dir.join("b.mp4")));
        assert_eq!(r["error"]["code"], CONSENT_REQUIRED, "{r}");
        assert_ne!(r["error"]["data"]["request_id"], id.as_str());
        assert!(lock(&d.pending).as_ref().is_some_and(|p| !p.approved), "the given-back approval was replaced");
        let r = call_from(&d, &other, "record.start", params.clone());
        assert_eq!(r["error"]["code"], CONSENT_REQUIRED, "the same request from another program is not allowed by it: {r}");
        // the same with the window's own question
        let mine = call_from(&d, &asker, "record.start", params.clone());
        let mine_id = mine["error"]["data"]["request_id"].as_str().unwrap().to_string();
        approve_next(&mut ui_in, &mine_id);
        assert_eq!(call_from(&d, &asker, "record.start", params.clone())["error"]["message"], "NVENC: status 21");
        assert!(lock(&d.pending).as_ref().is_some_and(|p| p.restored));
        let r = call_from(
            &d,
            &ui,
            "record.start",
            json!({"source": {"kind": "monitor", "connector": "DP-1"}, "path": dir.join("c.mp4"), "secret": SECRET}),
        );
        assert_ne!(
            r["error"]["message"],
            tr("Another recording request was allowed and is about to start: try again in a moment"),
            "the window does not wait for it: {r}"
        );
        assert!(lock(&d.pending).as_ref().is_none_or(|p| !p.restored), "the given-back approval was replaced");
        // an approval (not given back) whose program has ended: nobody waits for it
        let mut child = std::process::Command::new("sleep").arg("30").spawn().unwrap();
        // SAFETY: pidfd_open with a live child's pid and no flags; on success the new descriptor is ours.
        let raw = unsafe { libc::syscall(libc::SYS_pidfd_open, child.id() as libc::pid_t, 0) } as libc::c_int;
        assert!(raw >= 0, "pidfd_open (Linux 5.3+)");
        // SAFETY: `raw` is the new descriptor pidfd_open gave us, owned by nothing else.
        let fd = Arc::new(unsafe { <std::os::fd::OwnedFd as std::os::fd::FromRawFd>::from_raw_fd(raw) });
        let (mut gone, _g) = conn(4, me);
        gone.pidfd = Some(fd);
        *lock(&d.pending) = None;
        let held = call_from(&d, &gone, "record.start", start_params(&dir.join("d.mp4")));
        let gone_id = held["error"]["data"]["request_id"].as_str().unwrap().to_string();
        approve_next(&mut ui_in, &gone_id);
        let busy = call_from(&d, &other, "record.start", start_params(&dir.join("e.mp4")));
        assert_eq!(
            busy["error"]["message"],
            tr("Another recording request was allowed and is about to start: try again in a moment"),
            "while its program lives, the approval stays its own: {busy}"
        );
        let _ = (child.kill(), child.wait());
        let r = call_from(&d, &other, "record.start", start_params(&dir.join("e.mp4")));
        assert_eq!(r["error"]["code"], CONSENT_REQUIRED, "its program ended: nobody waits for it: {r}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Another program sending the very request that is held learns nothing about it: it is answered as any new
    /// request (its own code goes to the person, its own id to it, and the held one is replaced, announced), and once
    /// the person approved the held one, the same and a different request get the same answer. An approved request is
    /// replaced by no other program; its own asker may replace it, announced.
    #[test]
    fn the_same_request_from_another_program_learns_nothing_and_an_approved_one_stays() {
        let dir = scratch("same-other");
        let (d, log) = spawned_daemon();
        let (ui, mut ui_in) = conn(1, my_uid());
        assert_eq!(reg(&d, &ui, Some(SECRET))["result"]["registered"], true);
        let (asker, _a) = conn(2, my_uid());
        let (prober, _p) = conn(3, my_uid());
        let a = start_params(&dir.join("a.mp4"));
        let held = call_from(&d, &asker, "record.start", a.clone());
        let held_id = held["error"]["data"]["request_id"].as_str().unwrap().to_string();
        assert_eq!(next_event(&mut ui_in)["request_id"], held_id.as_str());
        // the same request, and a different one, from the prober: answers of the same shape, and a new request each
        let same = call_from(&d, &prober, "record.start", a.clone());
        let shape = |r: &Value| (r["error"]["code"].clone(), r["error"]["message"].clone(), r["error"]["data"]["request_id"].as_str().map(str::len));
        let different = call_from(&d, &prober, "record.start", start_params(&dir.join("z.mp4")));
        assert_eq!(shape(&same), shape(&different), "{same} / {different}");
        assert_eq!(shape(&same), (json!(CONSENT_REQUIRED), json!("consent_required"), Some(16)));
        assert_ne!(same["error"]["data"]["request_id"], held_id.as_str(), "never the held request's id");
        let gone = next_event(&mut ui_in);
        assert_eq!((gone["type"].as_str(), gone["request_id"].as_str()), (Some("consent_superseded"), Some(held_id.as_str())), "announced");
        // the asker asks again and the person allows it
        let again = call_from(&d, &asker, "record.start", a.clone());
        let mine = again["error"]["data"]["request_id"].as_str().unwrap().to_string();
        let token = loop {
            let ev = next_event(&mut ui_in);
            if ev["type"] == "consent_requested" && ev["request_id"] == mine.as_str() {
                break ev["token"].as_str().unwrap().to_string();
            }
        };
        assert_eq!(call_from(&d, &ui, "consent.approve", json!({"token": token}))["result"]["approved"], true);
        // now the same and a different request from the prober get the same answer, and replace nothing
        let same = call_from(&d, &prober, "record.start", a.clone());
        let different = call_from(&d, &prober, "record.start", start_params(&dir.join("z.mp4")));
        assert_eq!(same["error"], different["error"]);
        assert_eq!(same["error"]["message"], tr("Another recording request was allowed and is about to start: try again in a moment"));
        assert!(lock(&d.pending).as_ref().is_some_and(|p| p.approved && p.id == mine), "the approved request stays");
        // its own asker may replace it (another file), and the app is told the approved one is gone
        let b = call_from(&d, &asker, "record.start", start_params(&dir.join("b.mp4")));
        assert_eq!(b["error"]["code"], CONSENT_REQUIRED);
        let gone = next_event(&mut ui_in);
        assert_eq!((gone["type"].as_str(), gone["request_id"].as_str()), (Some("consent_superseded"), Some(mine.as_str())));
        assert!(log.lock().unwrap().is_empty(), "a daemon with a handler prints no consent event");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The error says how long the held request has left (the same clock as its code): a client that waits for the
    /// person waits that long, never less.
    #[test]
    fn the_error_says_how_long_the_request_has_left() {
        let dir = scratch("ttl-left");
        let (d, _log) = daemon(Consent::Ask);
        let d = d.with_limits(Limits { ttl: Duration::from_secs(3), ..Limits::default() });
        let params = start_params(&dir.join("a.mp4"));
        assert_eq!(start(&d, &params)["error"]["data"]["ttl_s"], 2);
        std::thread::sleep(Duration::from_millis(1100));
        assert_eq!(start(&d, &params)["error"]["data"]["ttl_s"], 1, "the same request, a second later");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A flood of requests (each a new one) puts one question to the person, not thousands: after a new question from a
    /// program other than the window, the next new one within `prompt_gap` is refused at once (-32005, nothing pushed,
    /// nothing held). The window's own request (the person pressed Record) is never held back, and no program replaces
    /// it; asking again for a held request, or naming it, is not a new question.
    #[test]
    fn a_flood_puts_one_question_to_the_person_and_the_window_still_asks() {
        let dir = scratch("flood");
        let (d, log) = spawned_daemon();
        let gap = Duration::from_millis(600);
        // (no reading time: what keeps the window's question below is that it is the window's)
        let d = d.with_limits(Limits {
            handler_wait: TEST_HANDLER_WAIT,
            prompt_gap: gap,
            read_time: Duration::ZERO,
            deny_backoff: Duration::ZERO,
            ..Limits::default()
        });
        let (ui, mut ui_in) = conn(1, my_uid());
        assert_eq!(reg(&d, &ui, Some(SECRET))["result"]["registered"], true);
        let (flooder, _f) = conn(2, my_uid());
        let t = Instant::now();
        let mut held = 0;
        let mut refused = 0;
        for i in 0..2000 {
            let r = call_from(&d, &flooder, "record.start", start_params(&dir.join(format!("f{i}.mp4"))));
            match r["error"]["code"].as_i64() {
                Some(CONSENT_REQUIRED) => held += 1,
                Some(TOO_MANY) => refused += 1,
                other => panic!("{other:?}: {r}"),
            }
            if t.elapsed() >= gap / 2 {
                break;
            }
        }
        assert_eq!(held, 1, "one question");
        assert!(refused > 10, "{refused}");
        let first = next_event(&mut ui_in);
        assert_eq!(first["type"], "consent_requested");
        ui_in.get_ref().set_read_timeout(Some(Duration::from_millis(100))).unwrap();
        let mut more = String::new();
        assert!(ui_in.read_line(&mut more).is_err() || more.is_empty(), "nothing else pushed: {more}");
        ui_in.get_ref().set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        // asking again for the held one is not a new question
        assert_eq!(call_from(&d, &flooder, "record.start", start_params(&dir.join("f0.mp4")))["error"]["code"], CONSENT_REQUIRED);
        // the window asks: at once, whatever the flood did
        let window = ConnCtx { id: 9, uid: Some(my_uid()), pid: ui.pid, start: ui.start, exe: None, pidfd: None, out: open_conn(9, my_uid()).out };
        let mine = call_from(&d, &window, "record.start", start_params(&dir.join("mine.mp4")));
        assert_eq!(mine["error"]["code"], CONSENT_REQUIRED, "{mine}");
        assert_eq!(next_event(&mut ui_in)["type"], "consent_superseded");
        assert_eq!(next_event(&mut ui_in)["request_id"], mine["error"]["data"]["request_id"]);
        // and no program replaces it, even after the gap
        std::thread::sleep(gap);
        let r = call_from(&d, &flooder, "record.start", start_params(&dir.join("late.mp4")));
        assert_eq!(r["error"]["message"], tr("Another recording request is waiting for the person's answer: try again in a moment"), "{r}");
        assert!(lock(&d.pending).as_ref().is_some_and(|p| Some(p.id.as_str()) == mine["error"]["data"]["request_id"].as_str()));
        assert!(log.lock().unwrap().is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A flood is refused before the compositor is asked anything: of a burst of requests for a window, only the one
    /// that becomes the person's question looks the window up.
    #[test]
    fn a_flood_never_reaches_the_compositor() {
        let dir = scratch("flood-compositor");
        let asked = Arc::new(AtomicUsize::new(0));
        let a2 = asked.clone();
        let list: SourceList = Arc::new(move || {
            a2.fetch_add(1, Ordering::SeqCst);
            Ok(cast_capture::Sources {
                monitors: vec![],
                windows: vec![cast_capture::Window { id: 7, title: "Notes".into(), app_id: "editor".into() }],
                cameras: Vec::new(),
            })
        });
        let (d, _log) = daemon(Consent::Ask);
        let d = d.with_sources(list).with_limits(Limits { prompt_gap: Duration::from_secs(60), ..Limits::default() });
        let (flooder, _f) = conn(2, my_uid());
        let codes: Vec<_> = (0..300)
            .map(|i| {
                call_from(&d, &flooder, "record.start", json!({"source": {"kind": "window", "id": 7}, "path": dir.join(format!("w{i}.mp4"))}))
                    ["error"]["code"]
                    .clone()
            })
            .collect();
        assert_eq!(codes.iter().filter(|c| **c == CONSENT_REQUIRED).count(), 1);
        // its own question is on the screen: never changed while the person reads it
        assert_eq!(codes.iter().filter(|c| **c == BUSY).count(), 299);
        assert_eq!(asked.load(Ordering::SeqCst), 1, "the compositor was asked once");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A sound named by device: never an empty name; only a device that exists now (of the right kind), else refused
    /// before anyone is asked; its line says ON and which device as fixed words of ours (a device a program named
    /// "desligado" reads `ON — device "desligado"`); and the start takes that very device (its serial), never another,
    /// also when it went away after the person allowed it (refused, the approval kept).
    #[test]
    fn a_named_sound_device_is_resolved_or_refused_and_its_state_is_a_fixed_word() {
        let dir = scratch("named-sound");
        let gone = Arc::new(Mutex::new(Vec::new()));
        let started = Arc::new(Mutex::new(Vec::new()));
        let (d, log) = daemon(Consent::Ask);
        let st = started.clone();
        let d = d.with_devices(lab_devices(gone.clone())).with_starter(Arc::new(move |o, _| {
            st.lock().unwrap().push((o.desktop_serial.clone(), o.mic_serial.clone()));
            Err(StartError::environment("no encoder"))
        }));
        let ask = |desktop: Value, mic: Value, name: &str| json!({"source": {"kind": "monitor", "connector": "DP-1"}, "path": dir.join(name), "desktop_audio": desktop, "mic": mic});
        // empty names, refused at the door, naming the field in the person's language
        let invalid = |field: &str| {
            trf(
                "Invalid value in {where}: {hint}",
                &[("where", field.to_string()), ("hint", tr("true, false or a device's name is expected").to_string())],
            )
        };
        for empty in ["", "   "] {
            let r = start(&d, &ask(json!(false), json!(empty), "e.mp4"));
            assert_eq!(
                (r["error"]["code"].as_i64(), r["error"]["message"].as_str()),
                (Some(-32602), Some(invalid("mic").as_str())),
                "mic {empty:?}: {r}"
            );
            let r = start(&d, &ask(json!(empty), json!(false), "e.mp4"));
            assert_eq!(
                (r["error"]["code"].as_i64(), r["error"]["message"].as_str()),
                (Some(-32602), Some(invalid("desktop_audio").as_str())),
                "desktop {empty:?}: {r}"
            );
        }
        // names that are no device, look-alikes of "off" included: refused before anyone is asked
        for name in ["Desligado", "desligado ", "off", "nao-existe", "desliga\u{200b}do", "lab-sink"] {
            let r = start(&d, &ask(json!(false), json!(name), "n.mp4"));
            assert_eq!(r["error"]["code"], -32602, "mic {name:?}: {r}");
        }
        assert_eq!(start(&d, &ask(json!("lab-mic"), json!(false), "n.mp4"))["error"]["code"], -32602, "a source is not the computer's sound");
        assert!(log.lock().unwrap().is_empty(), "nobody was asked: {:?}", log.lock().unwrap());
        assert!(lock(&d.pending).is_none());
        // a device a program named "desligado" exists: the line says it is ON, the name in quotes
        assert_eq!(start(&d, &ask(json!(false), json!("desligado"), "d.mp4"))["error"]["code"], CONSENT_REQUIRED);
        let (what, facts) = match log.lock().unwrap().last() {
            Some(Event::ConsentRequested { what, facts, .. }) => (what.clone(), facts.clone()),
            other => panic!("{other:?}"),
        };
        assert_eq!(facts.mic, trf("ON — device {name}", &[("name", "\"desligado\"".into())]));
        assert_eq!(facts.desktop_audio, tr("off"));
        assert!(what.contains(&facts.mic) && what.contains(&format!("{}: {}", tr("Desktop sound"), tr("off"))), "{what}");
        assert!(facts.mic.starts_with(tr("ON — device {name}").split('{').next().unwrap()), "the state is our word, first");
        // the defaults read ON too, with no name
        assert_eq!(audio_text(&Some(AudioChoice::Default)), tr("ON — the default device"));
        // the start takes the devices by serial: the person allows "lab-mic" with "lab-sink"
        let both = ask(json!("lab-sink"), json!("lab-mic"), "b.mp4");
        assert_eq!(start(&d, &both)["error"]["code"], CONSENT_REQUIRED);
        assert_eq!(approve(&d, &token_of(&log))["result"]["approved"], true);
        // the microphone goes away after the yes: the start is refused (never the default device), the approval kept
        gone.lock().unwrap().push("lab-mic".into());
        let r = start(&d, &both);
        assert_eq!(r["error"]["code"], -32602, "{r}");
        assert!(started.lock().unwrap().is_empty(), "nothing started without the device");
        gone.lock().unwrap().clear();
        assert_eq!(message(&start(&d, &both)), "no encoder", "the approval was kept for when it is back");
        assert_eq!(started.lock().unwrap().last(), Some(&(Some("41".to_string()), Some("42".to_string()))), "by serial");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The executable is read when the connection is accepted and checked again when the process asks and when an
    /// approval is used: a process that ran another file since (the critic's: connect, fork, the parent exec()s
    /// /usr/bin/sleep while the child keeps the socket) is refused and nobody is asked; an approval is used only by a
    /// process running the very executable that asked (dropped otherwise).
    #[test]
    fn a_program_that_runs_another_executable_after_connecting_is_refused() {
        let dir = scratch("exec-spoof");
        let (d, log) = daemon(Consent::Ask);
        let me = std::process::id();
        let start = process_start(me).unwrap();
        let mine = exe_of(me).unwrap();
        let (base, _b) = conn(1, my_uid());
        let accepted = |exe: Option<Exe>| ConnCtx { pid: Some(me), start: Some(start), exe, ..open_conn(1, my_uid()) };
        // it connected as python3 and runs this test binary now
        let python = Exe { path: "/usr/bin/python3".into(), dev: mine.dev, ino: mine.ino.wrapping_add(1) };
        let r = call_from(&d, &accepted(Some(python)), "record.start", start_params(&dir.join("a.mp4")));
        assert_eq!(r["error"]["message"], program_changed().1, "{r}");
        // it hid its executable when connecting and shows one now: refused too
        let r = call_from(&d, &accepted(None), "record.start", start_params(&dir.join("a.mp4")));
        assert_eq!(r["error"]["message"], program_changed().1, "{r}");
        assert!(log.lock().unwrap().is_empty(), "nobody was asked");
        // the same executable: asked, shown by the path read when it connected
        let honest = accepted(Some(mine.clone()));
        let r = call_from(&d, &honest, "record.start", start_params(&dir.join("a.mp4")));
        let id = r["error"]["data"]["request_id"].as_str().unwrap().to_string();
        assert!(matches!(log.lock().unwrap().last(), Some(Event::ConsentRequested { facts, .. }) if facts.program.contains(&mine.path)));
        // approved; used by a process that runs another file than the one that asked: refused, the approval dropped
        lock(&d.pending).as_mut().unwrap().approved = true;
        lock(&d.pending).as_mut().unwrap().exe = Some(Exe { ino: mine.ino.wrapping_add(1), ..mine.clone() });
        let mut again = start_params(&dir.join("a.mp4"));
        again["request_id"] = json!(id);
        assert_eq!(call_from(&d, &honest, "record.start", again)["error"]["message"], program_changed().1);
        assert!(lock(&d.pending).is_none(), "the approval is gone");
        drop(base);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A request sent on a connection by another process than the one that connected (a child it shared the socket
    /// with, as in the critic's fork + exec) is refused and the connection closed, by the kernel's word on who sent each
    /// piece (`SCM_CREDENTIALS`); the process that connected, on the same kind of connection, is answered.
    #[test]
    fn a_request_from_another_process_on_the_connection_is_refused() {
        use std::os::fd::OwnedFd;
        let dir = scratch("other-sender");
        let sock = dir.join("kalango").join("cast.sock");
        let listener = bind(&sock).unwrap();
        let (d, _log) = daemon(Consent::Ask);
        let d = Arc::new(d);
        let d2 = d.clone();
        std::thread::spawn(move || d2.serve(listener));
        let line = json!({"jsonrpc": "2.0", "id": 1, "method": "record.status", "params": {}}).to_string();
        // from this process: answered
        let mut mine = UnixStream::connect(&sock).unwrap();
        mine.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        writeln!(mine, "{line}").unwrap();
        let mut reply = String::new();
        BufReader::new(mine.try_clone().unwrap()).read_line(&mut reply).unwrap();
        assert!(reply.contains("\"result\""), "{reply}");
        // from a child that holds a copy of the connection (its standard input): refused, and closed
        let theirs = UnixStream::connect(&sock).unwrap();
        theirs.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        std::thread::sleep(Duration::from_millis(100));
        let status = std::process::Command::new("/bin/sh")
            .args(["-c", "printf '%s\\n' \"$REQ\" >&0"])
            .env("REQ", &line)
            .stdin(std::process::Stdio::from(OwnedFd::from(theirs.try_clone().unwrap())))
            .status()
            .unwrap();
        assert!(status.success());
        let mut r = BufReader::new(theirs);
        let mut reply = String::new();
        r.read_line(&mut reply).unwrap();
        assert!(reply.contains(tr("A request came from another process than the one that connected: the connection is closed")), "{reply}");
        let mut more = String::new();
        assert_eq!(r.read_line(&mut more).unwrap(), 0, "closed");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Fail closed on who sent the data: no sender said, pid 0, another process, or descriptors attached, and nothing is
    /// served. Descriptors a peer attaches (`SCM_RIGHTS`, on every write) are closed at once and drop the connection: the
    /// service's descriptors stay as they were.
    #[test]
    fn data_without_its_sender_or_with_descriptors_is_refused_and_their_descriptors_closed() {
        let peer = Some(42);
        let ok = |sender| Received { sender, descriptors: false };
        assert!(from_the_peer(&ok(Some(42)), peer));
        assert!(!from_the_peer(&ok(None), peer), "no sender said");
        assert!(!from_the_peer(&ok(Some(0)), peer), "pid 0");
        assert!(!from_the_peer(&ok(Some(43)), peer), "another process");
        assert!(!from_the_peer(&ok(Some(42)), None), "no peer known");
        assert!(!from_the_peer(&Received { sender: Some(42), descriptors: true }, peer), "descriptors attached");
        // a socket without SO_PASSCRED: the kernel says nothing
        let (a, mut b) = UnixStream::pair().unwrap();
        b.write_all(b"x\n").unwrap();
        let mut buf = [0u8; 16];
        assert_eq!(read_with_sender(&a, &mut buf).unwrap(), (2, Received { sender: None, descriptors: false }));
        // through the service: a peer that attaches a descriptor of a marked file to every write
        let dir = scratch("scm-rights");
        let marker = dir.join("marker");
        std::fs::write(&marker, b"").unwrap();
        let open_markers =
            || std::fs::read_dir("/proc/self/fd").unwrap().filter_map(|e| std::fs::read_link(e.ok()?.path()).ok()).filter(|p| *p == marker).count();
        let sock = dir.join("kalango").join("cast.sock");
        let listener = bind(&sock).unwrap();
        let (d, _log) = daemon(Consent::Ask);
        let d = Arc::new(d);
        let d2 = d.clone();
        std::thread::spawn(move || d2.serve(listener));
        let line = format!("{}\n", json!({"jsonrpc": "2.0", "id": 1, "method": "record.status", "params": {}}));
        for _ in 0..20 {
            let s = UnixStream::connect(&sock).unwrap();
            s.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
            let file = std::fs::File::open(&marker).unwrap();
            for _ in 0..10 {
                if send_with_fds(&s, line.as_bytes(), &[file.as_raw_fd(); 4]).is_err() {
                    break;
                }
            }
            drop(file);
            let mut reply = String::new();
            BufReader::new(&s).read_line(&mut reply).unwrap();
            assert!(reply.contains(tr("A request came from another process than the one that connected: the connection is closed")), "{reply}");
        }
        std::thread::sleep(Duration::from_millis(200));
        assert_eq!(open_markers(), 0, "the service kept none of the descriptors it was sent");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Sends `data` with `fds` attached (`SCM_RIGHTS`), as a hostile peer would.
    fn send_with_fds(s: &UnixStream, data: &[u8], fds: &[libc::c_int]) -> std::io::Result<()> {
        let mut space = [0u64; 16];
        let mut iov = libc::iovec { iov_base: data.as_ptr() as *mut _, iov_len: data.len() };
        // SAFETY: a zeroed msghdr is valid; it points at buffers that outlive the call, and the control message is built
        // inside `space` with the CMSG_* macros (which stay within `msg_controllen`).
        unsafe {
            let mut msg: libc::msghdr = std::mem::zeroed();
            msg.msg_iov = &mut iov;
            msg.msg_iovlen = 1;
            msg.msg_control = space.as_mut_ptr().cast();
            msg.msg_controllen = libc::CMSG_SPACE(std::mem::size_of_val(fds) as u32) as _;
            let c = libc::CMSG_FIRSTHDR(&msg);
            (*c).cmsg_level = libc::SOL_SOCKET;
            (*c).cmsg_type = libc::SCM_RIGHTS;
            (*c).cmsg_len = libc::CMSG_LEN(std::mem::size_of_val(fds) as u32) as _;
            std::ptr::copy_nonoverlapping(fds.as_ptr(), libc::CMSG_DATA(c).cast::<libc::c_int>(), fds.len());
            if libc::sendmsg(s.as_raw_fd(), &msg, libc::MSG_NOSIGNAL) < 0 {
                return Err(std::io::Error::last_os_error());
            }
        }
        Ok(())
    }

    /// A connection whose process has ended (its pidfd says so) is somebody else's now: nothing is asked or allowed on
    /// it. Without a pidfd, the program line says it is not verified.
    #[test]
    fn a_connection_whose_process_ended_asks_nothing_and_no_pidfd_is_not_verified() {
        use std::os::fd::FromRawFd;
        let dir = scratch("ended");
        let (d, log) = daemon(Consent::Ask);
        let mut child = std::process::Command::new("/bin/true").spawn().unwrap();
        let pid = child.id();
        // SAFETY: pidfd_open returns a new descriptor (or -1); nothing else owns it.
        let fd = unsafe { libc::syscall(libc::SYS_pidfd_open, pid as libc::c_int, 0) } as libc::c_int;
        assert!(fd >= 0);
        // SAFETY: `fd` was just opened for us above.
        let pidfd = Arc::new(unsafe { std::os::fd::OwnedFd::from_raw_fd(fd) });
        let start = process_start(pid).unwrap_or(1);
        child.wait().unwrap();
        let gone = ConnCtx { pid: Some(pid), start: Some(start), exe: None, pidfd: Some(pidfd), ..open_conn(1, my_uid()) };
        let r = call_from(&d, &gone, "record.start", start_params(&dir.join("a.mp4")));
        assert_eq!(r["error"]["code"], -32000, "{r}");
        assert!(r["error"]["message"]
            .as_str()
            .unwrap()
            .contains(&tr("The program that connected has ended: another process holds its connection. Nothing is asked or allowed")[..20]));
        assert!(log.lock().unwrap().is_empty());
        // this process, known without a pidfd: asked, and said not verified
        let me = std::process::id();
        let exe = exe_of(me);
        let unverified = ConnCtx { pid: Some(me), start: process_start(me), exe: exe.clone(), pidfd: None, ..open_conn(2, my_uid()) };
        assert_eq!(call_from(&d, &unverified, "record.start", start_params(&dir.join("b.mp4")))["error"]["code"], CONSENT_REQUIRED);
        let expected = trf("pid {pid} · {exe} (not verified)", &[("exe", quote_short(&exe.unwrap().path)), ("pid", me.to_string())]);
        assert!(matches!(log.lock().unwrap().last(), Some(Event::ConsentRequested { facts, .. }) if facts.program == expected));
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The dialog says who asks, from what the kernel says of the process at the other end: its executable
    /// (`/proc/<pid>/exe`, never a name it set) and pid; the window is "Kalango Cast"; a process that cannot be told is
    /// "an unknown program". A `request_id` that is not text is refused, never taken for none.
    #[test]
    fn the_dialog_says_which_program_asks_and_a_request_id_is_text() {
        let dir = scratch("who-asks");
        let sock = dir.join("kalango").join("cast.sock");
        let listener = bind(&sock).unwrap();
        let (d, log) = daemon(Consent::Ask);
        let d = Arc::new(d);
        let d2 = d.clone();
        std::thread::spawn(move || d2.serve(listener));
        assert_eq!(request(&sock, "record.start", start_params(&dir.join("a.mp4"))).unwrap()["error"]["code"], CONSENT_REQUIRED);
        let program = |log: &Mutex<Vec<Event>>| match log.lock().unwrap().last() {
            Some(Event::ConsentRequested { facts, .. }) => facts.program.clone(),
            other => panic!("{other:?}"),
        };
        let me = std::process::id();
        let exe = std::fs::read_link("/proc/self/exe").unwrap();
        assert_eq!(program(&log), trf("pid {pid} · {exe}", &[("exe", quote_short(&exe.to_string_lossy())), ("pid", me.to_string())]));
        // and it is the first line of what the person reads in full
        match log.lock().unwrap().last() {
            Some(Event::ConsentRequested { what, facts, .. }) => {
                assert_eq!(what.lines().next().unwrap(), format!("{}: {}", tr("Program"), facts.program))
            }
            other => panic!("{other:?}"),
        }
        // a process whose executable cannot be seen (no such pid now, as one that hides it): said plainly
        let (ghost, _g) = conn(1, my_uid());
        call_from(&d, &ghost, "record.start", start_params(&dir.join("b.mp4")));
        assert_eq!(program(&log), trf("pid {pid} · a program that does not let its executable be seen", &[("pid", "10001".into())]));
        assert_eq!(program_of(None, false, None, true), tr("an unknown program"));
        assert_eq!(program_of(Some((42, 1)), true, None, true), trf("pid {pid} · Kalango Cast", &[("pid", "42".into())]));
        // a pid given to another process since (another start) is not read as the one that asked
        let start = process_start(me).unwrap();
        assert_eq!(exe_now(me, start + 1), None);
        assert_eq!(exe_now(me, start), exe_of(me));
        // request_id: text or nothing
        for bad in [json!(7), json!(null), json!(["x"]), json!({"id": "x"}), json!(true)] {
            let mut p = start_params(&dir.join("c.mp4"));
            p["request_id"] = bad.clone();
            let r = call_from(&d, &ghost, "record.start", p);
            assert_eq!(r["error"]["code"], -32602, "{bad}: {r}");
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A request that names a `request_id` is that request or nothing: a made-up id (or one of a request that is gone) is
    /// refused at once, before the compositor is asked, and is never a new question; asking again for the held request
    /// does not ask the compositor again either (it was described when it was asked).
    #[test]
    fn a_made_up_request_id_never_reaches_the_compositor() {
        let dir = scratch("bogus-id");
        let asked = Arc::new(AtomicUsize::new(0));
        let a2 = asked.clone();
        let list: SourceList = Arc::new(move || {
            a2.fetch_add(1, Ordering::SeqCst);
            Ok(cast_capture::Sources {
                monitors: vec![],
                windows: vec![cast_capture::Window { id: 7, title: "Notes".into(), app_id: "editor".into() }],
                cameras: Vec::new(),
            })
        });
        let (d, log) = daemon(Consent::Ask);
        let d = d.with_sources(list);
        let window = |name: &str| json!({"source": {"kind": "window", "id": 7}, "path": dir.join(name)});
        let (asker, _a) = conn(1, my_uid());
        let first = call_from(&d, &asker, "record.start", window("a.mp4"));
        let id = first["error"]["data"]["request_id"].as_str().unwrap().to_string();
        assert_eq!(asked.load(Ordering::SeqCst), 1);
        let gone = tr("This request is no longer waiting: it was answered, replaced or has expired. Ask again");
        let (other, _o) = conn(2, my_uid());
        for i in 0..300 {
            let mut p = window(&format!("w{i}.mp4"));
            p["request_id"] = json!(format!("{i:016x}"));
            let who = if i % 2 == 0 { &asker } else { &other };
            assert_eq!(call_from(&d, who, "record.start", p)["error"]["message"], gone);
        }
        // asking again for the held one, as the program that asked, many times
        for _ in 0..300 {
            assert_eq!(call_from(&d, &asker, "record.start", window("a.mp4"))["error"]["data"]["request_id"], id.as_str());
        }
        assert_eq!(asked.load(Ordering::SeqCst), 1, "the compositor was asked once, for the one question");
        assert_eq!(log.lock().unwrap().iter().filter(|e| matches!(e, Event::ConsentRequested { .. })).count(), 1);
        assert_eq!(lock(&d.pending).as_ref().map(|p| p.id.clone()), Some(id));
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A program that asks again for its request (by its id, as `kalango-cast rpc record.start` does while it waits) is
    /// told how it ended, each case in its own words and code (critic r1: a denial read "answered, replaced or expired"):
    /// denied, expired, replaced by another program's, withdrawn; an id never given stays the old catch-all.
    #[test]
    fn asking_again_says_how_the_request_ended() {
        let dir = scratch("ended");
        let ttl = Duration::from_millis(400);
        let ask_again = |d: &Daemon, who: &ConnCtx, id: &str, name: &str| {
            let mut p = start_params(&dir.join(name));
            p["request_id"] = json!(id);
            call_from(d, who, "record.start", p)
        };
        let held = |d: &Daemon, who: &ConnCtx, name: &str| {
            let r = call_from(d, who, "record.start", start_params(&dir.join(name)));
            assert_eq!(r["error"]["code"], CONSENT_REQUIRED, "{r}");
            r["error"]["data"]["request_id"].as_str().unwrap().to_string()
        };
        let quick = Limits { ttl, prompt_gap: Duration::ZERO, read_time: Duration::ZERO, deny_backoff: Duration::ZERO, ..Limits::default() };
        // denied
        let (d, log) = daemon(Consent::Ask);
        let d = d.with_limits(quick);
        let (asker, _a) = conn(1, my_uid());
        let id = held(&d, &asker, "a.mp4");
        assert_eq!(call(&d, "consent.deny", json!({"token": token_of(&log)}))["result"]["denied"], true);
        let r = ask_again(&d, &asker, &id, "a.mp4");
        assert_eq!((r["error"]["code"].clone(), r["error"]["data"]["ended"].clone()), (json!(DENIED), json!("denied")), "{r}");
        assert_eq!(r["error"]["message"], tr("The person denied this request: nothing was recorded"));
        // expired (nobody touched it meanwhile)
        let (d, _log) = daemon(Consent::Ask);
        let d = d.with_limits(quick);
        let id = held(&d, &asker, "b.mp4");
        std::thread::sleep(ttl + Duration::from_millis(100));
        let r = ask_again(&d, &asker, &id, "b.mp4");
        assert_eq!((r["error"]["code"].clone(), r["error"]["data"]["ended"].clone()), (json!(EXPIRED), json!("expired")), "{r}");
        // replaced by another program's question
        let (d, _log) = daemon(Consent::Ask);
        let d = d.with_limits(quick);
        let id = held(&d, &asker, "c.mp4");
        let (other, _o) = conn(2, my_uid());
        let _theirs = held(&d, &other, "d.mp4");
        let r = ask_again(&d, &asker, &id, "c.mp4");
        assert_eq!((r["error"]["code"].clone(), r["error"]["data"]["ended"].clone()), (json!(REPLACED), json!("replaced")), "{r}");
        // withdrawn by its program
        let (d, _log) = daemon(Consent::Ask);
        let d = d.with_limits(quick);
        let id = held(&d, &asker, "e.mp4");
        assert_eq!(call_from(&d, &asker, "consent.cancel", json!({"request_id": id}))["result"]["cancelled"], true);
        let r = ask_again(&d, &asker, &id, "e.mp4");
        assert_eq!((r["error"]["code"].clone(), r["error"]["data"]["ended"].clone()), (json!(WITHDRAWN), json!("withdrawn")), "{r}");
        // an id that was never given: the catch-all, no "ended"
        let r = ask_again(&d, &asker, "0123456789abcdef", "e.mp4");
        assert_eq!(r["error"]["code"], -32000, "{r}");
        assert!(r["error"]["data"]["ended"].is_null(), "{r}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A question on the screen is never changed under the person's click, by the program that asked it either (the
    /// critic's swap: the same file name in another folder, the microphone on, ten minutes of replay, 2 s later): it is
    /// refused for `read_time`, from that program's every connection; then it is a new question (the old one withdrawn,
    /// announced). A program that changes its mind withdraws its question (`consent.cancel`, by its id: the dialog is
    /// told), and its next one still waits for the person to have read the first. The facts say the whole destination,
    /// and the ISO files and the replay buffer when asked.
    #[test]
    fn a_question_on_the_screen_is_never_swapped_by_its_own_program() {
        let dir = scratch("swap");
        let read_time = Duration::from_millis(600);
        let (d, log) = daemon(Consent::Ask);
        let d = d.with_limits(Limits { prompt_gap: Duration::from_millis(100), read_time, ..Limits::default() });
        let (asker, _a) = conn(1, my_uid());
        // the same program on another connection (same process)
        let again = ConnCtx { id: 99, uid: asker.uid, pid: asker.pid, start: asker.start, exe: None, pidfd: None, out: asker.out.clone() };
        let q1 = start_params(&dir.join("Cast.mp4"));
        let mut q2 = start_params(&dir.join("Sync-Publico").join("Cast.mp4"));
        q2["mic"] = json!(true);
        q2["replay_s"] = json!(600);
        q2["iso_audio"] = json!(true);
        let first = call_from(&d, &asker, "record.start", q1.clone());
        let q1_id = first["error"]["data"]["request_id"].as_str().unwrap().to_string();
        let facts = |log: &Mutex<Vec<Event>>| match log.lock().unwrap().iter().rev().find(|e| matches!(e, Event::ConsentRequested { .. })) {
            Some(Event::ConsentRequested { facts, .. }) => facts.clone(),
            _ => panic!("no question"),
        };
        let f1 = facts(&log);
        assert_eq!(f1.file, quote(&dir.join("Cast.mp4").to_string_lossy()), "the whole destination");
        assert_eq!((f1.iso_audio.as_str(), f1.replay.as_str()), ("", ""));
        // 2 s later (its turn is back): refused, from either connection, and the question on the screen stays
        std::thread::sleep(Duration::from_millis(150));
        let own = tr("Your question is still on the person's screen and is not changed while they read it: withdraw it (consent.cancel) or wait for the answer");
        for who in [&asker, &again] {
            let r = call_from(&d, who, "record.start", q2.clone());
            assert_eq!((r["error"]["code"].clone(), r["error"]["message"].clone()), (json!(BUSY), json!(own)), "{r}");
        }
        assert_eq!(lock(&d.pending).as_ref().map(|p| p.id.clone()), Some(q1_id.clone()));
        assert_eq!(log.lock().unwrap().len(), 1, "nothing sent to the window");
        // read long enough: a new question, the old one withdrawn first (announced), with its own facts
        std::thread::sleep(read_time);
        let second = call_from(&d, &asker, "record.start", q2.clone());
        let q2_id = second["error"]["data"]["request_id"].as_str().unwrap().to_string();
        assert_ne!(q2_id, q1_id);
        assert!(matches!(&log.lock().unwrap()[1], Event::ConsentSuperseded { request_id } if *request_id == q1_id));
        let f2 = facts(&log);
        assert_eq!(f2.file, quote(&dir.join("Sync-Publico").join("Cast.mp4").to_string_lossy()));
        assert_eq!(f2.iso_audio, tr("one per sound, next to the file"));
        assert_eq!(f2.replay, trf("the last {n} s in memory (not on disk), saved as a clip only when asked", &[("n", "600".into())]));
        // withdrawing: only by the request's id; the dialog is told; the next question waits for the read time
        let gone = tr("This request is no longer waiting: it was answered, replaced or has expired. Ask again");
        assert_eq!(call_from(&d, &asker, "consent.cancel", json!({"request_id": q1_id}))["error"]["message"], gone, "an old id");
        assert_eq!(call_from(&d, &asker, "consent.cancel", json!({}))["error"]["code"], -32602);
        let (other, _o) = conn(2, my_uid());
        assert_eq!(call_from(&d, &other, "consent.cancel", json!({"request_id": "0".repeat(16)}))["error"]["message"], gone);
        assert!(lock(&d.pending).is_some());
        assert_eq!(call_from(&d, &asker, "consent.cancel", json!({"request_id": q2_id}))["result"]["cancelled"], true);
        assert!(lock(&d.pending).is_none());
        assert!(matches!(log.lock().unwrap().last(), Some(Event::ConsentSuperseded { request_id }) if *request_id == q2_id));
        std::thread::sleep(Duration::from_millis(150));
        assert_eq!(call_from(&d, &asker, "record.start", q1.clone())["error"]["code"], TOO_MANY, "not before the person read the withdrawn one");
        std::thread::sleep(read_time);
        assert_eq!(call_from(&d, &asker, "record.start", q1)["error"]["code"], CONSENT_REQUIRED);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// After the person's no, the program that asked waits before it may ask again, twice as long after each no in a
    /// row (a program that asks again right after each "Deny" no longer gets a question every 2 s); "deny and do not ask
    /// again" (`"again": false`) leaves it unasked while the service runs. Another program, and the window, are not held
    /// back; a yes ends the row.
    #[test]
    fn a_no_makes_the_program_wait_and_do_not_ask_again_is_kept() {
        let dir = scratch("backoff");
        let base = Duration::from_millis(300);
        let (d, log) = daemon(Consent::Ask);
        // the window: the app that started the service (conn 3's process); the person answers on the terminal here
        let window = Peer { pid: 10_003, uid: my_uid(), start: Some(1), exe: None };
        let d = d
            .with_limits(Limits { prompt_gap: Duration::ZERO, read_time: Duration::ZERO, deny_backoff: base, ..Limits::default() })
            .with_owner(Some(window));
        let (nagger, _n) = conn(1, my_uid());
        let (other, _o) = conn(2, my_uid());
        let (ui, _u) = conn(3, my_uid());
        let token = |log: &Mutex<Vec<Event>>| match log.lock().unwrap().iter().rev().find(|e| matches!(e, Event::ConsentRequested { .. })) {
            Some(Event::ConsentRequested { token, .. }) => token.clone(),
            _ => panic!("no question"),
        };
        let ask = |who: &ConnCtx, name: &str| call_from(&d, who, "record.start", start_params(&dir.join(name)));
        assert_eq!(ask(&nagger, "a.mp4")["error"]["code"], CONSENT_REQUIRED);
        assert_eq!(call_from(&d, &ui, "consent.deny", json!({"token": token(&log), "again": "no"}))["error"]["code"], -32602);
        assert_eq!(call_from(&d, &ui, "consent.deny", json!({"token": token(&log)}))["result"]["denied"], true);
        // at once: told to wait; another program is not held back
        let r = ask(&nagger, "a.mp4");
        assert_eq!(r["error"]["code"], TOO_MANY, "{r}");
        assert!(r["error"]["message"].as_str().unwrap().contains(" s"), "{r}");
        assert_eq!(ask(&other, "o.mp4")["error"]["code"], CONSENT_REQUIRED);
        assert_eq!(call_from(&d, &ui, "consent.deny", json!({"token": token(&log)}))["result"]["denied"], true);
        // after the wait it may ask; a second no doubles it
        std::thread::sleep(base + Duration::from_millis(50));
        assert_eq!(ask(&nagger, "a.mp4")["error"]["code"], CONSENT_REQUIRED);
        assert_eq!(call_from(&d, &ui, "consent.deny", json!({"token": token(&log)}))["result"]["denied"], true);
        std::thread::sleep(base + Duration::from_millis(50));
        assert_eq!(ask(&nagger, "a.mp4")["error"]["code"], TOO_MANY, "twice as long after the second no");
        std::thread::sleep(base);
        assert_eq!(ask(&nagger, "a.mp4")["error"]["code"], CONSENT_REQUIRED);
        // a yes ends the row: the next no waits the first wait again
        assert_eq!(call_from(&d, &ui, "consent.approve", json!({"token": token(&log)}))["result"]["approved"], true);
        *lock(&d.pending) = None;
        assert_eq!(ask(&nagger, "b.mp4")["error"]["code"], CONSENT_REQUIRED);
        call_from(&d, &ui, "consent.deny", json!({"token": token(&log)}));
        std::thread::sleep(base + Duration::from_millis(50));
        // "deny and do not ask again": never again while the service runs, whatever the wait
        assert_eq!(ask(&nagger, "c.mp4")["error"]["code"], CONSENT_REQUIRED);
        assert_eq!(call_from(&d, &ui, "consent.deny", json!({"token": token(&log), "again": false}))["result"]["asked_again"], false);
        std::thread::sleep(deny_wait(base, 4) + Duration::from_millis(50));
        let r = ask(&nagger, "c.mp4");
        assert_eq!(r["error"]["code"], BLOCKED, "{r}");
        // the window's own request is the person's: never held back
        let mut mine = start_params(&dir.join("mine.mp4"));
        mine["mic"] = json!(false);
        assert_eq!(call_from(&d, &ui, "record.start", mine)["error"]["code"], CONSENT_REQUIRED);
        assert_eq!(deny_wait(Duration::from_secs(10), 1), Duration::from_secs(10));
        assert_eq!(deny_wait(Duration::from_secs(10), 3), Duration::from_secs(40));
        assert_eq!(deny_wait(Duration::from_secs(10), 40), DENY_MAX);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Each program has its own turn (one new question per `prompt_gap`), so one that asks all the time takes nobody
    /// else's; and a program's question is read before another program's replaces it (`read_time`): the newcomer is told
    /// to try again (-32006), before the compositor is asked.
    #[test]
    fn each_program_has_its_own_turn_and_a_question_is_read_before_another_replaces_it() {
        let dir = scratch("turns");
        let asked = Arc::new(AtomicUsize::new(0));
        let a2 = asked.clone();
        let list: SourceList = Arc::new(move || {
            a2.fetch_add(1, Ordering::SeqCst);
            Ok(cast_capture::Sources {
                monitors: vec![],
                windows: vec![cast_capture::Window { id: 7, title: "Notes".into(), app_id: "editor".into() }],
                cameras: Vec::new(),
            })
        });
        let read_time = Duration::from_millis(400);
        let (d, log) = daemon(Consent::Ask);
        let d = d.with_sources(list).with_limits(Limits { prompt_gap: Duration::from_secs(60), read_time, ..Limits::default() });
        let window = |name: &str| json!({"source": {"kind": "window", "id": 7}, "path": dir.join(name)});
        let (a, _a) = conn(1, my_uid());
        let (b, _b) = conn(2, my_uid());
        let (c, _c) = conn(3, my_uid());
        let first = call_from(&d, &a, "record.start", window("a.mp4"));
        let a_id = first["error"]["data"]["request_id"].as_str().unwrap().to_string();
        // another program at once: A's question is not replaced before it is read; not "too many" (B's turn is its own)
        let r = call_from(&d, &b, "record.start", window("b.mp4"));
        assert_eq!(r["error"]["code"], BUSY, "{r}");
        assert_eq!(asked.load(Ordering::SeqCst), 1, "refused before the compositor");
        assert_eq!(lock(&d.pending).as_ref().map(|p| p.id.clone()), Some(a_id.clone()));
        // A asking something else at once: its own question is not changed while the person reads it
        assert_eq!(call_from(&d, &a, "record.start", window("a2.mp4"))["error"]["code"], BUSY);
        // once A's question was there long enough, B's replaces it (announced) and takes B's turn
        std::thread::sleep(read_time);
        let r = call_from(&d, &b, "record.start", window("b.mp4"));
        assert_eq!(r["error"]["code"], CONSENT_REQUIRED, "{r}");
        assert!(matches!(&log.lock().unwrap()[1], Event::ConsentSuperseded { request_id } if *request_id == a_id));
        // and C, at once, waits for B's to be read
        assert_eq!(call_from(&d, &c, "record.start", window("c.mp4"))["error"]["code"], BUSY);
        assert_eq!(asked.load(Ordering::SeqCst), 2, "only the two questions asked the compositor");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A client asking again while it waits names its request (`request_id`, kept in its memory): such a request never
    /// makes a new one, which would replace whatever another program asked meanwhile, and a stale or wrong id is told so.
    #[test]
    fn a_request_that_names_one_never_makes_a_new_one() {
        let dir = scratch("retry-id");
        let (d, log) = daemon(Consent::Ask);
        let gone = tr("This request is no longer waiting: it was answered, replaced or has expired. Ask again");
        let (cli, _c) = conn(1, my_uid());
        let (other, _o) = conn(2, my_uid());
        let a = start_params(&dir.join("a.mp4"));
        let first = call_from(&d, &cli, "record.start", a.clone());
        let id = first["error"]["data"]["request_id"].as_str().unwrap().to_string();
        let mut again = a.clone();
        again["request_id"] = json!(id);
        // waiting: the same answer, no new code
        assert_eq!(call_from(&d, &cli, "record.start", again.clone())["error"]["data"]["request_id"], id.as_str());
        assert_eq!(log.lock().unwrap().len(), 1);
        // with that id, other parameters are not that request (and never replace it)
        let mut changed = start_params(&dir.join("b.mp4"));
        changed["request_id"] = json!(id);
        assert_eq!(call_from(&d, &cli, "record.start", changed)["error"]["message"], gone);
        assert_eq!(lock(&d.pending).as_ref().map(|p| p.id.clone()), Some(id.clone()), "the held request stays");
        // another program's request replaces it meanwhile: asking again with the old id is told so (replaced, in its own
        // words and code) and replaces nothing
        let replaced = Ended::Replaced.error();
        // (what goes on the wire: the words, and how it ended apart in `data.ended`)
        let replaced = (replaced.0, replaced.1.split(ENDED_MARK).next().unwrap_or_default().to_string());
        let theirs = call_from(&d, &other, "record.start", start_params(&dir.join("c.mp4")));
        let their_id = theirs["error"]["data"]["request_id"].as_str().unwrap().to_string();
        let r = call_from(&d, &cli, "record.start", again.clone());
        assert_eq!((r["error"]["code"].as_i64(), r["error"]["message"].as_str()), (Some(replaced.0), Some(replaced.1.as_str())), "{r}");
        assert_eq!(r["error"]["data"]["ended"], "replaced", "{r}");
        assert_eq!(lock(&d.pending).as_ref().map(|p| p.id.clone()), Some(their_id), "the other program's request stays");
        assert_eq!(log.lock().unwrap().iter().filter(|e| matches!(e, Event::ConsentRequested { .. })).count(), 2, "no third code");
        // nothing held at all: how it ended is still said
        *lock(&d.pending) = None;
        assert_eq!(call_from(&d, &cli, "record.start", again)["error"]["message"], replaced.1.as_str());
        assert!(lock(&d.pending).is_none());
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Processes whose pid is not known (another namespace gives 0) are never taken for one another: an approval asked
    /// by one of them goes only to whoever shows its id.
    #[test]
    fn unknown_processes_are_never_the_same_asker() {
        let dir = scratch("approval-unknown");
        let (d, log) = daemon(Consent::Ask);
        let params = start_params(&dir.join("a.mp4"));
        let (one, _a) = conn(1, my_uid());
        let one = ConnCtx { pid: None, start: None, ..one };
        let (two, _b) = conn(2, my_uid());
        let two = ConnCtx { pid: None, start: None, ..two };
        let first = call_from(&d, &one, "record.start", params.clone());
        let id = first["error"]["data"]["request_id"].as_str().unwrap().to_string();
        assert_eq!(approve(&d, &token_of(&log))["result"]["approved"], true);
        let two_r = call_from(&d, &two, "record.start", params.clone());
        assert_eq!(
            two_r["error"]["message"],
            tr("Another recording request was allowed and is about to start: try again in a moment"),
            "another unknown process: {two_r}"
        );
        let mut shown = params.clone();
        shown["request_id"] = json!(id);
        assert_ne!(call_from(&d, &one, "record.start", shown)["error"]["code"], CONSENT_REQUIRED, "with the id it was given");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A process that ended and whose pid was given to another one is not the one that asked (the start differs): the
    /// terminal's way, a new process sending the request again, goes with the request's id, which the approval says.
    #[test]
    fn a_reused_pid_is_not_the_one_that_asked() {
        let dir = scratch("approval-reused");
        let (d, log) = daemon(Consent::Ask);
        let params = start_params(&dir.join("a.mp4"));
        let (asker, _a) = conn(1, my_uid());
        let first = call_from(&d, &asker, "record.start", params.clone());
        let id = first["error"]["data"]["request_id"].as_str().unwrap().to_string();
        let ok = approve(&d, &token_of(&log));
        assert_eq!(ok["result"], json!({"approved": true}), "the id is not handed to whoever approves (a terminal)");
        // the same pid, another process (it started later)
        let (thief, _t) = conn(1, my_uid());
        let thief = ConnCtx { start: Some(2), ..thief };
        let stolen = call_from(&d, &thief, "record.start", params.clone());
        assert_eq!(
            stolen["error"]["message"],
            tr("Another recording request was allowed and is about to start: try again in a moment"),
            "a reused pid: {stolen}"
        );
        // the terminal: a new process, with the id
        let (terminal, _r) = conn(5, my_uid());
        let mut again = params.clone();
        again["request_id"] = json!(id);
        assert_ne!(call_from(&d, &terminal, "record.start", again)["error"]["code"], CONSENT_REQUIRED);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Who asks: a known process by pid and start; pid 0 (another namespace) or no start is unknown; inside the daemon,
    /// the daemon itself. A process's start is read from /proc.
    #[test]
    fn who_asks_is_known_only_by_pid_and_start() {
        let (c, _r) = conn(1, my_uid());
        assert_eq!(requester_of(Some(&c)), Some((10_001, 1)));
        assert_eq!(requester_of(Some(&ConnCtx { pid: Some(0), ..open_conn(2, my_uid()) })), None, "pid 0");
        assert_eq!(requester_of(Some(&ConnCtx { start: None, ..open_conn(3, my_uid()) })), None, "no start");
        assert_eq!(requester_of(None), Some((0, 0)));
        let mine = process_start(std::process::id()).expect("this process's start");
        assert_eq!(process_start(std::process::id()), Some(mine), "the same each time");
        assert!(mine > 0, "ticks since boot");
        let mut later = std::process::Command::new("sleep").arg("2").spawn().unwrap();
        let theirs = process_start(later.id()).expect("the child's start");
        assert!(theirs >= mine, "a process started later starts later: {theirs} < {mine}");
        let _ = (later.kill(), later.wait());
        assert!(process_start(u32::MAX).is_none());
    }

    /// A daemon started by hand (no secret) has no handler: the code goes to its terminal, and whoever holds it decides.
    /// Who asks, over the real socket: the connection's process by its pid and its real start (read when it connected),
    /// so an approval is for that very process. The same process, on another connection, uses it.
    #[test]
    fn who_asks_over_the_real_socket_is_this_very_process() {
        let dir = scratch("peer-start");
        let sock = dir.join("kalango").join("cast.sock");
        let listener = bind(&sock).unwrap();
        let (d, log) = daemon(Consent::Ask);
        let d = Arc::new(d);
        let d2 = d.clone();
        std::thread::spawn(move || d2.serve(listener));
        let params = start_params(&dir.join("a.mp4"));
        assert_eq!(request(&sock, "record.start", params.clone()).unwrap()["error"]["code"], CONSENT_REQUIRED);
        let me = std::process::id();
        let start = process_start(me).expect("this process's start");
        assert_eq!(lock(&d.pending).as_ref().and_then(|p| p.requester), Some((me, start)), "this process, by pid and start");
        assert_eq!(approve(&d, &token_of(&log))["result"]["approved"], true);
        // a reused pid (another start) would not be it; this process is
        let r = request(&sock, "record.start", params).unwrap();
        assert_ne!(r["error"]["code"], CONSENT_REQUIRED, "{r}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The peer of a connection: pid, uid and start of the process at the other end, the start kept only while a pidfd
    /// (Linux 6.5+) says that process is still the one holding the pid.
    #[test]
    fn the_peer_is_known_by_pid_uid_and_start_and_a_gone_one_has_no_start() {
        let (a, _b) = UnixStream::pair().unwrap();
        let me = std::process::id();
        assert_eq!(peer_process(&a), Some(Peer { pid: me, uid: my_uid(), start: process_start(me), exe: exe_of(me) }));
        assert!(exe_of(me).is_some_and(|e| e.path == std::fs::read_link("/proc/self/exe").unwrap().to_string_lossy()));
        if let Some(fd) = peer_pidfd(&a) {
            assert!(pidfd_alive(&fd), "this process is alive");
        }
        // a process that ended (and was reaped): its pidfd says it is gone
        let mut child = std::process::Command::new("sleep").arg("30").spawn().unwrap();
        // SAFETY: pidfd_open with a live child's pid and no flags; on success the new descriptor is ours.
        let raw = unsafe { libc::syscall(libc::SYS_pidfd_open, child.id() as libc::pid_t, 0) } as libc::c_int;
        assert!(raw >= 0, "pidfd_open (Linux 5.3+)");
        // SAFETY: `raw` is the new descriptor pidfd_open gave us, owned by nothing else.
        let fd = unsafe { <std::os::fd::OwnedFd as std::os::fd::FromRawFd>::from_raw_fd(raw) };
        assert!(pidfd_alive(&fd));
        let _ = (child.kill(), child.wait());
        assert!(!pidfd_alive(&fd), "gone");
        // the start read is kept unless the pidfd says the process was gone after the read
        assert_eq!(still_theirs(Some(7), Some(true)), Some(7));
        assert_eq!(still_theirs(Some(7), None), Some(7), "no pidfd (an older kernel): as read");
        assert_eq!(still_theirs(Some(7), Some(false)), None, "its pid may be another process's now");
        assert_eq!(still_theirs(None, Some(true)), None);
    }

    #[test]
    fn without_a_secret_the_terminal_gets_the_code() {
        let dir = scratch("fallback");
        let (d, log) = daemon(Consent::Ask);
        let params = start_params(&dir.join("a.mp4"));
        assert_eq!(start(&d, &params)["error"]["code"], CONSENT_REQUIRED);
        let t1 = token_of(&log);
        let (anyone, _in) = conn(1, my_uid());
        assert_eq!(call_from(&d, &anyone, "consent.approve", json!({"token": t1}))["result"]["approved"], true, "whoever holds the code");
        // nobody can become its handler, so the terminal keeps the codes
        assert_eq!(call_from(&d, &anyone, "consent.handler.register", json!({"secret": SECRET}))["error"]["code"], NOT_HANDLER);
        let b = start_params(&dir.join("b.mp4"));
        assert_eq!(start(&d, &b)["error"]["code"], CONSENT_REQUIRED);
        assert_ne!(token_of(&log), t1);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A daemon the app started never prints a code: with no handler registered (the app not there yet, or gone), a new
    /// request waits for one and is then refused, nobody may decide, and a handler that died takes no code with it to
    /// the terminal.
    #[test]
    fn with_a_secret_the_code_never_reaches_the_terminal() {
        let dir = scratch("no-terminal");
        let (d, log) = spawned_daemon();
        let (anyone, _in) = conn(9, my_uid());
        let params = start_params(&dir.join("a.mp4"));
        // nobody registered: the request waits for the handler, then is refused (not held, not printed)
        let t0 = Instant::now();
        let r = call_from(&d, &anyone, "record.start", params.clone());
        assert_eq!(r["error"]["code"], NO_HANDLER, "{r}");
        assert!(t0.elapsed() >= TEST_HANDLER_WAIT, "it waited for a handler: {:?}", t0.elapsed());
        assert!(t0.elapsed() < TEST_HANDLER_WAIT * 10, "the wait is bounded: {:?}", t0.elapsed());
        assert!(lock(&d.pending).is_none(), "nothing is held");
        assert!(log.lock().unwrap().is_empty(), "nothing reached the terminal: {:?}", log.lock().unwrap());
        // with no handler, nobody decides, not even with a code (there is none to have)
        assert_eq!(call_from(&d, &anyone, "consent.approve", json!({"token": "0".repeat(32)}))["error"]["code"], NOT_HANDLER);
        assert_eq!(call_from(&d, &anyone, "consent.deny", json!({"token": "0".repeat(32)}))["error"]["code"], NOT_HANDLER);
        assert_eq!(approve(&d, "x")["error"]["code"], NOT_HANDLER, "nor from inside without a connection");
        // a handler that registers and leaves (its connection closes): the next request waits and is refused again
        let (ui, mut ui_in) = conn(1, my_uid());
        assert_eq!(reg(&d, &ui, Some(SECRET))["result"]["registered"], true);
        assert_eq!(call_from(&d, &anyone, "record.start", params.clone())["error"]["code"], CONSENT_REQUIRED);
        let held = next_event(&mut ui_in);
        // its connection closes while the request is held: no decision is possible, and the code stays off the terminal
        d.connection_closed(1);
        drop(ui_in);
        let token = held["token"].as_str().unwrap().to_string();
        assert_eq!(call_from(&d, &anyone, "consent.approve", json!({"token": token}))["error"]["code"], NOT_HANDLER);
        assert_eq!(call_from(&d, &anyone, "record.start", params.clone())["error"]["code"], CONSENT_REQUIRED, "still held, still not approved");
        let b = start_params(&dir.join("b.mp4"));
        assert_eq!(call_from(&d, &anyone, "record.start", b.clone())["error"]["code"], NO_HANDLER);
        // a handler whose connection is dead without being closed is dropped on the first push, and the request with it
        let (ui2, ui2_in) = conn(2, my_uid());
        assert_eq!(reg(&d, &ui2, Some(SECRET))["result"]["registered"], true);
        drop(ui2_in);
        let c = start_params(&dir.join("c.mp4"));
        assert_eq!(call_from(&d, &anyone, "record.start", c)["error"]["code"], NO_HANDLER);
        assert!(lock(&d.pending).as_ref().is_none_or(|p| p.what.contains("\"a.mp4\"")), "the request nobody got is not held");
        assert!(!printed(&log, &token), "the held code never reached the terminal");
        assert!(!log.lock().unwrap().iter().any(|e| matches!(e, Event::ConsentRequested { .. })), "{:?}", log.lock().unwrap());
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A request that comes before the app registers (the daemon answers before the app has its secret) waits for it
    /// and reaches it; a request held when the handler's connection dropped is handed over when it registers again.
    #[test]
    fn a_request_that_comes_before_the_handler_waits_for_it() {
        let dir = scratch("late");
        let (d, log) = spawned_daemon();
        let d = Arc::new(d.with_limits(Limits { handler_wait: Duration::from_secs(5), ..Limits::default() }));
        let (asker, _a) = conn(7, my_uid());
        let params = start_params(&dir.join("a.mp4"));
        let d2 = d.clone();
        let t = std::thread::spawn(move || call_from(&d2, &asker, "record.start", params));
        std::thread::sleep(Duration::from_millis(200));
        assert!(lock(&d.pending).is_none(), "nothing is held (nor printed) before a handler is there");
        let (ui, mut ui_in) = conn(1, my_uid());
        assert_eq!(reg(&d, &ui, Some(SECRET))["result"]["registered"], true);
        let ev = next_event(&mut ui_in);
        assert_eq!(ev["type"], "consent_requested");
        let r = t.join().unwrap();
        assert_eq!(r["error"]["code"], CONSENT_REQUIRED, "{r}");
        assert_eq!(r["error"]["data"]["request_id"], ev["request_id"]);
        assert!(log.lock().unwrap().is_empty(), "the terminal heard nothing: {:?}", log.lock().unwrap());
        // the handler's connection drops and it registers again: the held request is handed over again, with the time
        // it has left (not a new request's whole time)
        assert_eq!(ev["ttl_s"], 120, "a new request: its whole time");
        d.connection_closed(1);
        let left = |d: &Daemon| lock(&d.pending).as_ref().map(|p| Duration::from_secs(120).saturating_sub(p.created.elapsed()).as_secs()).unwrap();
        lock(&d.pending).as_mut().unwrap().created -= Duration::from_secs(50);
        let expected = left(&d);
        let (ui2, mut ui2_in) = conn(2, my_uid());
        assert_eq!(reg(&d, &ui2, Some(SECRET))["result"]["registered"], true);
        let again = next_event(&mut ui2_in);
        assert_eq!(again["token"], ev["token"]);
        assert!((expected.saturating_sub(1)..=expected).contains(&again["ttl_s"].as_u64().unwrap()), "{again} vs {expected}");
        assert!(again["ttl_s"].as_u64().unwrap() <= 70, "{again}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn the_handler_works_over_the_real_socket_and_lifecycle_events_follow() {
        let dir = scratch("handler-sock");
        let sock = dir.join("kalango").join("cast.sock");
        let listener = bind(&sock).unwrap();
        let d = Arc::new(spawned_daemon().0);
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

    /// How long a request waits for a handler in these tests.
    const TEST_HANDLER_WAIT: Duration = Duration::from_millis(300);

    /// A daemon the app spawned: it holds a secret (consent goes through the handler only), and a log of what reaches
    /// its terminal (the app's log file).
    fn spawned_daemon() -> (Daemon, Arc<Mutex<Vec<Event>>>) {
        watch();
        let log = Arc::new(Mutex::new(Vec::new()));
        let l2 = log.clone();
        let d = Daemon::with_bus(Some("unix:path=/nonexistent/kalango-cast-test-bus".into()))
            .with_handler_secret(SECRET.into())
            .with_limits(Limits {
                handler_wait: TEST_HANDLER_WAIT,
                prompt_gap: Duration::ZERO,
                read_time: Duration::ZERO,
                deny_backoff: Duration::ZERO,
                ..Limits::default()
            })
            .with_devices(lab_devices(Arc::default()))
            .with_hook(Box::new(move |e| l2.lock().unwrap().push(e.clone())));
        (d, log)
    }

    /// Whether anything that reached the terminal holds `token` (an approval code).
    fn printed(log: &Mutex<Vec<Event>>, token: &str) -> bool {
        log.lock().unwrap().iter().any(|e| format!("{e:?}").contains(token))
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
        // a request comes: with no handler it is refused after the wait, its code shown to nobody (not the rogue, not
        // the terminal)
        let params = start_params(&dir.join("a.mp4"));
        assert_eq!(start(&d, &params)["error"]["code"], NO_HANDLER);
        assert!(log.lock().unwrap().is_empty(), "{:?}", log.lock().unwrap());
        rogue.out.lock().unwrap().set_nonblocking(true).unwrap();
        rogue_in.get_ref().set_nonblocking(true).unwrap();
        let mut line = String::new();
        assert!(rogue_in.read_line(&mut line).is_err() || line.is_empty(), "nothing was pushed to the rogue: {line:?}");
        // and the rogue cannot decide anything
        assert_eq!(call_from(&d, &rogue, "consent.approve", json!({"token": "0".repeat(32)}))["error"]["code"], NOT_HANDLER);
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
        assert_eq!(reg(&d, &rogue, Some(SECRET))["error"]["code"], HANDLER_TAKEN);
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
        let (secret, owner) = t.join().unwrap().unwrap();
        assert_eq!(secret, SECRET);
        // the app keeps its end while it lives: shut for writing is not gone; closed is
        let (tx, rx) = std::sync::mpsc::channel();
        let watcher = std::thread::spawn(move || {
            wait_until_owner_gone(&owner);
            let _ = tx.send(Instant::now());
        });
        assert!(rx.recv_timeout(Duration::from_millis(300)).is_err(), "the app is still there");
        let gone = Instant::now();
        drop(app_end);
        let seen = rx.recv_timeout(Duration::from_secs(5)).expect("the app's going is seen");
        assert!(seen.duration_since(gone) < Duration::from_millis(500), "at once: {:?}", seen.duration_since(gone));
        watcher.join().unwrap();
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
    fn the_error_and_the_pushed_request_carry_the_same_id_so_a_ui_can_tell_whose_it_is() {
        let dir = scratch("request-id");
        let (d, _log) = spawned_daemon();
        let (ui, mut ui_in) = conn(1, my_uid());
        call_from(&d, &ui, "consent.handler.register", json!({"secret": SECRET}));
        let r = start(&d, &start_params(&dir.join("a.mp4")));
        let ev = next_event(&mut ui_in);
        assert_eq!(r["error"]["code"], CONSENT_REQUIRED);
        assert_eq!(r["error"]["message"], "consent_required");
        let id = r["error"]["data"]["request_id"].as_str().unwrap();
        assert_eq!(id.len(), 16);
        assert_eq!(ev["request_id"], id);
        // how long it stays valid, as the code does (the same clock): a client waiting for the person waits that long
        assert!((119..=120).contains(&r["error"]["data"]["ttl_s"].as_u64().unwrap()), "{r}");
        // what is captured, apart, for the window to keep in view (the same words as the description)
        assert_eq!(
            ev["facts"],
            json!({
                "program": tr("an unknown program"),
                "source": trf("monitor {name}", &[("name", "\"DP-1\"".into())]),
                "desktop_audio": tr("ON — the default device"),
                // (no program's sound asked for: said empty, as the other optional lines)
                "app_audio": "",
                "media_audio": [],
                "mic": tr("ON — the default device"),
                "file": quote(&dir.join("a.mp4").to_string_lossy()),
                "iso_audio": "",
                "replay": "",
                // (a request without a connection is not the window's)
                "window": false,
                // (nor may it be allowed for longer: who asks is not known)
                "scopes": [],
                "grant_note": tr("the program does not let the service see its executable"),
            })
        );
        let what = ev["what"].as_str().unwrap();
        for key in ["source", "desktop_audio", "mic"] {
            assert!(what.contains(ev["facts"][key].as_str().unwrap()), "{key} is in the description too");
        }
        // the destination: the file and the folder, on lines of their own there
        assert!(what.contains(&quote("a.mp4")) && what.contains(&quote(&dir.to_string_lossy())), "{what}");
        assert!(!r.to_string().contains(ev["token"].as_str().unwrap()), "the id is not the code");
        // asking again for the same thing: same id, no new event
        let again = start(&d, &start_params(&dir.join("a.mp4")));
        assert_eq!(again["error"]["data"]["request_id"], id);
        // a different request has a different id
        let other = start(&d, &start_params(&dir.join("b.mp4")));
        assert_ne!(other["error"]["data"]["request_id"], id);
        // the window's own request is said to be its own
        let r = call_from(&d, &ui, "record.start", start_params(&dir.join("c.mp4")));
        assert_eq!(r["error"]["code"], CONSENT_REQUIRED, "{r}");
        let ev2 = loop {
            let e = next_event(&mut ui_in);
            if e["type"] == "consent_requested" && e["facts"]["file"].as_str().is_some_and(|f| f.contains("c.mp4")) {
                break e;
            }
        };
        assert_eq!(ev2["facts"]["window"], true, "{ev2}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn replacing_a_held_request_is_announced_not_silent() {
        let dir = scratch("superseded");
        let (d, log) = spawned_daemon();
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

    #[test]
    fn a_lost_source_is_an_event_the_app_can_show() {
        let e = Event::SourceLost {
            path: "/v/cena.mp4".into(),
            source: Source::Window { id: 7 },
            what: describe_source(
                &Source::Window { id: 7 },
                &Seen { windows: vec![(7, ("org.example.Editor".into(), "Doc".into()))], cameras: vec![] },
            ),
            error: "the stream was disconnected".into(),
        };
        assert_eq!(
            event_json(&e),
            json!({
                "type": "source_lost",
                "path": "/v/cena.mp4",
                "source": {"kind": "window", "id": 7},
                "what": trf("window {id} ({app}: {title})", &[("id", "7".into()), ("app", "\"org.example.Editor\"".into()), ("title", "\"Doc\"".into())]),
                "error": "the stream was disconnected"
            })
        );
        // the status lists them (empty when none)
        let st = serde_json::to_value(Status::default()).unwrap();
        assert_eq!(st["lost_sources"], json!([]));
    }

    #[test]
    fn a_bad_value_is_said_in_the_persons_language_naming_where_it_is() {
        let place = json!({"x": 0, "y": 0, "width": 640, "height": 360});
        let mon = json!({"kind": "monitor", "connector": "DP-1"});
        let layer = |extra: Value| {
            let mut l = json!({"source": mon, "place": place});
            for (k, v) in extra.as_object().unwrap() {
                l[k] = v.clone();
            }
            l
        };
        let scene = |l1: Value| json!({"width": 1280, "height": 720, "layers": [layer(json!({})), l1]});
        let invalid = |at: &str, hint: &str| trf("Invalid value in {where}: {hint}", &[("where", at.into()), ("hint", tr(hint).into())]);
        let whole = "a whole number from 0 up is expected";
        for (v, said) in [
            (scene(layer(json!({"place": {"x": 0, "y": 0, "width": -5, "height": 360}}))), invalid("scene.layers[1].place.width", whole)),
            (scene(layer(json!({"opacity": "a"}))), invalid("scene.layers[1].opacity", "a number is expected")),
            (
                scene(layer(json!({"chroma_key": {"color": [0, 300, 0]}}))),
                invalid("scene.layers[1].chroma_key.color[1]", "a whole number from 0 to 255 is expected"),
            ),
            (scene(layer(json!({"trim": {"left": -3}}))), invalid("scene.layers[1].trim.left", whole)),
            (
                scene(layer(json!({"background_blur": {"strength": "a"}}))),
                invalid("scene.layers[1].background_blur.strength", "a number is expected"),
            ),
            (scene(layer(json!({"background_blur": {"on": 1}}))), invalid("scene.layers[1].background_blur.on", "true or false is expected")),
            (json!({"width": "big", "height": 720, "layers": []}), invalid("scene.width", whole)),
            // inside a tagged object (a source, a mask): the one value serde names
            (scene(layer(json!({"source": {"kind": "window", "id": -1}}))), invalid("scene.layers[1].source.id", whole)),
            (scene(layer(json!({"mask": {"shape": "rect", "radius": "big"}}))), invalid("scene.layers[1].mask.radius", "a number is expected")),
            (
                json!({"width": 1280, "height": 720, "layers": [{"opacity": 1, "source": mon}]}),
                trf("Missing field {field} in {where}", &[("field", "place".into()), ("where", "scene.layers[0]".into())]),
            ),
            (
                scene(layer(json!({"mask": {"shape": "star"}}))),
                trf(
                    "Unknown value in {where}: {value} (accepted: {accepted})",
                    &[("where", "scene.layers[1].mask.shape".into()), ("value", "\"star\"".into()), ("accepted", "rect, ellipse, gradient".into())],
                ),
            ),
        ] {
            assert_eq!(param::<Scene>("scene", &v).unwrap_err(), (-32602, said), "{v}");
        }
        let fade = param::<crate::scene::Transition>("transition", &json!({"kind": "fade", "ms": -3})).unwrap_err().1;
        assert_eq!(fade, invalid("transition.ms", whole));
        let codec = param::<cast_core::VideoCodec>("codec", &json!("vp9")).unwrap_err().1;
        assert_eq!(
            codec,
            trf(
                "Unknown value in {where}: {value} (accepted: {accepted})",
                &[("where", "codec".into()), ("value", "\"vp9\"".into()), ("accepted", "h264, hevc".into())]
            )
        );
        assert_eq!(param::<Source>("source", &Value::Null).unwrap_err().1, trf("Invalid value in {where}", &[("where", "source".into())]));
        // a key that is no plain name is quoted (nothing in it can fake the text)
        assert_eq!(path_text("scene", &[Step::Key("a\u{202e}b".into()), Step::Index(2)]), format!("scene.{}[2]", quote_short("a\u{202e}b")));
        // through the requests: the app reads the reason, never serde's English
        let (d, _) = app_daemon(Consent::Ask);
        let d = d.with_sources(offered());
        let bad = scene(layer(json!({"place": {"x": 0, "y": 0, "width": -5, "height": 360}})));
        let at_x = invalid("scene.layers[1].place.width", whole);
        let r = call(&d, "preview.start", json!({"scene": bad, "secret": SECRET}));
        assert_eq!((r["error"]["code"].clone(), r["error"]["message"].clone()), (json!(-32602), json!(at_x)), "{r}");
        let r = call(&d, "record.start", json!({"scene": bad, "path": "/home/me/Videos/x.mp4"}));
        assert_eq!(r["error"]["message"], json!(at_x), "{r}");
        let r = call(
            &d,
            "record.start",
            json!({"source": {"kind": "area", "connector": "DP-1", "x": -1, "y": 0, "width": 9, "height": 9}, "path": "/home/me/Videos/x.mp4"}),
        );
        assert_eq!(r["error"]["message"], json!(invalid("source.x", whole)), "{r}");
    }

    /// This test process, connected and checked with its pidfd (as the service accepts a program it can be sure of).
    fn verified(pid: u32, id: u64) -> ConnCtx {
        use std::os::fd::FromRawFd;
        // SAFETY: pidfd_open with a pid and no flags; the descriptor is owned below.
        let fd = unsafe { libc::syscall(libc::SYS_pidfd_open, pid as libc::c_int, 0) } as libc::c_int;
        assert!(fd >= 0, "pidfd_open");
        // SAFETY: `fd` was just opened for us above.
        let pidfd = Arc::new(unsafe { std::os::fd::OwnedFd::from_raw_fd(fd) });
        ConnCtx { pid: Some(pid), start: process_start(pid), exe: exe_of(pid), pidfd: Some(pidfd), ..open_conn(id, my_uid()) }
    }

    /// The last question's code and facts.
    fn asked(log: &Mutex<Vec<Event>>) -> (String, Facts) {
        match log.lock().unwrap().iter().rev().find(|e| matches!(e, Event::ConsentRequested { .. })) {
            Some(Event::ConsentRequested { token, facts, .. }) => (token.clone(), facts.clone()),
            _ => panic!("nobody was asked"),
        }
    }

    fn approve_for(d: &Daemon, token: &str, scope: &str) -> Value {
        d.handle(&json!({"jsonrpc": "2.0", "id": 2, "method": "consent.approve", "params": {"token": token, "scope": scope}}).to_string()).unwrap()
    }

    fn questions(log: &Mutex<Vec<Event>>) -> usize {
        log.lock().unwrap().iter().filter(|e| matches!(e, Event::ConsentRequested { .. })).count()
    }

    fn auto(log: &Mutex<Vec<Event>>) -> Vec<&'static str> {
        log.lock().unwrap().iter().filter_map(|e| if let Event::ConsentAutoApproved { scope, .. } = e { Some(*scope) } else { None }).collect()
    }

    /// A long-running copy of `sleep` at `path` (with `extra` bytes after it: another file, the same program), and its
    /// connection as the service would check it.
    fn program_at(path: &Path, extra: &[u8], id: u64) -> (std::process::Child, ConnCtx) {
        let mut bytes = std::fs::read("/usr/bin/sleep").unwrap();
        bytes.extend_from_slice(extra);
        let _ = std::fs::remove_file(path);
        std::fs::write(path, bytes).unwrap();
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o700)).unwrap();
        program_with(path, &[], id, std::process::Command::new(path).arg("30"))
    }

    /// `cmd` run with only `env` (and a plain PATH): its connection as the service would check it, once it runs `exe`.
    fn program_with(exe: &Path, env: &[(&str, &str)], id: u64, cmd: &mut std::process::Command) -> (std::process::Child, ConnCtx) {
        let path = exe;
        cmd.env_clear().env("PATH", "/usr/bin:/bin").envs(env.iter().copied());
        // (a file just written can be "busy" for a moment: another test's fork held it open until its exec)
        let end = Instant::now() + Duration::from_secs(5);
        let child = loop {
            match cmd.spawn() {
                Err(e) if e.raw_os_error() == Some(libc::ETXTBSY) && Instant::now() < end => std::thread::sleep(Duration::from_millis(10)),
                other => break other.unwrap(),
            }
        };
        // (until it runs the copy: its exe is the copy, not this test)
        let end = Instant::now() + Duration::from_secs(5);
        while exe_of(child.id()).is_none_or(|e| e.path != path.display().to_string()) {
            assert!(Instant::now() < end, "it never ran");
            std::thread::sleep(Duration::from_millis(5));
        }
        // (and until its environment is there: the kernel names the new executable a moment before it writes the new
        // environment, which reads empty meanwhile; PATH is always in it)
        let environ = format!("/proc/{}/environ", child.id());
        while std::fs::read(&environ).map_or(true, |e| e.is_empty()) {
            assert!(Instant::now() < end, "its environment never showed");
            std::thread::sleep(Duration::from_millis(5));
        }
        let ctx = verified(child.id(), id);
        (child, ctx)
    }

    /// "This session" for another program is bound to its very process: its next starts are not asked (told as allowed
    /// without asking, never a secret); another process of the same file is asked; when the process ends the grant is
    /// gone (listed no more); the next service asks; it covers no more than it captured (the microphone added: asked);
    /// it is listed, and removed at once.
    #[test]
    fn a_session_grant_is_bound_to_one_process() {
        let dir = scratch("grant-session");
        let (mut d, log) = daemon(Consent::Ask);
        // (where a grant can be bound to a process: Yama ptrace_scope 2)
        d.ptrace_scope = Some(Some("2\n".into()));
        let prog = dir.join("prog");
        let (mut child, me) = program_at(&prog, b"", 1);
        let mut p = start_params(&dir.join("a.mp4"));
        p["mic"] = json!(false);
        let r = call_from(&d, &me, "record.start", p.clone());
        assert_eq!(r["error"]["code"], CONSENT_REQUIRED, "{r}");
        let (token, facts) = asked(&log);
        assert_eq!(facts.scopes, vec!["session"], "another program: this session at most: {facts:?}");
        assert!(facts.grant_note.is_empty(), "{facts:?}");
        assert_eq!(approve_for(&d, &token, "session")["result"]["approved"], true);
        // its own request, asked again with its id: the approval is used
        let mut again = p.clone();
        again["request_id"] = r["error"]["data"]["request_id"].clone();
        assert_ne!(call_from(&d, &me, "record.start", again)["error"]["code"], CONSENT_REQUIRED);
        // then: not asked, told
        for _ in 0..2 {
            let r = call_from(&d, &me, "record.start", p.clone());
            assert_ne!(r["error"]["code"], CONSENT_REQUIRED, "{r}");
        }
        assert_eq!(questions(&log), 1, "asked once");
        assert_eq!(auto(&log), vec!["session", "session"]);
        // the microphone it was not allowed: asked
        let mut with_mic = p.clone();
        with_mic["mic"] = json!(true);
        assert_eq!(call_from(&d, &me, "record.start", with_mic)["error"]["code"], CONSENT_REQUIRED);
        assert_eq!(questions(&log), 2);
        lock(&d.pending).take();
        // another process of the very same file: asked
        let (mut twin, other) = program_with(&prog, &[], 2, std::process::Command::new(&prog).arg("30"));
        assert_eq!(call_from(&d, &other, "record.start", p.clone())["error"]["code"], CONSENT_REQUIRED, "another process");
        lock(&d.pending).take();
        let _ = (twin.kill(), twin.wait());
        // listed (the process, by pid and start), and removed: asked again at once
        let list = d.handle(&json!({"jsonrpc": "2.0", "id": 3, "method": "consent.grants"}).to_string()).unwrap();
        let grants = list["result"]["grants"].as_array().unwrap().clone();
        assert_eq!(grants.len(), 1, "{list}");
        assert_eq!((grants[0]["scope"].clone(), grants[0]["mic"].clone(), grants[0]["sound"].clone()), (json!("session"), json!(false), json!(true)));
        assert_eq!((grants[0]["who"]["pid"].clone(), grants[0]["who"]["path"].clone()), (json!(child.id()), json!(prog.display().to_string())));
        let key = grants[0]["key"].as_str().unwrap();
        let r = d.handle(&json!({"jsonrpc": "2.0", "id": 4, "method": "consent.revoke", "params": {"key": key}}).to_string()).unwrap();
        assert_eq!(r["result"]["revoked"], true, "{r}");
        assert_eq!(call_from(&d, &me, "record.start", p.clone())["error"]["code"], CONSENT_REQUIRED);
        let (token, _) = asked(&log);
        assert_eq!(approve_for(&d, &token, "session")["result"]["approved"], true);
        lock(&d.pending).take();
        // another service (the session over): asked
        let (d2, log2) = daemon(Consent::Ask);
        assert_eq!(call_from(&d2, &me, "record.start", p.clone())["error"]["code"], CONSENT_REQUIRED);
        assert_eq!(questions(&log2), 1);
        // the process ends: its grant is gone
        let _ = (child.kill(), child.wait());
        let list = d.handle(&json!({"jsonrpc": "2.0", "id": 5, "method": "consent.grants"}).to_string()).unwrap();
        assert_eq!(list["result"]["grants"], json!([]), "ended with its process: {list}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// "Always" is for Kalango Cast's own window only: another program asking for it is refused (nothing allowed), and
    /// is offered this session at most.
    #[test]
    fn another_program_is_never_allowed_always() {
        let dir = scratch("grant-always-other");
        let file = dir.join("cast-grants");
        let (mut d, log) = daemon(Consent::Ask);
        d.ptrace_scope = Some(Some("3".into()));
        let d = d.with_grants(Grants::from_file(file.clone()));
        let (mut child, ctx) = program_at(&dir.join("prog"), b"", 1);
        let p = start_params(&dir.join("a.mp4"));
        assert_eq!(call_from(&d, &ctx, "record.start", p.clone())["error"]["code"], CONSENT_REQUIRED);
        let (token, facts) = asked(&log);
        assert!(!facts.scopes.contains(&"always"), "{facts:?}");
        assert_eq!(approve_for(&d, &token, "always")["error"]["code"], -32602);
        assert!(lock(&d.pending).as_ref().is_some_and(|p| !p.approved), "nothing allowed");
        assert!(!file.exists(), "nothing kept");
        let _ = (child.kill(), child.wait());
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// "This session" for another program only where a grant can be bound to its process: Yama ptrace_scope 2 or 3; at 1
    /// (Ubuntu's default: the program that started it may still change its memory), at 0 or with no Yama, "only now",
    /// with why (security review: scope 1 was taken as sound).
    #[test]
    fn a_session_for_another_program_only_where_its_process_cannot_be_changed() {
        let dir = scratch("grant-yama");
        let (mut child, ctx) = program_at(&dir.join("prog"), b"", 1);
        let p = start_params(&dir.join("a.mp4"));
        for (scope, offered) in [(None, false), (Some("0\n"), false), (Some("1\n"), false), (Some("2\n"), true), (Some("3\n"), true)] {
            let (mut d, log) = daemon(Consent::Ask);
            d.ptrace_scope = Some(scope.map(String::from));
            assert_eq!(call_from(&d, &ctx, "record.start", p.clone())["error"]["code"], CONSENT_REQUIRED);
            let (token, facts) = asked(&log);
            if offered {
                assert_eq!((facts.scopes.clone(), facts.grant_note.as_str()), (vec!["session"], ""), "{scope:?}");
            } else {
                assert!(facts.scopes.is_empty() && facts.grant_note.contains("ptrace_scope"), "{scope:?}: {facts:?}");
                assert_eq!(approve_for(&d, &token, "session")["error"]["code"], -32602, "{scope:?}");
            }
        }
        // (the window is offered every scope whatever the system: its grants are bound to the secret, not a process)
        let me = std::process::id();
        let (mut d, log) = daemon(Consent::Ask);
        d.ptrace_scope = Some(Some("1".into()));
        let d = d.with_owner(Some(Peer { pid: me, uid: my_uid(), start: process_start(me), exe: None }));
        let mut window = verified(me, 2);
        window.exe = None;
        assert_eq!(call_from(&d, &window, "record.start", p)["error"]["code"], CONSENT_REQUIRED);
        assert_eq!(asked(&log).1.scopes, vec!["session", "always"]);
        let _ = (child.kill(), child.wait());
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Only a process the service can be sure of may be allowed for this session: one that runs others' scripts (an
    /// interpreter), or one not checked with its pidfd, is allowed only once (the window is told why), and asking for
    /// longer is refused without allowing anything.
    #[test]
    fn a_program_the_service_cannot_be_sure_of_is_allowed_only_once() {
        let dir = scratch("grant-once");
        let (d, log) = daemon(Consent::Ask);
        let mut python = std::process::Command::new("/usr/bin/python3").args(["-c", "import time; time.sleep(30)"]).spawn().unwrap();
        let end = Instant::now() + Duration::from_secs(5);
        while exe_of(python.id()).is_none_or(|e| !e.path.contains("python")) {
            assert!(Instant::now() < end);
            std::thread::sleep(Duration::from_millis(5));
        }
        let ctx = verified(python.id(), 1);
        let p = start_params(&dir.join("a.mp4"));
        assert_eq!(call_from(&d, &ctx, "record.start", p.clone())["error"]["code"], CONSENT_REQUIRED);
        let (token, facts) = asked(&log);
        assert!(facts.scopes.is_empty(), "{facts:?}");
        assert_eq!(facts.grant_note, tr("it runs other programs and scripts: allowing it for longer would allow all of them"));
        for scope in ["session", "always"] {
            assert_eq!(approve_for(&d, &token, scope)["error"]["code"], -32602, "{scope}");
        }
        assert!(lock(&d.pending).as_ref().is_some_and(|p| !p.approved), "nothing allowed");
        assert_eq!(approve_for(&d, &token, "bogus")["error"]["code"], -32602);
        lock(&d.pending).take();
        let _ = (python.kill(), python.wait());
        // not checked with its pidfd: only once
        let mut unchecked = verified(std::process::id(), 2);
        unchecked.pidfd = None;
        assert_eq!(call_from(&d, &unchecked, "record.start", p)["error"]["code"], CONSENT_REQUIRED);
        let (_, facts) = asked(&log);
        assert!(facts.scopes.is_empty() && !facts.grant_note.is_empty(), "{facts:?}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Defence in depth on top of the binding to one process: a process started with code put into it (LD_PRELOAD and
    /// the like, or an option that loads code), the dynamic loader run by hand, or a text tool that runs programs, is
    /// offered only this request; a process allowed for the session that is then traced (a debugger) is asked.
    #[test]
    fn a_process_with_code_put_into_it_is_allowed_only_once() {
        use std::os::unix::process::CommandExt;
        let dir = scratch("grant-tampered");
        let (mut d, log) = daemon(Consent::Ask);
        d.ptrace_scope = Some(Some("2\n".into()));
        let prog = dir.join("prog");
        let (mut clean, clean_ctx) = program_at(&prog, b"", 1);
        let p = start_params(&dir.join("a.mp4"));
        let once_only = |ctx: &ConnCtx, what: &str| {
            let n = questions(&log);
            let r = call_from(&d, ctx, "record.start", p.clone());
            assert_eq!(r["error"]["code"], CONSENT_REQUIRED, "{what}: {r}");
            assert_eq!(questions(&log), n + 1, "{what}");
            let (token, facts) = asked(&log);
            assert!(facts.scopes.is_empty() && !facts.grant_note.is_empty(), "{what}: {facts:?}");
            assert_eq!(approve_for(&d, &token, "session")["error"]["code"], -32602, "{what}");
            lock(&d.pending).take();
        };
        for (var, value) in
            [("LD_PRELOAD", "/nonexistent/x.so"), ("LD_AUDIT", "/nonexistent/a.so"), ("GCONV_PATH", "/tmp"), ("NODE_OPTIONS", "--require x")]
        {
            let (mut c, ctx) = program_with(&prog, &[(var, value)], 2, std::process::Command::new(&prog).arg("30"));
            once_only(&ctx, var);
            let _ = (c.kill(), c.wait());
        }
        let (mut c, ctx) = program_with(&prog, &[], 3, std::process::Command::new(&prog).arg0("--gtk-module=/tmp/x.so").arg("30"));
        once_only(&ctx, "an option that loads code");
        let _ = (c.kill(), c.wait());
        let loader = Path::new("/lib64/ld-linux-x86-64.so.2");
        if loader.exists() {
            let real = std::fs::canonicalize(loader).unwrap();
            let (mut c, ctx) = program_with(&real, &[], 4, std::process::Command::new(loader).arg(&prog).arg("30"));
            once_only(&ctx, "the loader");
            let _ = (c.kill(), c.wait());
        }
        let awk = ["/usr/bin/gawk", "/usr/bin/mawk", "/usr/bin/awk"].into_iter().map(Path::new).find(|a| a.exists());
        if let Some(awk) = awk {
            let real = std::fs::canonicalize(awk).unwrap();
            // (reading a pipe this test holds: nothing else is started)
            let (mut c, ctx) = program_with(&real, &[], 5, std::process::Command::new(awk).arg("{ }").stdin(std::process::Stdio::piped()));
            once_only(&ctx, "awk");
            let _ = (c.kill(), c.wait());
        }
        // the clean process, allowed for the session, then traced: asked while traced
        assert_eq!(call_from(&d, &clean_ctx, "record.start", p.clone())["error"]["code"], CONSENT_REQUIRED);
        let (token, _) = asked(&log);
        assert_eq!(approve_for(&d, &token, "session")["result"]["approved"], true);
        lock(&d.pending).take();
        assert_ne!(call_from(&d, &clean_ctx, "record.start", p.clone())["error"]["code"], CONSENT_REQUIRED, "allowed");
        // SAFETY: PTRACE_SEIZE of our own child (it is not stopped), then PTRACE_DETACH below.
        assert_eq!(unsafe { libc::ptrace(libc::PTRACE_SEIZE, clean.id() as libc::pid_t, 0, 0) }, 0, "{}", std::io::Error::last_os_error());
        assert_eq!(call_from(&d, &clean_ctx, "record.start", p.clone())["error"]["code"], CONSENT_REQUIRED, "traced: asked");
        lock(&d.pending).take();
        // SAFETY: interrupts the tracee we seized, waits for its stop, and detaches from it.
        unsafe {
            libc::ptrace(libc::PTRACE_INTERRUPT, clean.id() as libc::pid_t, 0, 0);
            let mut st = 0;
            libc::waitpid(clean.id() as libc::pid_t, &mut st, 0);
            libc::ptrace(libc::PTRACE_DETACH, clean.id() as libc::pid_t, 0, 0);
        }
        assert_ne!(call_from(&d, &clean_ctx, "record.start", p)["error"]["code"], CONSENT_REQUIRED, "no longer traced: allowed");
        let _ = (clean.kill(), clean.wait());
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The window's meters read the sounds only once the person allowed it like a recording (critic r1: they opened the
    /// microphone and the computer's sound as soon as their page showed): nobody is asked until the person presses "Show
    /// levels"; then the same dialog, with the same choices; "this session" or "always" lets them start by themselves,
    /// as a grant to record those very sounds does; a grant of the meters never lets a recording start unasked; only
    /// the window (its secret) asks.
    #[test]
    fn the_meters_read_the_sounds_only_once_the_person_allowed_it() {
        let dir = scratch("levels-allow");
        let me = std::process::id();
        let owner = Peer { pid: me, uid: my_uid(), start: process_start(me), exe: None };
        let (d, log) = app_daemon(Consent::Ask);
        let d = d.with_owner(Some(owner)).with_grants(Grants::from_file(dir.join("cast-grants")));
        let mut window = verified(me, 1);
        window.exe = None;
        let both = json!({"secret": SECRET, "mic": true, "sound": true});
        let mut asked_for = both.clone();
        asked_for["ask"] = json!(true);
        // not allowed, and nobody asked
        assert_eq!(call_from(&d, &window, "levels.allow", both.clone())["result"], json!({"allowed": false}));
        assert_eq!(questions(&log), 0);
        // without the window's secret: refused, nobody asked
        assert_eq!(call_from(&d, &window, "levels.allow", json!({"mic": true, "ask": true}))["error"]["code"], NOT_HANDLER);
        assert_eq!(questions(&log), 0);
        // asked for: the dialog, every choice offered, the request named for the window
        let r = call_from(&d, &window, "levels.allow", asked_for.clone());
        assert_eq!(r["error"]["code"], CONSENT_REQUIRED, "{r}");
        assert!(r["error"]["data"]["request_id"].is_string(), "{r}");
        let (token, facts) = asked(&log);
        assert!(facts.window && facts.scopes == vec!["session", "always"], "{facts:?}");
        assert_eq!((facts.mic.as_str(), facts.desktop_audio.as_str()), (tr("ON — the default device"), tr("ON — the default device")));
        // only now: that once
        assert_eq!(approve_for(&d, &token, "once")["result"]["approved"], true);
        assert_eq!(call_from(&d, &window, "levels.allow", asked_for.clone())["result"], json!({"allowed": true, "scope": "once"}));
        assert_eq!(call_from(&d, &window, "levels.allow", both.clone())["result"]["allowed"], false, "only that once");
        // this session: by themselves from now on, the answered question used up; never a recording
        assert_eq!(call_from(&d, &window, "levels.allow", asked_for.clone())["error"]["code"], CONSENT_REQUIRED);
        let (token, _) = asked(&log);
        assert_eq!(approve_for(&d, &token, "session")["result"]["approved"], true);
        assert_eq!(call_from(&d, &window, "levels.allow", asked_for.clone())["result"]["scope"], "session");
        assert!(lock(&d.pending).is_none(), "the answered question is used up");
        assert_eq!(call_from(&d, &window, "levels.allow", both.clone())["result"]["scope"], "session");
        let mut by_hand = start_params(&dir.join("a.mp4"));
        by_hand["by_hand"] = json!(true);
        assert_eq!(call_from(&d, &window, "record.start", by_hand)["error"]["code"], CONSENT_REQUIRED, "a recording is asked");
        lock(&d.pending).take();
        // a grant to record the microphone lets the meters show it (and only it)
        let (d, log) = app_daemon(Consent::Ask);
        let d = d.with_owner(Some(Peer { pid: me, uid: my_uid(), start: process_start(me), exe: None }));
        d.grants.grant(Grant { who: Who::Window, scope: Scope::Always, sounds: Sounds { mic: true, ..Sounds::default() }, since: 1 }).unwrap();
        let mic = json!({"secret": SECRET, "mic": true});
        assert_eq!(call_from(&d, &window, "levels.allow", mic)["result"], json!({"allowed": true, "scope": "always"}));
        assert_eq!(call_from(&d, &window, "levels.allow", both)["result"]["allowed"], false);
        assert_eq!(questions(&log), 0);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The window (the app that started this service) allowed always: offered every scope; its starts made by hand are
    /// not asked, by the next service it starts too; a start it relays from elsewhere (not by hand: obs-websocket, a
    /// script, an agent) is asked. A file of grants written by another program (it can, as the person) can at most skip
    /// the dialog for a start the person made by hand in the window; another program is never covered by it.
    #[test]
    fn the_windows_always_grant_covers_only_starts_made_by_hand() {
        let dir = scratch("grant-window");
        let file = dir.join("cast-grants");
        let me = std::process::id();
        let owner = Peer { pid: me, uid: my_uid(), start: process_start(me), exe: None };
        let window_daemon = || {
            let (d, log) = daemon(Consent::Ask);
            (d.with_owner(Some(owner.clone())).with_grants(Grants::from_file(file.clone())), log)
        };
        let (d, log) = window_daemon();
        let mut window = verified(me, 1);
        window.exe = None;
        let mut by_hand = start_params(&dir.join("a.mp4"));
        by_hand["by_hand"] = json!(true);
        let relayed = start_params(&dir.join("a.mp4"));
        let r = call_from(&d, &window, "record.start", by_hand.clone());
        assert_eq!(r["error"]["code"], CONSENT_REQUIRED, "{r}");
        let (token, facts) = asked(&log);
        assert!(facts.window && facts.scopes == vec!["session", "always"], "{facts:?}");
        assert_eq!(approve_for(&d, &token, "always")["result"]["approved"], true);
        drop(d);
        let (d, log) = window_daemon();
        assert_ne!(call_from(&d, &window, "record.start", by_hand.clone())["error"]["code"], CONSENT_REQUIRED, "by hand: not asked");
        assert_eq!(auto(&log), vec!["always"]);
        assert_eq!(call_from(&d, &window, "record.start", relayed.clone())["error"]["code"], CONSENT_REQUIRED, "relayed: asked");
        lock(&d.pending).take();
        let mut odd = by_hand.clone();
        odd["by_hand"] = json!("yes");
        assert_eq!(call_from(&d, &window, "record.start", odd)["error"]["code"], -32602);
        // a file written by another program of the person: the same at most
        let forged = dir.join("forged");
        std::fs::write(&forged, "# kalango-cast grants v2\n{\"who\":\"window\",\"mic\":true,\"sound\":true,\"since\":1}\n").unwrap();
        std::fs::set_permissions(&forged, std::fs::Permissions::from_mode(0o600)).unwrap();
        let (f, flog) = daemon(Consent::Ask);
        let f = f.with_owner(Some(owner.clone())).with_grants(Grants::from_file(forged));
        assert_eq!(call_from(&f, &window, "record.start", relayed)["error"]["code"], CONSENT_REQUIRED, "forged + relayed: asked");
        lock(&f.pending).take();
        assert_ne!(call_from(&f, &window, "record.start", by_hand.clone())["error"]["code"], CONSENT_REQUIRED, "forged + by hand");
        assert_eq!(questions(&flog), 1);
        // a service whose window is another process: that grant is not its (this process is a program like any other)
        let (other, olog) = daemon(Consent::Ask);
        let other = other.with_grants(Grants::from_file(file.clone()));
        assert_eq!(call_from(&other, &verified(me, 2), "record.start", by_hand)["error"]["code"], CONSENT_REQUIRED);
        assert_eq!(questions(&olog), 1);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Every media file the person allows is read whole: a line of its own for each, after all the others (which are always
    /// there), the same file once however it is spelled, never by way of "..". What cannot be shown whole is refused: a path
    /// too long, or a text longer than the window lays out. Sixteen files, as long as they may be, all show, nothing cut.
    #[test]
    fn every_media_file_is_shown_whole_or_the_request_is_refused() {
        let layer = |p: &str| json!({"source": {"kind": "media", "path": p}, "place": {"x": 0, "y": 0, "width": 1280, "height": 720}});
        let request = |file: &str, paths: &[String]| {
            let scenes: Vec<Value> = paths
                .chunks(crate::scene::MAX_LAYERS)
                .map(|c| json!({"width": 1280, "height": 720, "layers": c.iter().map(|p| layer(p)).collect::<Vec<_>>()}))
                .collect();
            json!({"path": file, "mic": true, "scene": scenes[0], "collection": scenes})
        };
        let start = |paths: &[&str]| parse_start(&request("/home/me/Videos/a.mp4", &paths.iter().map(|p| p.to_string()).collect::<Vec<_>>()));
        let o = start(&["/v//x/./b.mkv", "/v/x/b.mkv", "/v/a\"…\"b.mkv"]).unwrap();
        assert_eq!(facts_of(&o, None, &Seen::default()).media_audio.len(), 2, "the same file once");
        let text = describe(&o);
        assert!(text.ends_with(r#""/v/a\"…\"b.mkv""#), "a path's own quotes are escaped: {text}");
        for bad in ["/v/../etc/x.mkv", "/v/x/..", "v/x.mkv"] {
            assert!(start(&[bad]).is_err(), "{bad}");
        }
        // as long as it may be, and one character more; what is escaped counts as it shows
        let long = |n: usize| format!("/v/{}.mkv", "p".repeat(n - 7));
        assert!(start(&[&long(MAX_MEDIA_PATH)]).is_ok());
        for bad in [long(MAX_MEDIA_PATH + 1), long(3000), format!("/v/{}.mkv", "\"".repeat(MAX_MEDIA_PATH / 2))] {
            let e = start(&[&bad]).unwrap_err();
            assert_eq!(e.0, -32602);
            assert!(e.1.contains(&MAX_MEDIA_PATH.to_string()), "{}", e.1);
        }
        // sixteen of them
        let many: Vec<String> = (0..16).map(|i| format!("/v/{i:02}{}.mkv", "p".repeat(MAX_MEDIA_PATH - 9))).collect();
        let all = request("/home/me/Videos/a.mp4", &many);
        let o = parse_start(&all).unwrap();
        let (facts, text) = (facts_of(&o, None, &Seen::default()), describe(&o));
        assert!(text.chars().count() <= MAX_APPROVAL_CHARS && !text.contains('…'), "{} characters", text.chars().count());
        let lines: Vec<&str> = text.lines().collect();
        for (i, m) in many.iter().enumerate() {
            let line = format!("{}: {}", tr("Media files' sound"), facts.media_audio[i]);
            assert!(line.contains(&quote(m)) && lines[lines.len() - 16 + i] == line, "{m}");
        }
        for label in [tr("Mode"), tr("File"), tr("Source"), tr("Desktop sound"), tr("Microphone"), tr("Video"), tr("Folder")] {
            assert!(lines[..lines.len() - 16].iter().any(|l| l.starts_with(&format!("{label}: "))), "{label}: {text}");
        }
        // a seventeenth, or a folder so long that the window would cut the text: nobody is asked
        let more: Vec<String> = many.iter().cloned().chain(["/v/mais.mkv".to_string()]).collect();
        assert!(parse_start(&request("/home/me/Videos/a.mp4", &more)).is_err());
        let folder = format!("/home/me/{}", "\\".repeat(2000));
        let o = parse_start(&request(&format!("{folder}/a.mp4"), &many)).unwrap();
        assert_eq!(fits_the_question(&text), Ok(()));
        assert!(fits_the_question(&describe(&o)).is_err());
    }

    /// What the person allowed for longer never covers a sound they did not hear of (round 40: programs' and media files'
    /// sounds were outside it, so a permission given without sound let them be captured with nobody asked): the window's
    /// grant and a process's alike, given without a program's sound, ask for it, show it, and cover exactly the one shown
    /// once allowed; and the computer's sound is not it either. The very request allowed is the one that starts: the same
    /// one with a program's sound added is another.
    #[test]
    fn a_grant_never_covers_a_sound_the_person_did_not_allow() {
        let dir = scratch("grant-sounds");
        let me = std::process::id();
        let owner = Peer { pid: me, uid: my_uid(), start: process_start(me), exe: None };
        let clip = dir.join("vinheta.mkv");
        std::fs::write(&clip, b"x").unwrap();
        for window in [true, false] {
            let (mut d, log) = daemon(Consent::Ask);
            d.ptrace_scope = Some(Some("2".into()));
            let d = if window { d.with_owner(Some(owner.clone())) } else { d };
            let mut ctx = verified(me, 1);
            if window {
                ctx.exe = None;
            }
            let ask = |more: Value| {
                let mut p = start_params(&dir.join("a.mp4"));
                p["by_hand"] = json!(true);
                for (k, v) in more.as_object().unwrap() {
                    p[k] = v.clone();
                }
                call_from(&d, &ctx, "record.start", p)["error"]["code"] == CONSENT_REQUIRED
            };
            // asked, what the person is shown, and the question gone again
            let shown = |more: Value| {
                assert!(ask(more.clone()), "window {window}: let through unasked: {more}");
                let facts = asked(&log).1;
                lock(&d.pending).take();
                facts
            };
            let allow = |more: Value| {
                assert!(ask(more.clone()), "window {window}: {more}");
                let (token, facts) = asked(&log);
                if !facts.scopes.contains(&"session") {
                    lock(&d.pending).take();
                    return Err(facts.grant_note);
                }
                assert_eq!(approve_for(&d, &token, "session")["result"]["approved"], true);
                lock(&d.pending).take();
                Ok(())
            };
            let quiet = || json!({"mic": false, "desktop_audio": false});
            let computer = || json!({"mic": false, "desktop_audio": true});
            let hears = |desktop: bool, programs: Value| json!({"mic": false, "desktop_audio": desktop, "app_audio": programs});
            let firefox = || json!([{"binary": "firefox", "name": "Firefox"}]);
            // allowed for the session: with no sound at all, then with the computer's
            if let Err(why) = allow(quiet()) {
                assert!(!window, "the window may be allowed for longer");
                eprintln!("this process cannot be allowed for longer here ({why}): skipped");
                continue;
            }
            assert!(!ask(quiet()));
            allow(computer()).unwrap();
            assert!(!ask(computer()), "the computer's sound, allowed");
            // a program's sound: asked, with or without the computer's, and the person is shown which
            for desktop in [false, true] {
                assert!(shown(hears(desktop, firefox())).app_audio.contains("Firefox"));
            }
            // a media file's, the same
            let layer = json!({"source": {"kind": "media", "path": clip}, "place": {"x": 0, "y": 0, "width": 1280, "height": 720}});
            let media = json!({"mic": false, "desktop_audio": false, "scene": {"width": 1280, "height": 720, "layers": [layer]}});
            assert!(shown(media).media_audio.iter().any(|m| m.contains("vinheta.mkv")));
            // one allowed: that one, never another, never two
            allow(hears(false, firefox())).unwrap();
            assert!(!ask(hears(false, firefox())), "allowed now");
            shown(hears(false, json!([{"binary": "zoom", "name": "Zoom"}])));
            shown(hears(false, json!([{"binary": "firefox", "name": "Firefox"}, {"name": "Zoom"}])));
        }
        // one answer is for one request: approved without a program's sound, the same with it never starts by it
        let starts = Arc::new(AtomicUsize::new(0));
        let s2 = starts.clone();
        let (d, log) = daemon(Consent::Ask);
        let d = d.with_starter(Arc::new(move |_, _| {
            s2.fetch_add(1, Ordering::SeqCst);
            Ok(Box::new(Fake { path: "/home/me/Videos/a.mp4".into(), ..Fake::default() }) as Box<dyn Running>)
        }));
        let ctx = verified(me, 1);
        let plain = json!({"source": {"kind": "monitor", "connector": "DP-1"}, "path": dir.join("a.mp4"), "mic": false, "desktop_audio": false});
        let mut with = plain.clone();
        with["app_audio"] = json!([{"name": "Firefox"}]);
        let finger = |p: &Value| fingerprint(&parse_start(p).unwrap());
        assert_ne!(finger(&plain), finger(&with));
        let id = call_from(&d, &ctx, "record.start", plain.clone())["error"]["data"]["request_id"].as_str().unwrap().to_string();
        assert!(approve(&d, &asked(&log).0).get("result").is_some());
        for p in [&with, &{
            let mut p = with.clone();
            p["request_id"] = json!(id);
            p
        }] {
            let r = call_from(&d, &ctx, "record.start", p.clone());
            assert!(r["error"].is_object() && starts.load(Ordering::SeqCst) == 0, "the answer to one request let another through: {r}");
        }
        let _ = std::fs::remove_dir_all(&dir);
    }
}
