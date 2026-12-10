//! kalango-castd: Kalango Cast's recording service (JSON-RPC over a Unix socket; see `cast_engine::rpc`).
//!
//! `kalango-castd [--socket PATH] [--bus DBUS_ADDRESS] [--secret-fd N]`
//!
//! `--secret-fd N`: the app that spawned us keeps the other end of the socketpair N. We make ourselves undumpable first,
//! say "ready" on it, and only then does the app send a random secret; a consent handler must present it to register.
//! With it, approval codes never reach this terminal (the app sends it to a log file): they go to the handler only.
//! The app that started us owns us: it keeps its end of the pair open while it lives, and when it is gone (it exited,
//! crashed or was killed) we stop as on SIGTERM: no new client finds the socket, a recording in progress is finished
//! and kept, and we exit; the next app starts its own daemon. (`PR_SET_PDEATHSIG` would not do: it follows the thread
//! that spawned us, which in the app ends right after the start.)
//! Without `--secret-fd` there is no consent handler at all: consent stays on this terminal (or the journal).

use std::io::Write;
use std::path::PathBuf;
use std::sync::Arc;

use cast_core::{tr, trf};
use cast_engine::rpc::{self, Daemon, Event};

/// Writes to the terminal and ignores a failure (a closed or full stderr must not panic the daemon); the system's errors
/// in plain words, never "os error N" (round 37: "…cast.sock: Permission denied (os error 13)").
macro_rules! say {
    ($($arg:tt)*) => {{
        let _ = writeln!(std::io::stderr(), "{}", cast_core::text::humane(&format!($($arg)*)));
    }};
}

/// Blocks SIGINT, SIGTERM and SIGHUP (the terminal it runs in closing) in this thread (and the threads it starts
/// afterwards), to wait for them with sigwait: each one ends the service cleanly (the recording finished, the socket
/// removed), where SIGHUP used to kill it mid-recording. SIGINT or SIGHUP ignored by whoever started us (nohup's SIGHUP,
/// the SIGINT of a service a script put in the background) is left alone and stays ignored: blocked, the kernel would keep
/// it pending (a blocked signal is never dropped) and the service would end on it. SIGTERM is always waited for, ignored
/// or not: it is how the service is stopped, by others and by itself when the app that started it is gone (ignored and
/// not blocked, that one would be dropped and the service would outlive its app).
fn block_signals() -> libc::sigset_t {
    // SAFETY: sigaction only reads the disposition (no new one is given); sigset operations on local sets;
    // pthread_sigmask changes this thread's mask only.
    unsafe {
        let mut set: libc::sigset_t = std::mem::zeroed();
        libc::sigemptyset(&mut set);
        for sig in ENDING {
            let mut now: libc::sigaction = std::mem::zeroed();
            if sig != libc::SIGTERM && libc::sigaction(sig, std::ptr::null(), &mut now) == 0 && now.sa_sigaction == libc::SIG_IGN {
                continue;
            }
            libc::sigaddset(&mut set, sig);
        }
        libc::pthread_sigmask(libc::SIG_BLOCK, &set, std::ptr::null_mut());
        set
    }
}

/// The signals that end the service.
const ENDING: [libc::c_int; 3] = [libc::SIGINT, libc::SIGTERM, libc::SIGHUP];

/// What the trusted channel says about an event, one line.
fn event_line(e: &Event) -> String {
    match e {
        Event::ConsentRequested { what, token, .. } => {
            // the code as one inert shell word in the command the person pastes
            trf(
                "Recording requested: {what}. To allow it, run: kalango-cast approve -- {token}",
                &[("what", what.clone()), ("token", cast_core::text::shell_quote(token))],
            )
        }
        Event::ConsentSuperseded { .. } => tr("The held recording request was replaced by a different one; its code no longer works").to_string(),
        Event::RecordingStarted { path } => trf("RECORDING STARTED: {path}", &[("path", path.clone())]),
        Event::RecordingStopped { path, .. } => trf("recording stopped: {path}", &[("path", path.clone())]),
        Event::RecordingFailed { path, error } => trf("RECORDING FAILED: {path}: {error}", &[("path", path.clone()), ("error", error.clone())]),
        Event::SourceLost { path, what, error, .. } => trf(
            "SOURCE LOST, the recording goes on without it: {path}: {what}: {error}",
            &[("path", path.clone()), ("what", what.clone()), ("error", error.clone())],
        ),
        Event::LiveEnded { why } => why.clone(),
        Event::ReplaySaved { path, .. } => trf("replay clip saved: {path}", &[("path", path.clone())]),
        Event::ReplayFailed { path, error, .. } => trf("replay clip not saved: {path}: {error}", &[("path", path.clone()), ("error", error.clone())]),
        Event::ConsentAutoApproved { program, scope } => trf(
            "recording allowed without asking ({scope}, as the person chose): {program}",
            &[("program", program.clone()), ("scope", scope.to_string())],
        ),
    }
}

