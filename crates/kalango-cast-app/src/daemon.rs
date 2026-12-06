//! The daemon's lifecycle from the app: if `kalango-castd` is not answering on the person's socket, start it as our own
//! child process (no shell: the program and its arguments are passed as they are, the socket is the user-owned one
//! in `$XDG_RUNTIME_DIR`), and stop it when the app exits, but only if the app started it.

use std::os::unix::net::UnixStream;
use std::os::unix::process::ExitStatusExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use cast_core::{tr, trf};

use crate::client;
use crate::model::Msg;

/// The environment variable that points at the daemon's program (for development and tests).
pub const CASTD_ENV: &str = "KALANGO_CASTD";

/// The longest to wait for a daemon we just started to answer: the wait ends as soon as it answers (or exits); this only
/// bounds one that never does (a busy machine can take seconds to start it).
const START_TIMEOUT: Duration = Duration::from_secs(30);
/// How long a daemon gets to finish its recording after SIGTERM before it is killed.
const STOP_TIMEOUT: Duration = Duration::from_secs(35);

/// Whether a daemon answers on `socket` (`record.status`: it answers at once, where `capabilities` first probes the
/// encoders, which takes a good part of a second the app would wait before it registers as the consent handler). An
/// answer ends the wait at once; the bound is for a daemon that is there but stuck (a busy machine).
#[cfg(test)]
pub fn is_running(socket: &Path) -> bool {
    client::probe(socket, None, IS_RUNNING_WITHIN).is_some()
}

/// The longest [`is_running`] waits for an answer.
#[cfg(test)]
const IS_RUNNING_WITHIN: Duration = Duration::from_secs(10);

/// Looks for the daemon's program: `$KALANGO_CASTD`, then next to this program, then the directories of `$PATH`.
pub fn find_binary() -> Option<PathBuf> {
    let is_exe = |p: &Path| p.is_file();
    if let Some(p) = std::env::var_os(CASTD_ENV).filter(|p| !p.is_empty()).map(PathBuf::from) {
        return is_exe(&p).then_some(p);
    }
    if let Some(dir) = std::env::current_exe().ok().and_then(|e| e.parent().map(Path::to_path_buf)) {
        let p = dir.join("kalango-castd");
        if is_exe(&p) {
            return Some(p);
        }
    }
    std::env::var_os("PATH").and_then(|path| std::env::split_paths(&path).map(|d| d.join("kalango-castd")).find(|p| is_exe(p)))
}

/// The descriptor number the daemon finds its end of the secret socketpair on: its standard input. So the process is
/// started without a fork (`posix_spawn`, which sets the standard descriptors itself): a fork runs, in the forking
/// thread, the handlers every library registered for it, and one ran while another thread was closing that library
/// (`libGLX_nvidia`, unloaded by the encoders' probe of the Performance page) and the app died in
/// `pthread_mutex_lock(NULL)` (1 start in 30). Moving the socket to descriptor 3 needed code between fork and exec.
const SECRET_FD: i32 = 0;

/// A random secret (256 bits, hex) from the kernel.
fn new_secret() -> std::io::Result<String> {
    use std::io::Read;
    let mut b = [0u8; 32];
    std::fs::File::open("/dev/urandom")?.read_exact(&mut b)?;
    Ok(b.iter().map(|x| format!("{x:02x}")).collect())
}

/// The byte the daemon sends on the socketpair when it is undumpable and ready for the secret (`cast_engine::rpc::READY`).
const READY: u8 = b'R';

/// The longest the app waits for the daemon's ready byte before it gives up on the secret (the wait ends when the byte
/// comes or the daemon closes its end).
const READY_TIMEOUT: Duration = Duration::from_secs(30);

/// Starts `cmd` and hands it a secret over a **socketpair** the parent keeps: the child finds its end as its standard
/// input (`--secret-fd 0` is added to its arguments; see [`SECRET_FD`]). The handshake: the child makes itself undumpable first and writes one
/// READY byte; **only after reading it** does the parent generate the secret and send it (so nothing secret exists
/// before the daemon is protected), then closes its writing side. If the byte does not come within `ready_timeout`
/// (a stand-in or a daemon that is not ours), no secret is ever created or sent and the result is `None`: the
/// consent then stays on the daemon's terminal. The secret is in neither the environment, the arguments, nor any file;
/// the parent keeps it in memory only. With the secret comes the parent's end of the pair, which the app keeps open for
/// as long as it lives (close-on-exec, so no other child of it holds it): the daemon stops when it closes, which is how
/// a daemon whose app crashed or was killed goes away instead of holding every request with nobody to ask.
pub fn spawn_with_secret(cmd: &mut Command, ready_timeout: Duration) -> std::io::Result<(Child, Option<(String, UnixStream)>)> {
    use std::io::{Read, Write};
    let (mut parent, child_end) = UnixStream::pair()?;
    cmd.arg("--secret-fd").arg(SECRET_FD.to_string());
    // its standard input (posix_spawn puts it there: no fork, no code of ours in the child before exec)
    cmd.stdin(Stdio::from(std::os::fd::OwnedFd::from(child_end)));
    let child = spawn_busy_text(cmd);
    // our copy of the child's end goes with the Command's stdin now: only the pair's parent end stays with the app
    cmd.stdin(Stdio::null());
    let child = child?;
    parent.set_read_timeout(Some(ready_timeout))?;
    parent.set_write_timeout(Some(ready_timeout))?;
    let mut byte = [0u8; 1];
    let ready = parent.read_exact(&mut byte).is_ok() && byte[0] == READY;
    if !ready {
        // never ready: no secret exists, none is sent, and our end closes
        return Ok((child, None));
    }
    let secret = new_secret()?;
    parent.write_all(secret.as_bytes())?;
    parent.shutdown(std::net::Shutdown::Write)?;
    Ok((child, Some((secret, parent))))
}

/// [`Command::spawn`], again a while when its program is "busy" (ETXTBSY: a file open for writing somewhere; round 37, a
/// program just written was still open in a child another thread had forked and not yet turned into its own program,
/// and the start failed now and then): such a hold lasts until that child execs, a moment.
fn spawn_busy_text(cmd: &mut Command) -> std::io::Result<Child> {
    let end = Instant::now() + Duration::from_secs(2);
    loop {
        // (never while a GPU driver starts in this process: see `cast_core::fork`)
        let r = {
            let _starting = cast_core::fork::spawning();
            cmd.spawn()
        };
        match r {
            Err(e) if e.raw_os_error() == Some(libc::ETXTBSY) && Instant::now() < end => std::thread::sleep(Duration::from_millis(10)),
            r => return r,
        }
    }
}

/// When the app starts (or looks for) its service again after it went away: in 1 s, then, while starting fails or the
/// new one goes away again soon, twice as long each time up to 30 s. The wait goes back to 1 s only once a service has
/// stayed up for [`Restarts::HEALTHY`] (one that dies right after it answers never makes a loop of starts every second).
#[derive(Debug, Default)]
pub struct Restarts {
    next: Option<Instant>,
    wait: Duration,
    /// Starting again (until a service answers).
    restarting: bool,
    /// Since when the last service answers.
    healthy_since: Option<Instant>,
}

impl Restarts {
    pub const FIRST: Duration = Duration::from_secs(1);
    pub const MOST: Duration = Duration::from_secs(30);
    pub const HEALTHY: Duration = Duration::from_secs(30);

    fn longer(&mut self, now: Instant) {
        let healthy = self.healthy_since.is_some_and(|h| now.saturating_duration_since(h) >= Self::HEALTHY);
        self.wait = if self.wait.is_zero() || healthy { Self::FIRST } else { (self.wait * 2).min(Self::MOST) };
        self.next = Some(now + self.wait);
        self.healthy_since = None;
        self.restarting = true;
    }

