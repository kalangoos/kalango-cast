//! The model servers (llama-server) the app's kalango-agente starts are the app's, and end with it (critic r1: three
//! llama-server went on using the GPU after the app was closed). The kalango-agente starts a model's server when none
//! answers at its socket and leaves it running in a session of its own for the next request; so:
//!
//! - the app's agents are given sockets in a folder of this run of the app ([`folder`]) for each model nobody else
//!   serves: a server already answering at the person's socket (the system's dictation) is used and never touched, and
//!   a socket the person's environment names is theirs; what the agents start for the app is in that folder only;
//! - a guard process (this program again, with [`GUARD_ARG`]) holds the read end of a pipe whose other end only the app
//!   holds: when the app ends, however (closed, crashed, `kill -9`), the guard ends every server of the folder and
//!   removes it, then ends too;
//! - while the app runs, the guard ends a server of the folder unused for [`IDLE`] (the mark the agent touches before
//!   each request), as the agent does for the system's voice and vision servers;
//! - the agents die with the app (`PR_SET_PDEATHSIG`: the thread that starts one waits for it), so none starts a server
//!   after the guard has swept the folder.
//!
//! A server is known by its process, never by a file a program could have left: a `llama-server` of this user whose
//! `--host` is a socket in the folder.

use std::ffi::OsString;
use std::io::Read as _;
use std::os::fd::{AsRawFd as _, FromRawFd as _, OwnedFd};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::OnceLock;
use std::time::{Duration, Instant, SystemTime};

/// What the app is run with to be the guard: `kalango-cast-app --model-guard FOLDER` (the pipe on its standard input).
pub const GUARD_ARG: &str = "--model-guard";

/// A server of the folder unused this long is ended (the agent's own wait for the voice and vision servers).
pub const IDLE: Duration = Duration::from_secs(10 * 60);

/// How often the guard looks for idle servers.
const LOOK_EVERY: Duration = Duration::from_secs(30);

/// How long an ended server is given to exit before it is killed.
const EXIT_WAIT: Duration = Duration::from_secs(5);

/// The model sockets kalango-agente knows, by the variable that names each and its file in the person's folder.
const SOCKETS: [(&str, &str); 3] = [
    ("KALANGO_MODELO_SOCKET", "modelo.sock"),
    ("KALANGO_MODELO_AUDIO_SOCKET", "modelo-audio.sock"),
    ("KALANGO_MODELO_VISAO_SOCKET", "modelo-visao.sock"),
];

/// The session's runtime folder (as kalango-agente takes it: `XDG_RUNTIME_DIR` when absolute).
fn runtime() -> Option<PathBuf> {
    std::env::var_os("XDG_RUNTIME_DIR").map(PathBuf::from).filter(|p| p.is_absolute())
}

/// Where the runs of the app keep their models' sockets.
fn runs_folder() -> Option<PathBuf> {
    runtime().map(|r| r.join("kalango-cast"))
}

/// This run's folder of model sockets: `$XDG_RUNTIME_DIR/kalango-cast/models-<pid>` (none without a runtime folder: the
/// agents then use the person's sockets, as before).
pub fn folder() -> Option<&'static Path> {
    static FOLDER: OnceLock<Option<PathBuf>> = OnceLock::new();
    FOLDER.get_or_init(|| runs_folder().map(|r| r.join(format!("models-{}", std::process::id())))).as_deref()
}

/// The sockets a kalango-agente of the app is given (variable, socket): each model's in `folder`, except one the
/// environment names already (`env`) and one at which a server answers in the person's folder (`shared`, someone else's).
fn sockets_for(env: impl Fn(&str) -> Option<OsString>, shared: &Path, folder: &Path) -> Vec<(&'static str, PathBuf)> {
    SOCKETS
        .iter()
        .filter(|(var, _)| env(var).is_none_or(|v| v.is_empty()))
        .filter(|(_, file)| std::os::unix::net::UnixStream::connect(shared.join(file)).is_err())
        .map(|(var, file)| (*var, folder.join(file)))
        .collect()
}

/// Makes `cmd` (a kalango-agente) the app's: the model servers it starts are in this run's folder, and it dies with the
/// app (a kalango-agente of a closed app never starts a server).
pub(crate) fn for_agent(cmd: &mut Command) -> &mut Command {
    // (the guard starts with the first agent: an app that never runs one starts nothing; a test's own binary is no app)
    #[cfg(not(test))]
    start_guard();
    if let (Some(folder), Some(rt)) = (folder(), runtime()) {
        for (var, sock) in sockets_for(|v| std::env::var_os(v), &rt.join("kalango"), folder) {
            cmd.env(var, sock);
        }
    }
    dies_with_app(cmd)
}