/// Prints an event; a terminal that cannot take it (closed, full) is ignored, never a panic in the daemon's thread.
fn print_event(out: &mut dyn Write, e: &Event) {
    let _ = writeln!(out, "kalango-castd: {}", cast_core::text::humane(&event_line(e)));
}

fn main() {
    // the very first thing, before arguments or any secret: other programs of the same user must not be able to read
    // our memory or environment through /proc or ptrace
    // SAFETY: prctl with PR_SET_DUMPABLE and a plain integer argument.
    unsafe { libc::prctl(libc::PR_SET_DUMPABLE, 0, 0, 0, 0) };
    // a file size limit (`ulimit -f`) makes a write past it fail with EFBIG, which stops the recording with what to do,
    // instead of SIGXFSZ killing the service without a word (F7)
    cast_core::no_death_by_file_size();
    // (for the tests: a teardown of ours, which the end must never run, as it must never run the libraries': round 38,
    // the end without `_exit` crashed now and then, and no test could tell it every time; this one says it by its code)
    if std::env::var_os("KALANGO_CASTD_TEARDOWN_PROBE").is_some() {
        extern "C" fn torn_down() {
            // SAFETY: _exit ends the process at once; this runs only if the end went through exit()'s teardown.
            unsafe { libc::_exit(77) }
        }
        // SAFETY: registers a plain function with no arguments, run at exit() only.
        unsafe { libc::atexit(torn_down) };
    }
    let mut socket = rpc::default_socket();
    let mut bus = None;
    let mut secret_fd: Option<i32> = None;
    let mut args = std::env::args().skip(1);
    while let Some(a) = args.next() {
        match a.as_str() {
            "--socket" => socket = args.next().map(PathBuf::from),
            "--bus" => bus = args.next(),
            "--secret-fd" => secret_fd = args.next().and_then(|v| v.parse().ok()),
            "-h" | "--help" => {
                println!("kalango-castd [--socket {}] [--bus {}]", tr("PATH"), tr("DBUS_ADDRESS"));
                return;
            }
            other => {
                say!("{}: {other}", tr("unknown option"));
                std::process::exit(2);
            }
        }
    }
    let Some(socket) = socket else {
        say!("{}", tr("XDG_RUNTIME_DIR is not set: pass --socket"));
        std::process::exit(1);
    };
    let (secret, owner) = match secret_fd.map(|fd| (fd, rpc::receive_secret(fd, std::time::Duration::from_secs(10)))) {
        None => (None, None),
        Some((_, Ok((s, owner)))) => (Some(s), Some(owner)),
        Some((fd, Err(e))) => {
            say!("kalango-castd: --secret-fd {fd}: {e}");
            std::process::exit(2);
        }
    };
    let set = block_signals();
    let listener = match rpc::bind(&socket) {
        Ok(l) => l,
        Err(e) => {
            say!("{}: {e}", socket.display());
            std::process::exit(1);
        }
    };
    // The trusted channel: what the person sees on this terminal. Without a secret the approval code is shown here and
    // nowhere else; with one (the app started us and sends this terminal to a log file) it is never shown here: the
    // daemon hands consent events to the app only
    let hook = Box::new(|e: &Event| print_event(&mut std::io::stderr(), e));
    let mut daemon = Daemon::with_bus(bus).with_consent(rpc::load_consent()).with_hook(hook);
    // what the person allowed always (their file, read now; one that is not safely theirs is not read, and said)
    if let Some(file) = cast_engine::grants::Grants::default_file() {
        let grants = cast_engine::grants::Grants::from_file(file);
        if let Some(why) = grants.problem() {
            say!("kalango-castd: {}", trf("The programs allowed always were not read: {why}", &[("why", why.to_string())]));
        }
        daemon = daemon.with_grants(grants);
    }
    if let Some(s) = secret {
        // the app at the other end of the pair is the window, from the start
        daemon = daemon.with_handler_secret(s).with_owner(owner.as_ref().and_then(rpc::peer_process));
        say!("kalango-castd: {}", tr("Recording requests are asked in Kalango Cast only: no approval code is printed here"));
    }
    let daemon = Arc::new(daemon);
    // the socket we bound (only it is removed at the end: a new daemon may have bound the path by then)
    let ours = socket_id(&socket);
    let d = daemon.clone();
    std::thread::spawn(move || d.serve(listener));
    say!("kalango-castd: {} {}", tr("listening on"), socket.display());
    // the app that started us is gone: stop as on SIGTERM (started after the signals are blocked, so this thread never
    // takes the signal itself)
    if let Some(owner) = owner {
        std::thread::spawn(move || {
            rpc::wait_until_owner_gone(&owner);
            say!("kalango-castd: {}", tr("the app that started kalango-castd is gone: stopping"));
            // SAFETY: kill(2) with our own pid and a plain signal number; it is blocked in every thread, so `sigwait`
            // below takes it.
            unsafe { libc::kill(libc::getpid(), libc::SIGTERM) };
        });
    }
    let mut sig = 0;
    // SAFETY: waits for one of the signals blocked in `set`.
    unsafe { libc::sigwait(&set, &mut sig) };
    say!("kalango-castd: {}", tr("stopping"));
    // no new client finds us from now on (a new app starts its own daemon at once), while a recording in progress is
    // finished and kept and new starts are refused
    remove_if_ours(&socket, ours);
    daemon.shutdown();
    remove_if_ours(&socket, ours);
    // the files are finished and the answers out: the process ends here, at once. Never through exit(): its teardown of
    // the libraries (the GPU's, the video drivers') runs while another thread may still be inside them (round 37: a
    // `capabilities` call probing the encoders crashed the daemon with SIGSEGV as it ended)
    let _ = std::io::Write::flush(&mut std::io::stdout());
    let _ = std::io::Write::flush(&mut std::io::stderr());
    // SAFETY: _exit ends the process with no teardown; nothing it skips is needed (the files are finished above, the
    // socket removed, and the kernel takes back the rest).
    unsafe { libc::_exit(0) }
}