    /// The service went away (or cannot be reached) at `now`: looked for or started again after the wait.
    pub fn gone(&mut self, now: Instant) {
        self.longer(now);
    }

    /// A start, or a look for the service, failed at `now`: the next one waits twice as long (once per try: more
    /// failures told while one is already waited for change nothing).
    pub fn failed(&mut self, now: Instant) {
        if self.next.is_none() {
            self.longer(now);
        }
    }

    /// A service answers at `now`; whether the app was starting it again (it then checks what the old one left).
    pub fn ready(&mut self, now: Instant) -> bool {
        self.next = None;
        self.healthy_since = Some(now);
        std::mem::take(&mut self.restarting)
    }

    /// Whether a start is due at `now` (it is then taken: one start per due time).
    pub fn due(&mut self, now: Instant) -> bool {
        if self.next.is_some_and(|t| now >= t) {
            self.next = None;
            return true;
        }
        false
    }

    /// Whether the app is starting its service again.
    #[cfg(test)]
    pub fn active(&self) -> bool {
        self.restarting
    }
}

/// The stop by force of the app's own service that stopped answering, bound to that very process: the [`Service`] is
/// taken out of the app's slot into this (no new service is started while it is here, and nothing here ever reaches
/// another process). It is asked to stop as on SIGTERM and let run again (SIGCONT: a stopped process takes no other
/// signal) so it finishes its recording; if it is still there after `grace`, it is killed through its own `Child` (an
/// unreaped child's pid is never another's).
pub struct ForcedStop {
    svc: Service,
    deadline: Instant,
    killed: bool,
}

impl ForcedStop {
    /// How long the service has to finish before it is killed.
    pub const GRACE: Duration = Duration::from_secs(5);

    /// Starts stopping `svc` (asked at `now`): None, with the service given back, when the app did not start it.
    pub fn start(svc: Service, now: Instant, grace: Duration) -> Result<ForcedStop, Service> {
        let Some(child) = &svc.child else { return Err(svc) };
        let pid = child.id() as libc::pid_t;
        // SAFETY: kill(2) of our own child (not reaped: its pid is still its own) with plain signal numbers
        unsafe {
            libc::kill(pid, libc::SIGTERM);
            libc::kill(pid, libc::SIGCONT);
        }
        Ok(ForcedStop { svc, deadline: now + grace, killed: false })
    }

    /// At `now`: how the process ended, once it did (then this is over); killed (once) when the grace has run out.
    pub fn poll(&mut self, now: Instant) -> Option<String> {
        if let Some(why) = self.svc.exited() {
            return Some(why);
        }
        if now >= self.deadline && !self.killed {
            self.killed = true;
            if let Some(child) = self.svc.child.as_mut() {
                let _ = child.kill();
            }
        }
        None
    }
}

/// The window's decisions about its service, in one place (tested here; the window only acts on them): when to start it
/// (and whether a service found running may be used: only at the very first start), when to start it again (never
/// while its own still exists or one is being stopped by force), and the stop by force of a frozen one.
#[derive(Default)]
pub struct Lifecycle {
    started_once: bool,
    pub restarts: Restarts,
    forced: Option<ForcedStop>,
    /// The window is quitting: no service is started any more (round 38: one was started 5.5 s after SIGTERM, while
    /// the window's own was still finishing the file, because the quit had taken it out of the window's hands).
    quitting: bool,
}

impl Lifecycle {
    /// A start (or a look for the service) now: whether a service found running may be used. Only the first time: after
    /// that, whatever answers at the socket is never adopted (the window starts its own).
    pub fn starting(&mut self) -> bool {
        !std::mem::replace(&mut self.started_once, true)
    }

    /// Whether the service is to be started again at `now` (the due time is taken then): never while the window's own
    /// service still exists (`own_alive`, even frozen) or one is being stopped by force.
    pub fn restart_due(&mut self, now: Instant, own_alive: bool) -> bool {
        if own_alive || self.forced.is_some() || self.quitting {
            return false;
        }
        self.restarts.due(now)
    }

    /// The window quits: from now on no service is started, whatever is due.
    pub fn quit(&mut self) {
        self.quitting = true;
    }

    /// Whether a service may be started now (never while the window quits).
    pub fn may_start(&self) -> bool {
        !self.quitting
    }

    /// Stops `svc` by force (see [`ForcedStop`]); one at a time. Gives the service back when it is not the window's to
    /// stop, or one is being stopped already.
    pub fn force_stop(&mut self, svc: Service, now: Instant, grace: Duration) -> Result<(), Service> {
        if self.forced.is_some() {
            return Err(svc);
        }
        self.forced = Some(ForcedStop::start(svc, now, grace)?);
        Ok(())
    }

    /// Whether a service is being stopped by force.
    pub fn forcing(&self) -> bool {
        self.forced.is_some()
    }

    /// At `now`: how the service being stopped by force ended, once it did (then it is over, and another is started
    /// after the restart wait).
    pub fn poll_forced(&mut self, now: Instant) -> Option<String> {
        let why = self.forced.as_mut()?.poll(now)?;
        self.forced = None;
        self.restarts.gone(now);
        Some(why)
    }

    /// The service being stopped by force, for the window's close (it finishes stopping it, bounded).
    pub fn take_forced(&mut self) -> Option<ForcedStop> {
        self.forced.take()
    }
}

/// The service as the app sees it; dropping it stops the daemon if the app started it.
pub struct Service {
    child: Option<Child>,
    /// The consent-handler secret of the daemon we spawned, if it said it was ready (memory only; never logged or
    /// written). None: no handler, consent stays on the daemon's terminal.
    secret: Option<String>,
    /// Our end of the secret's socket pair, open while the app lives: the daemon we started stops when it closes.
    owner: Option<UnixStream>,
    /// The service's process (pid and start): the one every connection of the app must reach (the child we started,
    /// which we do not reap while it lives, so its pid is never another's; or the daemon found running, as it was then).
    daemon: Option<(u32, u64)>,
}

impl Service {
    /// The secret to register as the consent handler with (only for a daemon this app spawned).
    #[cfg(test)]
    pub fn secret(&self) -> Option<&str> {
        self.secret.as_deref()
    }

    /// Who the service is: its process, which every connection of the app must reach, and the secret (only for a
    /// daemon this app started; one it did not start gets none).
    pub fn credential(&self) -> client::Trust {
        client::Trust { daemon: self.daemon, secret: self.secret.clone().filter(|_| self.child.is_some()) }
    }

    /// Whether this app started the daemon (and so stops it on exit).
    pub fn started_by_app(&self) -> bool {
        self.child.is_some()
    }

    /// Uses the daemon on `socket` if there is one, otherwise starts `binary` on it and waits until it answers.
    #[cfg(test)]
    pub fn ensure_running(socket: &Path, binary: Option<&Path>) -> Result<Service, String> {
        Service::ensure_running_as(socket, binary, true)
    }