/// `cmd`'s program gets SIGKILL when the thread that starts it ends (the app's whole process included); one whose
/// parent is already gone by then does not start.
fn dies_with_app(cmd: &mut Command) -> &mut Command {
    use std::os::unix::process::CommandExt as _;
    let parent = std::process::id() as libc::pid_t;
    // SAFETY: between fork and exec only prctl, getppid and _exit run (async-signal-safe, no allocation)
    unsafe {
        cmd.pre_exec(move || {
            libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGKILL, 0, 0, 0);
            if libc::getppid() != parent {
                libc::_exit(1);
            }
            Ok(())
        });
    }
    cmd
}

/// The write end of the guard's pipe: held by the app alone (close-on-exec) until it ends.
static PIPE: OnceLock<OwnedFd> = OnceLock::new();

/// Starts the guard of this run's folder (once), and ends what earlier runs of the app left (a run whose app and guard
/// are both gone: a crash of both, a machine that slept through it). Nothing without a runtime folder.
#[cfg_attr(test, allow(dead_code))]
fn start_guard() {
    static ONCE: std::sync::Once = std::sync::Once::new();
    ONCE.call_once(start_guard_now);
}

#[cfg_attr(test, allow(dead_code))]
fn start_guard_now() {
    let Some(folder) = folder() else { return };
    if let Some(runs) = runs_folder() {
        let _ = std::os::unix::fs::DirBuilderExt::mode(std::fs::DirBuilder::new().recursive(true), 0o700).create(&runs);
        sweep_left_behind(&runs);
    }
    let Ok((reader, writer)) = std::io::pipe() else { return };
    let Ok(me) = std::env::current_exe() else { return };
    let mut cmd = Command::new(me);
    cmd.arg(GUARD_ARG).arg(folder).stdin(reader).stdout(std::process::Stdio::null());
    if cast_core::fork::spawn(crate::captions::closing_inherited(&mut cmd)).is_ok() {
        let _ = PIPE.set(writer.into());
    }
}

/// Whether the guard runs (the app ended: it sweeps); otherwise the app sweeps the folder itself as it closes.
pub fn closing() {
    if PIPE.get().is_none() {
        if let Some(folder) = folder().filter(|f| f.exists()) {
            sweep(folder, None);
            let _ = std::fs::remove_dir_all(folder);
        }
    }
}

/// The guard's life (`kalango-cast-app --model-guard FOLDER`): waits for the app to end (its pipe, on the standard
/// input), ending the folder's idle servers meanwhile; then ends them all and removes the folder.
pub fn guard_main(folder: &Path) -> ! {
    // a session of its own: a signal to the app's terminal or group is not the guard's
    // SAFETY: setsid has no arguments; it fails harmlessly when this process leads a group already
    unsafe { libc::setsid() };
    // SAFETY: the standard input is this process's, open (the pipe); owned from here on
    let input = unsafe { OwnedFd::from_raw_fd(0) };
    guard(input, folder, LOOK_EVERY, IDLE);
    std::process::exit(0)
}

/// Waits on `input` until it ends (the app is gone), ending the servers of `folder` unused for `idle` every `every`; then
/// ends them all, once more a moment later (one an agent was starting as the app ended), and removes the folder.
fn guard(input: OwnedFd, folder: &Path, every: Duration, idle: Duration) {
    let mut input = std::fs::File::from(input);
    loop {
        let mut pfd = libc::pollfd { fd: input.as_raw_fd(), events: libc::POLLIN, revents: 0 };
        // SAFETY: one initialized pollfd, for an open descriptor of ours
        let ready = unsafe { libc::poll(&mut pfd, 1, every.as_millis().min(i32::MAX as u128) as i32) };
        if ready > 0 {
            // nothing is ever written: what is readable is its end (or an error: the app is gone either way)
            let mut b = [0u8; 16];
            match input.read(&mut b) {
                Ok(0) | Err(_) => break,
                Ok(_) => continue,
            }
        }
        if ready < 0 && std::io::Error::last_os_error().kind() != std::io::ErrorKind::Interrupted {
            break;
        }
        sweep(folder, Some(idle));
    }
    sweep(folder, None);
    std::thread::sleep(Duration::from_secs(2));
    sweep(folder, None);
    let _ = std::fs::remove_dir_all(folder);
}

/// The model servers of `folder`: (pid, its socket), from the processes of this user (a `llama-server` whose `--host`
/// is a socket in the folder).
fn servers_in(folder: &Path) -> Vec<(i32, PathBuf)> {
    let Ok(procs) = std::fs::read_dir("/proc") else { return Vec::new() };
    procs.flatten().filter_map(|e| e.file_name().to_str()?.parse::<i32>().ok()).filter_map(|pid| Some((pid, socket_of(pid, folder)?))).collect()
}