/// The identity (device, inode) of the socket file at `path`.
fn socket_id(path: &std::path::Path) -> Option<(u64, u64)> {
    use std::os::unix::fs::MetadataExt;
    std::fs::symlink_metadata(path).ok().map(|m| (m.dev(), m.ino()))
}

/// Removes the socket file at `path` if it is still the one we bound.
fn remove_if_ours(path: &std::path::Path, ours: Option<(u64, u64)>) {
    if ours.is_some() && socket_id(path) == ours {
        let _ = std::fs::remove_file(path);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Only the socket we bound is removed: a file another daemon put at the same path since stays.
    #[test]
    fn only_our_own_socket_is_removed() {
        let dir = cast_core::testing::path("kalango-castd-ours");
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("cast.sock");
        let first = std::os::unix::net::UnixListener::bind(&path).unwrap();
        let ours = socket_id(&path);
        assert!(ours.is_some());
        // another daemon took the path meanwhile
        std::fs::remove_file(&path).unwrap();
        let second = std::os::unix::net::UnixListener::bind(&path).unwrap();
        remove_if_ours(&path, ours);
        assert!(path.exists(), "the other daemon's socket stays");
        remove_if_ours(&path, socket_id(&path));
        assert!(!path.exists(), "ours goes");
        remove_if_ours(&path, None);
        drop((first, second));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn an_event_on_a_full_terminal_does_not_panic() {
        let mut full = std::fs::OpenOptions::new().write(true).open("/dev/full").unwrap();
        print_event(&mut full, &Event::RecordingFailed { path: "/a.mp4".into(), error: "x".into() });
        let mut ok = Vec::new();
        print_event(&mut ok, &Event::RecordingStopped { path: "/a.mp4".into(), duration_ms: 1000 });
        assert!(String::from_utf8(ok).unwrap().contains("/a.mp4"));
        let mut lost = Vec::new();
        let e = Event::SourceLost { path: "/a.mp4".into(), source: cast_core::Source::Window { id: 7 }, what: "w7".into(), error: "gone".into() };
        print_event(&mut lost, &e);
        let line = String::from_utf8(lost).unwrap();
        assert!(line.contains("/a.mp4") && line.contains("w7") && line.contains("gone"), "{line}");
    }

    /// The approval code in the command the terminal suggests is one inert shell word (quoted, after `--`).
    #[test]
    fn the_approve_command_quotes_its_code() {
        let line = event_line(&Event::ConsentRequested {
            request_id: "r".into(),
            what: "monitor".into(),
            facts: Default::default(),
            token: "12'34 $(touch x)".into(),
            ttl: std::time::Duration::from_secs(120),
        });
        assert!(line.contains("kalango-cast approve -- '12'\\''34 $(touch x)'"), "{line}");
    }

    /// A signal ignored by whoever started the service is not blocked (it stays ignored: nohup's SIGHUP too); the
    /// others are, SIGHUP included (the terminal closing ends the service cleanly, as SIGTERM). SIGTERM is waited for
    /// even when ignored: the service sends it to itself when its app is gone.
    #[test]
    fn a_signal_the_parent_ignores_stays_ignored() {
        for ignored in [libc::SIGINT, libc::SIGHUP, libc::SIGTERM] {
            // SAFETY: only SIG_IGN is given (no handler code runs), and the old disposition is put back after
            unsafe {
                let mut ign: libc::sigaction = std::mem::zeroed();
                ign.sa_sigaction = libc::SIG_IGN;
                let mut old: libc::sigaction = std::mem::zeroed();
                libc::sigaction(ignored, &ign, &mut old);
                let set = std::thread::spawn(block_signals).join().unwrap();
                libc::sigaction(ignored, &old, std::ptr::null_mut());
                for sig in [libc::SIGINT, libc::SIGTERM, libc::SIGHUP] {
                    let waited = sig != ignored || sig == libc::SIGTERM;
                    assert_eq!(libc::sigismember(&set, sig) == 1, waited, "signal {sig} with {ignored} ignored");
                }
            }
        }
    }
}