    /// [`Service::ensure_running`], adopting a service found at the socket only with `adopt` (the window's very first
    /// start). Without it (the window's own service went away, or the one it used did) whatever answers at the socket is
    /// never used, whoever it says it is: the window starts its own (with the secret pair) once the place is free.
    pub fn ensure_running_as(socket: &Path, binary: Option<&Path>, adopt: bool) -> Result<Service, String> {
        if !adopt && UnixStream::connect(socket).is_ok() {
            return Err(tr("Another program answers in the recording service's place: Kalango Cast does not use it, and starts its own service once the place is free").to_string());
        }
        if let Some(found) = client::probe(socket, None, Duration::from_secs(2)).filter(|_| adopt) {
            // a daemon the app did not start: the one that answered now is the one it talks to from now on
            return Ok(Service { child: None, secret: None, owner: None, daemon: Some(found) });
        }
        let binary = binary.ok_or_else(|| tr("kalango-castd was not found: install it next to this app or set KALANGO_CASTD").to_string())?;
        let mut cmd = Command::new(binary);
        cmd.arg("--socket").arg(socket);
        as_service(&mut cmd, socket);
        let (mut child, handshake) =
            spawn_with_secret(&mut cmd, READY_TIMEOUT).map_err(|e| format!("{}: {}", binary.display(), cast_core::text::humane(&e.to_string())))?;
        let (secret, owner) = handshake.map_or((None, None), |(s, o)| (Some(s), Some(o)));
        let end = Instant::now() + START_TIMEOUT;
        loop {
            if let Some(answered) = client::probe(socket, Some(child.id()), Duration::from_secs(2)) {
                // our own child, or somebody else who took the socket's place: never trusted as the service
                if answered.0 == child.id() && client::process_start(child.id()) == Some(answered.1) {
                    return Ok(Service { child: Some(child), secret, owner, daemon: Some(answered) });
                }
                let _ = child.kill();
                let _ = child.wait();
                return Err(client::impostor().message());
            }
            if let Ok(Some(status)) = child.try_wait() {
                let how = match (status.code(), status.signal()) {
                    (Some(c), _) => trf("exit code {code}", &[("code", c.to_string())]),
                    (None, Some(s)) => trf("signal {signal}", &[("signal", s.to_string())]),
                    _ => String::new(),
                };
                return Err(trf(
                    "kalango-castd exited right away ({how}); see {log}",
                    &[("how", how), ("log", log_path(socket).display().to_string())],
                ));
            }
            if Instant::now() >= end {
                let _ = child.kill();
                let _ = child.wait();
                return Err(tr("kalango-castd did not answer in time").to_string());
            }
            std::thread::sleep(Duration::from_millis(50));
        }
    }

    /// Starts (or finds) the daemon on `socket`, then makes it known to the event connection at once, with the secret
    /// when the app started it: the app registers as the consent handler right after the daemon answers (a daemon the
    /// app started holds every recording request until then, and never prints their codes). Blocking: run it off the
    /// main loop. The service goes to `slot`; the message is what the window is told. Never while the window quits
    /// (`quitting`, round 38): nothing is started, and one started meanwhile is stopped, not kept.
    pub fn bring_up(
        socket: &Path,
        binary: Option<&Path>,
        adopt: bool,
        cred: &client::Credential,
        slot: &std::sync::Mutex<Option<Service>>,
        quitting: &std::sync::atomic::AtomicBool,
    ) -> Msg {
        let leaving = || Msg::DaemonUnavailable(tr("Kalango Cast is closing").to_string());
        if quitting.load(std::sync::atomic::Ordering::SeqCst) {
            return leaving();
        }
        match Service::ensure_running_as(socket, binary, adopt) {
            Ok(svc) => {
                let started = svc.started_by_app();
                let Some(trust) = Service::keep(svc, slot, quitting) else {
                    return leaving();
                };
                crate::say!(
                    "kalango-cast-app: {}",
                    if started { "started kalango-castd (stopped when the app exits)" } else { "using the running kalango-castd" }
                );
                // the handler secret is kept in memory only, and the event connection goes with it now
                cred.set(trust);
                Msg::DaemonReady
            }
            Err(e) => {
                // no daemon of ours: the event connection still tries (one may be started later), with no secret
                cred.set(client::Trust::default());
                Msg::DaemonUnavailable(e)
            }
        }
    }

    /// Puts a service just started (or found) into the window's `slot`, unless the window quits: then it is let go (one
    /// the window started is stopped). Decided under the slot's lock, and the quit says so before it takes the slot:
    /// either the quit takes it, or it is stopped here. Gives back the service's credential when kept.
    fn keep(svc: Service, slot: &std::sync::Mutex<Option<Service>>, quitting: &std::sync::atomic::AtomicBool) -> Option<client::Trust> {
        let mut s = slot.lock().unwrap_or_else(|p| p.into_inner());
        if quitting.load(std::sync::atomic::Ordering::SeqCst) {
            drop(s);
            drop(svc);
            return None;
        }
        let trust = svc.credential();
        *s = Some(svc);
        Some(trust)
    }

    /// The service this app started, gone: its process ended (it exited, crashed or was killed), said in words. The
    /// process is reaped and forgotten here (never signalled later: its pid may be another's by then). None while it
    /// runs, and for a daemon the app did not start (it is not ours to watch).
    pub fn exited(&mut self) -> Option<String> {
        let status = self.child.as_mut()?.try_wait().ok()??;
        self.child = None;
        self.daemon = None;
        drop(self.owner.take());
        Some(match (status.code(), status.signal()) {
            (Some(c), _) => trf("kalango-castd exited with code {code}", &[("code", c.to_string())]),
            (None, Some(s)) => trf("kalango-castd was ended by signal {signal}", &[("signal", s.to_string())]),
            _ => tr("kalango-castd ended").to_string(),
        })
    }

    /// Stops the daemon if the app started it: SIGTERM (it finishes the recording and removes its socket), then a
    /// kill if it does not leave in time.
    pub fn stop(&mut self) {
        let Some(mut child) = self.child.take() else { return };
        // SAFETY: kill(2) with the pid of our own live child and plain signal numbers. SIGCONT too: a service that was
        // stopped (frozen, SIGSTOP) takes no other signal, and would never finish its file
        unsafe {
            libc::kill(child.id() as libc::pid_t, libc::SIGTERM);
            libc::kill(child.id() as libc::pid_t, libc::SIGCONT);
        }
        // (letting go of our end of the pair says the same: the daemon stops when its app is gone)
        drop(self.owner.take());
        let end = Instant::now() + STOP_TIMEOUT;
        while Instant::now() < end {
            if matches!(child.try_wait(), Ok(Some(_))) {
                return;
            }
            std::thread::sleep(Duration::from_millis(25));
        }
        let _ = child.kill();
        let _ = child.wait();
    }
}

impl Drop for Service {
    fn drop(&mut self) {
        self.stop();
    }
}

/// How the service's process is started (its standard input is the secret's pair, given by [`spawn_with_secret`]).
fn as_service(cmd: &mut Command, socket: &Path) {
    cmd.stdout(Stdio::null());
    // a process group of its own: the terminal the app was started from closing (SIGHUP to the app's group) or a
    // Ctrl+C there reaches the app, which finishes the recording and then stops this service; never the service
    // alone, mid-recording. (The app still owns it: the service stops when the app's end of the pair closes.)
    std::os::unix::process::CommandExt::process_group(cmd, 0);
    // its messages go to a file the person owns, next to the socket's folder (never to a terminal we do not own)
    match log_file(socket) {
        Some(f) => cmd.stderr(Stdio::from(f)),
        None => cmd.stderr(Stdio::null()),
    };
}

fn log_path(socket: &Path) -> PathBuf {
    socket.parent().map(|d| d.join("castd.log")).unwrap_or_else(|| PathBuf::from("castd.log"))
}

/// The daemon's log, opened for appending in the socket's folder (0700, ours), mode 0600.
fn log_file(socket: &Path) -> Option<std::fs::File> {
    use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
    let dir = socket.parent()?;
    // 0700 and ours, as the daemon requires of the socket's folder (it refuses a folder open to others)
    std::fs::DirBuilder::new().recursive(true).mode(0o700).create(dir).ok()?;
    std::fs::OpenOptions::new().create(true).append(true).mode(0o600).custom_flags(libc::O_NOFOLLOW).open(log_path(socket)).ok()
}

#[cfg(test)]
mod tests {
    /// Closing waits for the engine longer than the engine waits for a recording being stopped or finished.
    #[test]
    fn closing_waits_longer_than_the_engine_finishes() {
        assert!(STOP_TIMEOUT > cast_engine::rpc::FINISH_WAIT);
    }
    use super::*;
    use cast_engine::rpc::{self, Daemon};
    use serde_json::json;
    use std::sync::Arc;

    /// Ends the test thread's watch when the test ends.
    struct Watch(Arc<std::sync::atomic::AtomicBool>);