/// The socket of process `pid` when it is a model server of `folder`.
fn socket_of(pid: i32, folder: &Path) -> Option<PathBuf> {
    use std::os::unix::ffi::OsStrExt as _;
    let cmdline = std::fs::read(format!("/proc/{pid}/cmdline")).ok()?;
    let args: Vec<&[u8]> = cmdline.split(|b| *b == 0).collect();
    // the program, or the script its interpreter runs (a wrapper the person's KALANGO_LLAMA_SERVER names)
    let named =
        |a: &&[u8]| Path::new(std::ffi::OsStr::from_bytes(a)).file_name().is_some_and(|n| n.as_bytes().windows(12).any(|w| w == b"llama-server"));
    if !args.iter().take(2).any(|a| named(a)) {
        return None;
    }
    let host = args.iter().position(|a| *a == b"--host").and_then(|i| args.get(i + 1))?;
    let sock = PathBuf::from(std::ffi::OsStr::from_bytes(host));
    (sock.parent() == Some(folder)).then_some(sock)
}

/// When the server of `sock` was last used: the agent's mark beside it, else when it started (its pid file, its socket).
fn last_used(sock: &Path) -> Option<SystemTime> {
    ["usado", "pid", "sock"].iter().filter_map(|ext| std::fs::metadata(sock.with_extension(ext)).and_then(|m| m.modified()).ok()).max()
}

/// Ends the model servers of `folder` (only those unused for `idle`, when given): SIGTERM, SIGKILL after
/// [`EXIT_WAIT`]; each by a pidfd checked again before it is signalled (a pid used again by another process is never
/// hit). Their socket and marks go with them.
pub fn sweep(folder: &Path, idle: Option<Duration>) {
    for (pid, sock) in servers_in(folder) {
        if let Some(limit) = idle {
            let unused = last_used(&sock).and_then(|t| t.elapsed().ok());
            if unused.is_none_or(|u| u < limit) {
                continue;
            }
        }
        end(pid, folder);
        for ext in ["sock", "pid", "usado"] {
            let _ = std::fs::remove_file(sock.with_extension(ext));
        }
    }
}

/// Ends model server `pid` of `folder`: by its pidfd, checked to still be that server.
fn end(pid: i32, folder: &Path) {
    // SAFETY: pidfd_open with a pid and no flags; the descriptor is owned right below
    let fd = unsafe { libc::syscall(libc::SYS_pidfd_open, pid, 0) } as i32;
    if fd < 0 {
        return;
    }
    // SAFETY: just opened above, ours
    let fd = unsafe { OwnedFd::from_raw_fd(fd) };
    // (the pidfd names that very process from now on: it is still the server, or it is left alone)
    if socket_of(pid, folder).is_none() {
        return;
    }
    let signal = |sig: libc::c_int| {
        // SAFETY: a signal through our open pidfd, no siginfo
        unsafe { libc::syscall(libc::SYS_pidfd_send_signal, fd.as_raw_fd(), sig, std::ptr::null::<libc::siginfo_t>(), 0) };
    };
    let gone = |wait: Duration| {
        let mut pfd = libc::pollfd { fd: fd.as_raw_fd(), events: libc::POLLIN, revents: 0 };
        // SAFETY: one initialized pollfd for our pidfd (readable once the process has ended)
        unsafe { libc::poll(&mut pfd, 1, wait.as_millis() as i32) > 0 }
    };
    signal(libc::SIGTERM);
    let until = Instant::now() + EXIT_WAIT;
    while Instant::now() < until {
        if gone(Duration::from_millis(100)) {
            return;
        }
    }
    signal(libc::SIGKILL);
    gone(Duration::from_secs(1));
}

/// Ends what runs of the app that are gone left in `runs` (their folders, `models-<pid>`, whose app no longer runs).
fn sweep_left_behind(runs: &Path) {
    let Ok(dirs) = std::fs::read_dir(runs) else { return };
    for d in dirs.flatten() {
        let name = d.file_name();
        let Some(pid) = name.to_str().and_then(|n| n.strip_prefix("models-")).and_then(|p| p.parse::<i32>().ok()) else { continue };
        if pid as u32 == std::process::id() || runs_app(pid) {
            continue;
        }
        let folder = d.path();
        sweep(&folder, None);
        let _ = std::fs::remove_dir_all(&folder);
    }
}