    impl Drop for Watch {
        fn drop(&mut self) {
            self.0.store(true, std::sync::atomic::Ordering::Release);
        }
    }

    thread_local! {
        static WATCH: std::cell::RefCell<Option<Watch>> = const { std::cell::RefCell::new(None) };
    }

    /// A test that hangs fails the run instead of blocking it: past 120 s the binary says which and aborts.
    fn watch() {
        WATCH.with(|w| {
            if w.borrow().is_some() {
                return;
            }
            let done = Arc::new(std::sync::atomic::AtomicBool::new(false));
            let (d2, name) = (done.clone(), std::thread::current().name().unwrap_or("?").to_string());
            std::thread::spawn(move || {
                let end = Instant::now() + Duration::from_secs(120);
                while !d2.load(std::sync::atomic::Ordering::Acquire) {
                    if Instant::now() >= end {
                        eprintln!("{name}: still running after 120 s: the tests are stopped (a hang fails)");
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
        let dir = cast_core::testing::path(&format!("kalango-cast-app-{name}"));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    /// Starts the service from a stand-in this test has just written, as the app does (the start itself waits a while
    /// for a program that is "busy": [`spawn_busy_text`]; round 37, this helper matched the system's English words for
    /// it, which the app now says in plain Portuguese, and the test failed now and then).
    fn ensure_running_written(sock: &Path, bin: &Path) -> Result<Service, String> {
        Service::ensure_running(sock, Some(bin))
    }

    /// A program still open for writing somewhere (a child another thread forked holds a copy of the descriptor that
    /// wrote it, until that child's own exec) starts once it is closed, not "text file busy" (round 37).
    #[test]
    fn a_program_still_open_for_writing_starts_once_closed() {
        use std::os::unix::fs::PermissionsExt;
        let dir = scratch("busy-text");
        let prog = dir.join("prog.sh");
        std::fs::write(&prog, "#!/bin/sh\nexit 0\n").unwrap();
        std::fs::set_permissions(&prog, std::fs::Permissions::from_mode(0o700)).unwrap();
        let held = std::fs::OpenOptions::new().write(true).open(&prog).unwrap();
        let p2 = prog.clone();
        let t = Instant::now();
        let starting = std::thread::spawn(move || spawn_busy_text(&mut Command::new(&p2)).map(|mut c| c.wait()));
        std::thread::sleep(Duration::from_millis(200));
        drop(held);
        let started = starting.join().unwrap();
        assert!(started.is_ok_and(|w| w.is_ok_and(|s| s.success())), "it started once the file was closed");
        assert!(t.elapsed() >= Duration::from_millis(200), "it waited for it: {:?}", t.elapsed());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_daemon_that_is_already_running_is_used_and_never_stopped() {
        let dir = scratch("running");
        let sock = dir.join("kalango").join("cast.sock");
        let listener = rpc::bind(&sock).unwrap();
        let d = Arc::new(Daemon::default());
        std::thread::spawn(move || d.serve(listener));
        let mut s = Service::ensure_running(&sock, None).unwrap();
        assert!(!s.started_by_app());
        s.stop();
        assert!(is_running(&sock), "not ours: still there");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn without_a_daemon_and_without_a_program_the_reason_is_given() {
        let dir = scratch("none");
        let sock = dir.join("kalango").join("cast.sock");
        let e = Service::ensure_running(&sock, None).err().unwrap();
        assert!(e.contains("kalango-castd"), "{e}");
        let e = Service::ensure_running(&sock, Some(&dir.join("not-there"))).err().unwrap();
        assert!(e.contains("not-there"), "{e}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_program_that_exits_at_once_is_reported_with_its_log() {
        let dir = scratch("exits");
        let sock = dir.join("kalango").join("cast.sock");
        // `false` ignores its arguments and exits 1: a daemon that cannot start
        let false_bin = ["/bin/false", "/usr/bin/false"].into_iter().map(PathBuf::from).find(|p| p.exists()).expect("false");
        let t = Instant::now();
        let e = Service::ensure_running(&sock, Some(&false_bin)).err().unwrap();
        assert!(e.contains("castd.log"), "the reason points at the log: {e}");
        // seen at once: the app holds no copy of the daemon's end of the pair, so the ready byte's wait ends when it exits
        assert!(t.elapsed() < READY_TIMEOUT, "not after the ready byte's whole wait: {:?}", t.elapsed());
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A stand-in daemon in bash: reads its end of the pair, on the descriptor its `--secret-fd` names (`$2`), before saying
    /// ready (to see whether anything was written early), says ready (or not), reads the secret, then waits so /proc can be
    /// inspected. (The real daemon too finds the pair where its argument says: a pair put on another descriptor fails.)
    /// It and what it starts die with the test ([`crate::dies_with_test`]; round 40: its `sleep 30` outlived it).
    fn stand_in(dir: &std::path::Path, say_ready: bool) -> Command {
        let script = if say_ready {
            r#"read -t 0.4 -n 64 early <&"$2"; echo -n "${#early}" > "$0.early"; printf R >&"$2"; read -n 64 got <&"$2"; echo -n "$got" > "$0"; $HOLD sleep 30; :"#
        } else {
            // never ready: tries to read the secret anyway, after the app has given up
            r#"$HOLD sleep 1; read -t 1 -n 64 got <&"$2"; echo -n "${got}" > "$0"; echo -n done > "$0.end"; $HOLD sleep 30; :"#
        };
        let mut cmd = crate::dies_with_test("/bin/bash");
        cmd.arg("-c").arg(script).arg(dir.join("seen"));
        cmd
    }

    /// The pid of the one child of `pid` (its only thread's), once it has one.
    fn child_of(pid: u32) -> u32 {
        let end = Instant::now() + Duration::from_secs(10);
        loop {
            let kids = std::fs::read_to_string(format!("/proc/{pid}/task/{pid}/children")).unwrap_or_default();
            if let Some(k) = kids.split_whitespace().next().and_then(|k| k.parse().ok()) {
                return k;
            }
            assert!(Instant::now() < end, "{pid} started nothing");
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    /// When `pid` started (`/proc/<pid>/stat`, field 22): None once it is gone, or only a zombie.
    fn started(pid: u32) -> Option<u64> {
        let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
        let fields: Vec<&str> = stat[stat.rfind(')')? + 2..].split(' ').collect();
        if fields.first() == Some(&"Z") {
            return None;
        }
        fields.get(19)?.parse().ok()
    }

    /// Waits (bounded) until the process `pid` that started at `start` is gone.
    fn gone(pid: u32, start: u64, what: &str) {
        let end = Instant::now() + Duration::from_secs(5);
        while started(pid) == Some(start) {
            assert!(Instant::now() < end, "{what} ({pid}) outlived its test");
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    /// A test's stand-in and the `sleep` it waits in never outlive the test (round 40: each killed stand-in left its
    /// `sleep 30` running for 30 s, and a test process killed from outside left them all): the stand-in killed by the
    /// test takes its sleep with it, and the test's thread ending takes both.
    #[test]
    fn a_stand_in_and_what_it_starts_die_with_the_test() {
        let dir = scratch("stand-in-dies");
        // killed by the test: its sleep goes with it
        let (mut child, handshake) = spawn_with_secret(&mut stand_in(&dir, true), READY_TIMEOUT).unwrap();
        assert!(handshake.is_some(), "ready");
        let sleep = child_of(child.id());
        let start = started(sleep).expect("its sleep runs");
        let _ = (child.kill(), child.wait());
        gone(sleep, start, "the killed stand-in's sleep");
        // the test's thread ends (as if the test were killed: nothing of it is dropped): both go
        let dir2 = dir.clone();
        let (pid, sleep) = std::thread::spawn(move || {
            let (child, handshake) = spawn_with_secret(&mut stand_in(&dir2, true), READY_TIMEOUT).unwrap();
            let pid = child.id();
            let sleep = child_of(pid);
            std::mem::forget((child, handshake));
            (pid, sleep)
        })
        .join()
        .unwrap();
        // (its own child: reaped here, then the sleep it started)
        let mut status = 0;
        let end = Instant::now() + Duration::from_secs(5);
        // SAFETY: waitpid on our own child's pid, with a pointer to a local int.
        while unsafe { libc::waitpid(pid as libc::pid_t, &mut status, libc::WNOHANG) } == 0 {
            assert!(Instant::now() < end, "the stand-in outlived its test");
            std::thread::sleep(Duration::from_millis(10));
        }
        if let Some(start) = started(sleep) {
            gone(sleep, start, "the stand-in's sleep");
        }
        // the never-ready one and the plain program too
        let (mut late, none) = spawn_with_secret(&mut stand_in(&dir, false), Duration::from_millis(100)).unwrap();
        assert!(none.is_none());
        let sleep = child_of(late.id());
        let start = started(sleep).expect("its sleep runs");
        let _ = (late.kill(), late.wait());
        gone(sleep, start, "the never-ready stand-in's sleep");
        let _ = std::fs::remove_dir_all(&dir);
    }

    fn wait_for(path: &std::path::Path) -> String {
        let end = Instant::now() + Duration::from_secs(8);
        loop {
            if let Ok(s) = std::fs::read_to_string(path) {
                if !s.is_empty() || path.to_string_lossy().ends_with("seen") {
                    return s;
                }
            }
            assert!(Instant::now() < end, "{} never appeared", path.display());
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    #[test]
    fn the_secret_is_sent_only_after_ready_and_is_nowhere_else() {
        let dir = scratch("handshake");
        let (child, handshake) = spawn_with_secret(&mut stand_in(&dir, true), READY_TIMEOUT).unwrap();
        let (secret, owner) = handshake.expect("the daemon said ready");
        assert_eq!(secret.len(), 64);
        // nothing had been written to the daemon's end before it said ready
        assert_eq!(wait_for(&dir.join("seen.early")), "0");
        let end = Instant::now() + Duration::from_secs(5);
        while std::fs::read_to_string(dir.join("seen")).map(|s| s.is_empty()).unwrap_or(true) {
            assert!(Instant::now() < end, "the daemon never got the secret");
            std::thread::sleep(Duration::from_millis(20));
        }
        assert_eq!(std::fs::read_to_string(dir.join("seen")).unwrap(), secret);
        let pid = child.id();
        let cmdline = std::fs::read(format!("/proc/{pid}/cmdline")).unwrap();
        let environ = std::fs::read(format!("/proc/{pid}/environ")).unwrap();
        let has = |hay: &[u8]| hay.windows(secret.len()).any(|w| w == secret.as_bytes());
        assert!(!has(&cmdline), "not in the arguments");
        assert!(!has(&environ), "not in the environment");
        assert!(String::from_utf8_lossy(&cmdline).contains("--secret-fd"));
        // the app keeps the secret with this very daemon's pid (the only process it goes to), never its own
        let pid = child.id();
        let started = client::process_start(pid).unwrap();
        let svc = Service { child: Some(child), secret: Some(secret.clone()), owner: Some(owner), daemon: Some((pid, started)) };
        assert_eq!(svc.credential(), client::Trust { daemon: Some((pid, started)), secret: Some(secret.clone()) });
        assert_ne!(pid, std::process::id());
        let found = Service { child: None, secret: Some(secret.clone()), owner: None, daemon: Some((pid, started)) };
        assert_eq!(found.credential().secret, None, "no daemon of ours: no secret");
        let mut svc = svc;
        let mut child = svc.child.take().expect("the stand-in");
        let (mut c2, s2) = spawn_with_secret(crate::dies_with_test("/bin/sleep").arg("30"), Duration::from_millis(100)).unwrap();
        assert!(s2.is_none());
        let _ = (child.kill(), child.wait(), c2.kill(), c2.wait());
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The daemon the app just started must be the one that answers at the socket: when another process answers there
    /// (it took the path while our child did not bind it), the app refuses it as its service, gives it no secret and stops
    /// its child; the reason is said.
    #[test]
    fn a_process_that_answers_in_place_of_the_child_is_refused() {
        use std::os::unix::fs::PermissionsExt;
        let dir = scratch("not-the-child");
        let sock = dir.join("kalango").join("cast.sock");
        // our "daemon": says ready, takes the secret, and stays without ever binding the socket
        let child = dir.join("castd-stand-in.sh");
        // (dying with the test: round 40)
        std::fs::write(
            &child,
            format!(
                "#!/bin/bash\n# its arguments: --socket PATH --secret-fd N\nprintf R >&\"$4\"\n{hold} cat <&\"$4\" >/dev/null\nexec {hold} sleep 30\n",
                hold = crate::hold().join(" ")
            ),
        )
        .unwrap();
        std::fs::set_permissions(&child, std::fs::Permissions::from_mode(0o700)).unwrap();
        // the other process: a daemon in this test process, which takes the path a moment after the child started
        let impostor = {
            let sock = sock.clone();
            std::thread::spawn(move || {
                std::thread::sleep(Duration::from_millis(400));
                let listener = rpc::bind(&sock).unwrap();
                let d = Arc::new(Daemon::default());
                std::thread::spawn(move || d.serve(listener));
            })
        };
        let t = Instant::now();
        let r = ensure_running_written(&sock, &child);
        impostor.join().unwrap();
        let e = r.err().expect("another process at the socket is never the service");
        assert_eq!(e, client::impostor().message());
        assert!(t.elapsed() < START_TIMEOUT, "refused as soon as it answered: {:?}", t.elapsed());
        let _ = std::fs::remove_dir_all(&dir);
    }

    thread_local! {
        /// Forks counted by a fork handler of this process (as the libraries register theirs), by the thread that
        /// forks (the handler runs in it): the other tests' programs, started meanwhile on their threads, do not count.
        static FORKS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    }

    extern "C" fn count_fork() {
        FORKS.with(|n| n.set(n.get() + 1));
    }

    /// The daemon's process is started without a fork: no library's fork handler runs (one that ran while another
    /// thread was unloading its library crashed the app), and the secret still reaches it, on its standard input.
    #[test]
    fn the_daemon_is_started_without_a_fork() {
        // SAFETY: registers a plain function that only adds to a counter of the thread it runs in (safe in any thread)
        assert_eq!(unsafe { libc::pthread_atfork(Some(count_fork), None, None) }, 0);
        let dir = scratch("no-fork");
        // started as the service is (its own process group, its messages to the log)
        let mut cmd = stand_in(&dir, true);
        as_service(&mut cmd, &dir.join("kalango").join("cast.sock"));
        let before = FORKS.with(std::cell::Cell::get);
        let (mut child, handshake) = spawn_with_secret(&mut cmd, READY_TIMEOUT).unwrap();
        assert_eq!(FORKS.with(std::cell::Cell::get), before, "no fork: the fork handlers never ran");
        let (secret, _owner) = handshake.expect("the daemon said ready");
        let end = Instant::now() + Duration::from_secs(5);
        while std::fs::read_to_string(dir.join("seen")).map(|s| s.is_empty()).unwrap_or(true) {
            assert!(Instant::now() < end, "the daemon never got the secret");
            std::thread::sleep(Duration::from_millis(20));
        }
        assert_eq!(std::fs::read_to_string(dir.join("seen")).unwrap(), secret, "the secret reached it, on its standard input");
        let _ = (child.kill(), child.wait());
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The service the app starts has a process group of its own: the SIGHUP or the Ctrl+C of the app's terminal (sent
    /// to the app's group) reaches the app, which finishes the recording first; never the service alone.
    #[test]
    fn the_service_gets_a_process_group_of_its_own() {
        let dir = scratch("own-group");
        let sock = dir.join("kalango").join("cast.sock");
        let seen = dir.join("pgid");
        // a stand-in that writes its process group and its pid, then exits (a daemon that cannot start)
        let bin = dir.join("castd");
        std::fs::write(&bin, format!("#!/bin/bash\nread -r _ _ _ _ pgid _ < /proc/$$/stat; echo \"$pgid $$\" > {}\nexit 1\n", seen.display()))
            .unwrap();
        std::fs::set_permissions(&bin, std::os::unix::fs::PermissionsExt::from_mode(0o700)).unwrap();
        assert!(ensure_running_written(&sock, &bin).is_err());
        let text = std::fs::read_to_string(&seen).unwrap();
        let (pgid, pid) = text.trim().split_once(' ').unwrap();
        assert_eq!(pgid, pid, "the leader of its own group: {text}");
        // SAFETY: getpgrp has no preconditions
        assert_ne!(pgid.parse::<i32>().unwrap(), unsafe { libc::getpgrp() }, "not the app's group");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The app's own service, killed: the app sees its process end (with the signal), forgets it, and does not signal
    /// it again; restarts come at once, then back off while they fail, and stop when it answers.
    #[test]
    fn a_killed_service_is_seen_gone_and_started_again_with_backoff() {
        let dir = scratch("killed");
        let (child, handshake) = spawn_with_secret(&mut stand_in(&dir, true), READY_TIMEOUT).unwrap();
        let (secret, owner) = handshake.expect("ready");
        let pid = child.id();
        let mut svc = Service { child: Some(child), secret: Some(secret), owner: Some(owner), daemon: Some((pid, 0)) };
        assert_eq!(svc.exited(), None, "running");
        // SAFETY: kill(2) of our own live child with a plain signal number
        unsafe { libc::kill(pid as libc::pid_t, libc::SIGKILL) };
        let end = Instant::now() + Duration::from_secs(5);
        let why = loop {
            if let Some(w) = svc.exited() {
                break w;
            }
            assert!(Instant::now() < end, "never seen gone");
            std::thread::sleep(Duration::from_millis(10));
        };
        assert_eq!(why, trf("kalango-castd was ended by signal {signal}", &[("signal", libc::SIGKILL.to_string())]));
        assert!(!svc.started_by_app() && svc.credential().daemon.is_none(), "forgotten");
        assert!(svc.owner.is_none(), "the owner's end of the pair let go (a daemon of it left would stop)");
        assert_eq!(svc.exited(), None, "said once");
        drop(svc);
        let t = Instant::now();
        let mut r = Restarts::default();
        assert!(!r.active() && !r.due(t + Duration::from_secs(99)));
        r.gone(t);
        assert!(r.active() && !r.due(t) && r.due(t + Restarts::FIRST));
        assert!(!r.due(t + Restarts::FIRST), "taken");
        let mut at = t + Restarts::FIRST;
        let mut waits = Vec::new();
        let next_wait = |r: &mut Restarts, at: Instant| {
            let mut w = Duration::ZERO;
            while !r.due(at + w) {
                w += Duration::from_millis(250);
            }
            w
        };
        for _ in 0..6 {
            r.failed(at);
            r.failed(at + Duration::from_millis(100));
            let w = next_wait(&mut r, at);
            waits.push(w.as_secs());
            at += w;
        }
        assert_eq!(waits, [2, 4, 8, 16, 30, 30]);
        // a service that answers, then dies 5 s later (a crash loop): the wait does not go back to 1 s
        assert!(r.ready(at), "it was restarting");
        assert!(!r.active());
        r.gone(at + Duration::from_secs(5));
        assert_eq!(next_wait(&mut r, at + Duration::from_secs(5)), Restarts::MOST);
        // one that stays up 30 s: back to 1 s
        at += Duration::from_secs(40);
        assert!(r.ready(at));
        assert!(!r.ready(at), "said once");
        r.gone(at + Restarts::HEALTHY);
        assert_eq!(next_wait(&mut r, at + Restarts::HEALTHY), Restarts::FIRST);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// After the window's own service went away, whatever answers at the socket is never adopted (round 22: a program
    /// listening there was taken for the running service): refused, nothing started over it; once the place is free,
    /// the window's own is started. At the very first start, a running service is still used (and checked).
    #[test]
    fn after_its_own_went_away_the_window_never_adopts_what_answers() {
        let dir = scratch("no-adopt");
        let sock = dir.join("kalango").join("cast.sock");
        let listener = rpc::bind(&sock).unwrap();
        let d = Arc::new(Daemon::default());
        let d2 = d.clone();
        std::thread::spawn(move || d2.serve(listener));
        let e = Service::ensure_running_as(&sock, Some(Path::new("/nonexistent/castd")), false).err().expect("refused");
        assert_eq!(e, tr("Another program answers in the recording service's place: Kalango Cast does not use it, and starts its own service once the place is free"));
        let first = Service::ensure_running_as(&sock, None, true).unwrap();
        assert!(!first.started_by_app() && first.credential().daemon.is_some(), "the first start uses a running service");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A service of the app as a test makes it: `script` run by bash, the pair given as for the real one. It dies with
    /// the test's thread (round 39: a test process killed from outside, by a time limit, left one running for hours; the
    /// real service stops when its app's end of the pair closes, a script does not watch it).
    fn own(dir: &Path, script: &str) -> Service {
        let mut cmd = crate::dies_with_test("/bin/bash");
        cmd.arg("-c").arg(script).arg(dir.join("x"));
        let (child, handshake) = spawn_with_secret(&mut cmd, Duration::from_millis(50)).unwrap();
        let pid = child.id();
        Service { child: Some(child), secret: None, owner: handshake.map(|(_, o)| o), daemon: Some((pid, 0)) }
    }

    fn poll_until_gone(f: &mut ForcedStop, within: Duration) -> (String, Duration) {
        let t = Instant::now();
        loop {
            if let Some(why) = f.poll(Instant::now()) {
                return (why, t.elapsed());
            }
            assert!(t.elapsed() < within, "never went");
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    /// A frozen service (SIGSTOP) asked to stop goes at once, by its SIGTERM (it can finish its file), not by the kill
    /// at the end of the grace: the SIGCONT lets it take the SIGTERM.
    #[test]
    fn a_frozen_service_asked_to_stop_ends_on_its_sigterm() {
        let dir = scratch("frozen-stop");
        let svc = own(&dir, "trap 'echo -n bye > \"$0.bye\"; exit 0' TERM; while :; do sleep 0.05; done");
        let pid = svc.child.as_ref().unwrap().id() as libc::pid_t;
        std::thread::sleep(Duration::from_millis(200));
        // SAFETY: kill(2) of our own live child
        unsafe { libc::kill(pid, libc::SIGSTOP) };
        let mut f = ForcedStop::start(svc, Instant::now(), Duration::from_secs(20)).ok().unwrap();
        let (why, took) = poll_until_gone(&mut f, Duration::from_secs(10));
        assert_eq!(why, trf("kalango-castd exited with code {code}", &[("code", "0".into())]), "a clean exit, not a kill");
        assert!(took < Duration::from_secs(5), "at once, not after the grace: {took:?}");
        assert_eq!(std::fs::read_to_string(dir.join("x.bye")).unwrap(), "bye", "its SIGTERM handler ran");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Closing the window with its service frozen (round 23): `Service::stop` lets the stopped process run again
    /// (SIGCONT with the SIGTERM), so it ends at once by its own SIGTERM (it finishes the file), not by the kill after
    /// the long wait.
    #[test]
    fn stopping_a_frozen_service_lets_it_finish() {
        let dir = scratch("stop-frozen");
        let mut svc = own(&dir, "trap 'echo -n bye > \"$0.bye\"; exit 0' TERM; while :; do sleep 0.05; done");
        let pid = svc.child.as_ref().unwrap().id() as libc::pid_t;
        std::thread::sleep(Duration::from_millis(200));
        // SAFETY: kill(2) of our own live child
        unsafe { libc::kill(pid, libc::SIGSTOP) };
        let t = Instant::now();
        svc.stop();
        assert!(t.elapsed() < Duration::from_secs(5), "at once, not after the kill: {:?}", t.elapsed());
        assert_eq!(std::fs::read_to_string(dir.join("x.bye")).unwrap_or_default(), "bye", "its SIGTERM handler ran");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The kill at the end of the grace reaches only the service being stopped: another one (the new service the app
    /// started meanwhile, round 22's race) is never touched; and one that does not leave on SIGTERM is killed.
    #[test]
    fn the_forced_stop_kills_only_its_own_service() {
        let dir = scratch("forced-race");
        let stubborn = own(&dir, "trap '' TERM; while :; do sleep 0.05; done");
        let mut next = own(&dir, "sleep 30");
        let t = Instant::now();
        let mut f = ForcedStop::start(stubborn, t, Duration::from_millis(300)).ok().unwrap();
        let (why, took) = poll_until_gone(&mut f, Duration::from_secs(10));
        assert_eq!(why, trf("kalango-castd was ended by signal {signal}", &[("signal", libc::SIGKILL.to_string())]));
        assert!(took >= Duration::from_millis(300), "{took:?}");
        // polled again (as the window's tick does) long after: nothing more
        assert_eq!(f.poll(t + Duration::from_secs(60)), None);
        assert_eq!(next.exited(), None, "the other service still runs");
        // a service the app did not start is never stopped
        let theirs = Service { child: None, secret: None, owner: None, daemon: Some((1, 1)) };
        assert!(ForcedStop::start(theirs, t, Duration::ZERO).is_err());
        next.stop();
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The window's decisions: a running service is used only at the first start (never again: round 22's hostile
    /// program); no start again while a stop by force is under way, nor while the window's own service exists, and the
    /// due start is kept for when it may; the forced stop's end starts the restart wait.
    /// A start under way when the window quits (round 38): nothing is started once it quits, and a service started
    /// meanwhile is stopped (SIGTERM: it finishes its file), never kept in the window's slot.
    #[test]
    fn a_start_under_way_when_quitting_keeps_no_service() {
        use std::os::unix::fs::PermissionsExt;
        use std::sync::atomic::{AtomicBool, Ordering};
        let dir = scratch("quit-start");
        let bin = dir.join("castd");
        std::fs::write(&bin, "#!/bin/sh\ntouch \"$0.ran\"\nsleep 30\n").unwrap();
        std::fs::set_permissions(&bin, std::fs::Permissions::from_mode(0o700)).unwrap();
        let (slot, quitting, cred) = (std::sync::Mutex::new(None), AtomicBool::new(true), client::Credential::default());
        let msg = Service::bring_up(&dir.join("cast.sock"), Some(&bin), false, &cred, &slot, &quitting);
        assert!(matches!(msg, Msg::DaemonUnavailable(_)), "{msg:?}");
        std::thread::sleep(Duration::from_millis(200));
        assert!(!dir.join("castd.ran").exists(), "started while quitting");
        assert!(slot.lock().unwrap().is_none());
        // started, then the window quits before it is kept: stopped by its SIGTERM, never kept
        let svc = own(&dir, "trap 'echo -n bye > \"$0.bye\"; exit 0' TERM; while :; do sleep 0.05; done");
        quitting.store(true, Ordering::SeqCst);
        assert!(Service::keep(svc, &slot, &quitting).is_none());
        assert!(slot.lock().unwrap().is_none());
        assert_eq!(std::fs::read_to_string(dir.join("x.bye")).ok().as_deref(), Some("bye"), "stopped by its SIGTERM");
        // (not quitting: kept)
        let svc = own(&dir, "sleep 30");
        quitting.store(false, Ordering::SeqCst);
        assert!(Service::keep(svc, &slot, &quitting).is_some());
        assert!(slot.lock().unwrap().take().is_some_and(|s| s.started_by_app()));
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A test's stand-in service never outlives the test (round 39: one was left running for hours after its test process
    /// was killed from outside): the thread that made it ends, and it is gone.
    #[test]
    fn a_tests_stand_in_service_dies_with_its_test() {
        let dir = scratch("orphan");
        let pid = std::thread::spawn({
            let dir = dir.clone();
            move || {
                let svc = own(&dir, "trap '' TERM; while :; do sleep 0.05; done");
                let pid = svc.child.as_ref().unwrap().id() as libc::pid_t;
                // (as if its test were killed: nothing of it is dropped)
                std::mem::forget(svc);
                pid
            }
        })
        .join()
        .unwrap();
        let end = Instant::now() + Duration::from_secs(5);
        let mut status = 0;
        // SAFETY: waitpid on our own child's pid, with a pointer to a local int.
        while unsafe { libc::waitpid(pid, &mut status, libc::WNOHANG) } == 0 {
            assert!(Instant::now() < end, "the stand-in outlived its test");
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(libc::WIFSIGNALED(status) && libc::WTERMSIG(status) == libc::SIGKILL, "{status}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A window that quits starts no service, whatever is due (round 38: it started a second one 5.5 s after SIGTERM,
    /// the first still finishing its file).
    #[test]
    fn a_quitting_window_starts_no_service() {
        let mut l = Lifecycle::default();
        assert!(l.starting());
        let t = Instant::now();
        l.restarts.gone(t);
        assert!(l.may_start());
        l.quit();
        assert!(!l.may_start());
        assert!(!l.restart_due(t + Restarts::MOST * 2, false), "due, its own gone: still none while quitting");
        // (the same, not quitting: started again)
        let mut other = Lifecycle::default();
        other.restarts.gone(t);
        assert!(other.restart_due(t + Restarts::MOST * 2, false));
    }

    #[test]
    fn the_windows_service_decisions() {
        let dir = scratch("lifecycle");
        let mut l = Lifecycle::default();
        assert!(l.starting(), "the first start may use a running service");
        assert!(!l.starting() && !l.starting(), "never again");
        let t = Instant::now();
        l.restarts.gone(t);
        assert!(!l.restart_due(t + Restarts::MOST, true), "the window's own still exists");
        let stubborn = own(&dir, "trap '' TERM; while :; do sleep 0.05; done");
        assert!(l.force_stop(stubborn, t, Duration::from_millis(200)).is_ok());
        assert!(l.forcing());
        let second = own(&dir, "sleep 30");
        let second = l.force_stop(second, t, Duration::ZERO).expect_err("one at a time");
        assert!(!l.restart_due(t + Restarts::MOST, false), "never during a stop by force");
        let end = Instant::now() + Duration::from_secs(10);
        let why = loop {
            if let Some(w) = l.poll_forced(Instant::now()) {
                break w;
            }
            assert!(Instant::now() < end);
            std::thread::sleep(Duration::from_millis(10));
        };
        assert!(why.contains(&libc::SIGKILL.to_string()), "{why}");
        assert!(!l.forcing());
        let now = Instant::now();
        assert!(!l.restart_due(now, false), "the restart wait starts at its end");
        assert!(l.restart_due(now + Restarts::MOST, false));
        drop(second);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_daemon_that_never_says_ready_gets_no_secret_and_the_app_times_out() {
        let dir = scratch("never-ready");
        let start = Instant::now();
        let (mut child, secret) = spawn_with_secret(&mut stand_in(&dir, false), Duration::from_millis(300)).unwrap();
        assert!(secret.is_none(), "no secret is created for a daemon that is not ready");
        assert!(start.elapsed() < Duration::from_secs(3), "the wait is bounded");
        // the stand-in reads later: it finds nothing (our end is closed), so it never sees a secret
        wait_for(&dir.join("seen.end"));
        assert_eq!(std::fs::read_to_string(dir.join("seen")).unwrap_or_default().trim(), "");
        let _ = (child.kill(), child.wait());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_service_without_a_secret_is_a_service_without_a_handler() {
        // the app would register without a secret, and the daemon refuses it: consent stays on the terminal
        let dir = scratch("no-secret");
        let sock = dir.join("kalango").join("cast.sock");
        let listener = rpc::bind(&sock).unwrap();
        let d = Arc::new(Daemon::default());
        std::thread::spawn(move || d.serve(listener));
        let s = Service::ensure_running(&sock, None).unwrap();
        assert!(s.secret().is_none());
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The real program, started as a child and stopped when the service is dropped. Needs a built `kalango-castd`:
    /// `KALANGO_CASTD=target/debug/kalango-castd cargo test -p kalango-cast-app -- --ignored`.
    #[test]
    #[ignore = "needs KALANGO_CASTD (a built kalango-castd)"]
    fn the_real_daemon_is_started_as_a_child_and_stopped_with_the_app() {
        let bin = find_binary().expect("set KALANGO_CASTD");
        let dir = scratch("real");
        let sock = dir.join("kalango").join("cast.sock");
        let mut s = Service::ensure_running(&sock, Some(&bin)).unwrap();
        assert!(s.started_by_app());
        assert!(is_running(&sock));
        // the real daemon: the secret is in neither its arguments nor its environment
        let secret = s.secret().unwrap().to_string();
        let pid = s.child.as_ref().unwrap().id();
        let cmdline = std::fs::read(format!("/proc/{pid}/cmdline")).unwrap();
        assert!(!cmdline.windows(secret.len()).any(|w| w == secret.as_bytes()));
        // (it set PR_SET_DUMPABLE=0, so its environ is not even readable by the same user)
        assert!(std::fs::read(format!("/proc/{pid}/environ")).is_err(), "environ is closed to other processes");
        s.stop();
        assert!(!is_running(&sock), "stopped with the app");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A run of exactly 32 hex digits in `text` (an approval code).
    fn code_in(text: &str) -> Option<String> {
        text.split(|c: char| !c.is_ascii_hexdigit()).find(|w| w.len() == 32).map(str::to_string)
    }

    /// The race a blind critic found, with the real daemon and the app's own start-up code (`spawn_events` first, then
    /// `bring_up`, as the window does): another program asks to record the moment the daemon answers, before the app has
    /// registered, while a third reads the daemon's log (`castd.log`, which any program of the person can read) as fast as
    /// it can. No code ever reaches the log, the app registers at its first attempt, and the request reaches the app's
    /// dialog (another program's). The request is denied, so nothing ever reaches the compositor. Needs a built
    /// `kalango-castd`: `KALANGO_CASTD=target/debug/kalango-castd cargo test -p kalango-cast-app -- --ignored`.
    #[test]
    #[ignore = "needs KALANGO_CASTD (a built kalango-castd)"]
    fn a_request_racing_the_apps_start_reaches_its_dialog_and_no_code_reaches_the_log() {
        use std::sync::atomic::{AtomicBool, Ordering};
        let bin = find_binary().expect("set KALANGO_CASTD");
        let dir = scratch("race");
        let sock = dir.join("kalango").join("cast.sock");
        let log = log_path(&sock);
        let stop = Arc::new(AtomicBool::new(false));
        // the reader of the log
        let reader = {
            let (log, stop) = (log.clone(), stop.clone());
            std::thread::spawn(move || {
                let mut reads = 0u64;
                while !stop.load(Ordering::Acquire) {
                    if let Some(code) = std::fs::read_to_string(&log).ok().as_deref().and_then(code_in) {
                        return (Some(code), reads);
                    }
                    reads += 1;
                }
                (None, reads)
            })
        };
        // the program that asks the moment the socket answers: another process (the service tells the window's own
        // requests by the connection's process, and this one must be another program's)
        let asker = {
            let script = r#"
import json, socket, sys, time
sock, path = sys.argv[1], sys.argv[2]
end = time.monotonic() + 10
while True:
    try:
        s = socket.socket(socket.AF_UNIX)
        s.connect(sock)
        break
    except OSError:
        if time.monotonic() > end:
            print(json.dumps({"never": True}), flush=True)
            sys.exit(1)
        time.sleep(0.001)
params = {"source": {"kind": "monitor", "connector": "DP-1"}, "path": path, "desktop_audio": False, "mic": False}
s.sendall((json.dumps({"jsonrpc": "2.0", "id": 1, "method": "record.start", "params": params}) + "\n").encode())
asked = time.monotonic()
line = s.makefile().readline()
print(json.dumps({"reply": json.loads(line), "waited": time.monotonic() - asked}), flush=True)
"#;
            let child = crate::dies_with_test("/usr/bin/python3")
                .arg("-I")
                .arg("-c")
                .arg(script)
                .arg(&sock)
                .arg(dir.join("asked.mp4"))
                .stdout(std::process::Stdio::piped())
                .spawn()
                .expect("python3");
            std::thread::spawn(move || {
                let out = child.wait_with_output().unwrap();
                let v: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap_or_else(|e| panic!("{e}: {:?}", out.stdout));
                assert!(v.get("never").is_none(), "the daemon never answered");
                (v["reply"].clone(), Duration::from_secs_f64(v["waited"].as_f64().unwrap_or(0.0)))
            })
        };
        // the app: the event connection first (it waits), then the service
        let (tx, rx) = async_channel::unbounded();
        let cred = client::Credential::default();
        let link = client::spawn_events(sock.clone(), tx, cred.clone());
        let slot = std::sync::Mutex::new(None);
        let t0 = Instant::now();
        let ready = Service::bring_up(&sock, Some(&bin), true, &cred, &slot, &std::sync::atomic::AtomicBool::new(false));
        let up = t0.elapsed();
        assert!(matches!(ready, Msg::DaemonReady), "{ready:?}");
        assert!(slot.lock().unwrap().as_ref().is_some_and(Service::started_by_app));
        let mut model = crate::model::Model::default();
        model.update(ready);
        let end = Instant::now() + Duration::from_secs(10);
        let mut registered = None;
        while model.consent_dialog().is_none() {
            match rx.try_recv() {
                Ok(Msg::HandlerUnavailable(why)) => panic!("a registration was refused or lost: {why}"),
                Ok(Msg::HandlerRegistered) => registered = Some(t0.elapsed()),
                Ok(m) => {
                    model.update(m);
                }
                Err(_) => std::thread::sleep(Duration::from_millis(5)),
            }
            assert!(Instant::now() < end, "the request never reached the app");
        }
        let (reply, waited) = asker.join().unwrap();
        assert_eq!(reply["error"]["code"], -32001, "held for the person: {reply}");
        let (request, own) = model.consent_dialog().map(|(r, own)| (r.clone(), own)).unwrap();
        assert!(!own, "shown as another program's request");
        assert_eq!(reply["error"]["data"]["request_id"].as_str(), Some(request.request_id.as_str()));
        // the code the app holds is the one a program would need: it never reached the log
        stop.store(true, Ordering::Release);
        let (leaked, reads) = reader.join().unwrap();
        assert_eq!(leaked, None, "a code reached the log");
        let text = std::fs::read_to_string(&log).unwrap_or_default();
        assert!(!text.contains(&request.token), "{text}");
        assert!(code_in(&text).is_none(), "{text}");
        // a program holding the code still cannot decide: only the app's connection
        let other = client::call(&sock, "consent.approve", json!({"token": request.token}), Duration::from_secs(5));
        assert!(matches!(other, Err(client::CallError::Rpc { code: -32003, .. })), "{other:?}");
        link.deny(&request.token).unwrap();
        eprintln!("daemon up after {up:?}; registered at {registered:?}; the asker waited {waited:?}; the log was read {reads} times");
        slot.lock().unwrap().take().unwrap().stop();
        let _ = std::fs::remove_dir_all(&dir);
    }
}