/// Whether process `pid` is an app of Kalango Cast (this program), or the guard of one: by its name, which anyone may
/// read (the app's executable may not be: the app keeps other programs out of its process).
fn runs_app(pid: i32) -> bool {
    let name = |p: &str| std::fs::read(format!("/proc/{p}/comm")).ok();
    name(&pid.to_string()).is_some_and(|n| Some(n) == name("self"))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A stand-in for a model server: a script named `llama-server` that runs until it is ended, with `--host SOCK`
    /// (it dies with the test).
    fn server(dir: &Path, sock: &Path) -> std::process::Child {
        let bin = dir.join("llama-server");
        if !bin.exists() {
            use std::os::unix::fs::PermissionsExt as _;
            std::fs::write(&bin, "#!/bin/sh\nwhile :; do sleep 0.2; done\n").unwrap();
            std::fs::set_permissions(&bin, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        let child = cast_core::fork::spawn(crate::dies_with_test(&bin).args(["--model", "m.gguf", "--host"]).arg(sock)).unwrap();
        let until = Instant::now() + Duration::from_secs(10);
        while socket_of(child.id() as i32, sock.parent().unwrap()).is_none() && Instant::now() < until {
            std::thread::sleep(Duration::from_millis(20));
        }
        child
    }

    fn alive(c: &mut std::process::Child) -> bool {
        c.try_wait().unwrap().is_none()
    }

    fn scratch(name: &str) -> PathBuf {
        let d = cast_core::testing::path(&format!("km-{name}"));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(d.join("models-1")).unwrap();
        d
    }

    /// When the app is gone (its pipe ends: closed, crashed, killed), the guard ends every model server of the run's
    /// folder and removes it; a server elsewhere (the system's, another run's) is left alone. While the app runs, only
    /// a server unused for the idle time is ended.
    #[test]
    fn the_apps_model_servers_end_with_it_or_when_idle() {
        let dir = scratch("guard");
        let folder = dir.join("models-1");
        let elsewhere = dir.join("shared");
        std::fs::create_dir_all(&elsewhere).unwrap();
        let mut used = server(&dir, &folder.join("modelo-audio.sock"));
        let mut idle = server(&dir, &folder.join("modelo.sock"));
        let mut theirs = server(&dir, &elsewhere.join("modelo.sock"));
        std::fs::write(folder.join("modelo-audio.usado"), b"").unwrap();
        let old = SystemTime::now() - Duration::from_secs(1200);
        let mark = std::fs::File::create(folder.join("modelo.usado")).unwrap();
        mark.set_modified(old).unwrap();
        // the app runs: only the idle one ends
        let (reader, writer) = std::io::pipe().unwrap();
        let f = folder.clone();
        let guard = std::thread::spawn(move || super::guard(reader.into(), &f, Duration::from_millis(100), IDLE));
        let until = Instant::now() + Duration::from_secs(10);
        while alive(&mut idle) && Instant::now() < until {
            std::thread::sleep(Duration::from_millis(50));
        }
        assert!(!alive(&mut idle), "unused for longer than the idle time: ended");
        assert!(!folder.join("modelo.usado").exists());
        assert!(alive(&mut used) && alive(&mut theirs), "used now, and someone else's: running");
        // the app ends: every server of its folder ends, the folder goes; someone else's stays
        drop(writer);
        guard.join().unwrap();
        assert!(!alive(&mut used), "ended with the app");
        assert!(!folder.exists(), "the folder is removed");
        assert!(alive(&mut theirs), "someone else's server is never touched");
        let _ = (theirs.kill(), theirs.wait());
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The agents are given this run's sockets for the models nobody serves: a socket the environment names, or one at
    /// which a server answers in the person's folder, is someone else's and kept.
    #[test]
    fn the_agents_start_servers_only_in_the_runs_folder() {
        let dir = scratch("sockets");
        let (shared, folder) = (dir.join("kalango"), dir.join("models-1"));
        std::fs::create_dir_all(&shared).unwrap();
        let none = |_: &str| None;
        assert_eq!(
            sockets_for(none, &shared, &folder),
            vec![
                ("KALANGO_MODELO_SOCKET", folder.join("modelo.sock")),
                ("KALANGO_MODELO_AUDIO_SOCKET", folder.join("modelo-audio.sock")),
                ("KALANGO_MODELO_VISAO_SOCKET", folder.join("modelo-visao.sock")),
            ]
        );
        // the system's voice server answers, the person named the text model's socket: both theirs
        let _listening = std::os::unix::net::UnixListener::bind(shared.join("modelo-audio.sock")).unwrap();
        let named = |v: &str| (v == "KALANGO_MODELO_SOCKET").then(|| OsString::from("/elsewhere/modelo.sock"));
        assert_eq!(sockets_for(named, &shared, &folder), vec![("KALANGO_MODELO_VISAO_SOCKET", folder.join("modelo-visao.sock"))]);
        // a socket file nobody answers at (a server that died) is no one's: the run's own is used
        std::fs::write(shared.join("modelo-visao.sock"), b"").unwrap();
        assert_eq!(sockets_for(named, &shared, &folder).len(), 1);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
