//! The consent flow end to end with the real programs: `kalango-castd` (as the app starts it, with a secret handed over
//! on descriptor 3 and its terminal sent to a log file, or as a person starts it on a terminal) and `kalango-cast`.
//! Every daemon here talks to a D-Bus address nobody owns, so no request can ever reach a compositor, and reads its
//! settings from a folder of the test's own.

use std::io::{BufRead, BufReader, Read, Write};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use serde_json::{json, Value};

/// This test binary's folder (one per run), removed when the binary ends, pass or fail (round 35: the tests left their
/// files in target/tmp).
static TEST_ROOT: std::sync::OnceLock<std::path::PathBuf> = std::sync::OnceLock::new();

fn test_root() -> &'static std::path::Path {
    TEST_ROOT.get_or_init(|| {
        extern "C" fn clean() {
            if let Some(d) = TEST_ROOT.get() {
                let _ = std::fs::remove_dir_all(d);
            }
        }
        let d = std::path::Path::new(env!("CARGO_TARGET_TMPDIR")).join(format!("{}-{}", env!("CARGO_CRATE_NAME"), std::process::id()));
        let _ = std::fs::create_dir_all(&d);
        // SAFETY: registers a plain function with no arguments, run once at the process's end
        unsafe { libc::atexit(clean) };
        d
    })
}

const CASTD: &str = env!("CARGO_BIN_EXE_kalango-castd");

/// One of our programs, stopped when the test is over whatever happens in it, a failing assertion included: never an
/// orphan daemon left running (round 32: one was, after a timing assertion failed under load).
struct Reaped(Child);

impl std::ops::Deref for Reaped {
    type Target = Child;
    fn deref(&self) -> &Child {
        &self.0
    }
}

impl std::ops::DerefMut for Reaped {
    fn deref_mut(&mut self) -> &mut Child {
        &mut self.0
    }
}

impl Drop for Reaped {
    /// Asked to stop (SIGTERM), then killed if it has not after 10 s; always waited for.
    fn drop(&mut self) {
        if !matches!(self.0.try_wait(), Ok(None)) {
            return;
        }
        // SAFETY: kill(2) with our own child's pid and a plain signal number.
        unsafe { libc::kill(self.0.id() as libc::pid_t, libc::SIGTERM) };
        let end = Instant::now() + Duration::from_secs(10);
        while Instant::now() < end {
            if matches!(self.0.try_wait(), Ok(Some(_))) {
                return;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        let _ = (self.0.kill(), self.0.wait());
    }
}

/// Makes `cmd`'s process die with the test that starts it: killed (SIGKILL) when the thread that started it ends, the
/// test's whole process included, killed from outside or not (round 40: this binary killed by a time limit left its
/// daemons running with no app to stop them, and `kalango-cast rpc record.start` waiting for them).
fn ours(cmd: &mut Command) -> &mut Command {
    use std::os::unix::process::CommandExt;
    let parent = std::process::id() as libc::pid_t;
    // SAFETY: runs between fork and exec and only calls async-signal-safe functions (prctl, getppid, _exit).
    unsafe {
        cmd.pre_exec(move || {
            if libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGKILL as libc::c_ulong, 0, 0, 0) != 0 {
                return Err(std::io::Error::last_os_error());
            }
            // the test gone before the line above: no signal will come, so it ends here
            if libc::getppid() != parent {
                libc::_exit(1);
            }
            Ok(())
        })
    }
}

/// A folder of the test's own under cargo's target folder (never the person's home).
fn scratch(name: &str) -> PathBuf {
    // (short: the socket's path in it has to fit a Unix socket's 108 bytes)
    let dir = test_root().join(name);
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(dir.join("config")).unwrap();
    dir
}

/// A daemon on `dir`'s socket, its terminal sent to `dir/castd.log`; with `secret`, handed over on descriptor 3 the
/// way the app does it (the daemon says ready, then the secret is written), and the app's end of the pair, which the
/// daemon's owner keeps open while it lives (the daemon stops when it closes).
fn castd(dir: &Path, secret: Option<&str>) -> (Reaped, Option<UnixStream>) {
    let log = std::fs::File::create(dir.join("castd.log")).unwrap();
    let mut cmd = Command::new(CASTD);
    cmd.arg("--socket")
        .arg(dir.join("kalango").join("cast.sock"))
        .arg("--bus")
        .arg(format!("unix:path={}", dir.join("no-bus").display()))
        .env("XDG_CONFIG_HOME", dir.join("config"))
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(log);
    ours(&mut cmd);
    let Some(secret) = secret else { return (Reaped(cmd.spawn().unwrap()), None) };
    use std::os::fd::AsRawFd;
    use std::os::unix::process::CommandExt;
    let (mut ours, theirs) = UnixStream::pair().unwrap();
    let fd = theirs.as_raw_fd();
    cmd.arg("--secret-fd").arg("3");
    // SAFETY: runs between fork and exec and only calls dup2 (async-signal-safe); the new descriptor 3 has no
    // close-on-exec, and `fd` stays open in the parent until the child is spawned.
    unsafe {
        cmd.pre_exec(move || if libc::dup2(fd, 3) < 0 { Err(std::io::Error::last_os_error()) } else { Ok(()) });
    }
    let mut child = Reaped(cmd.spawn().unwrap());
    drop(theirs);
    ours.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
    let mut ready = [0u8; 1];
    if let Err(e) = ours.read_exact(&mut ready) {
        // how the daemon ended and what it said, never a bare "UnexpectedEof" (round 40: one, once, under load)
        let end = Instant::now() + Duration::from_secs(5);
        let status = loop {
            match child.try_wait() {
                Ok(Some(s)) => break Some(s),
                _ if Instant::now() >= end => break None,
                _ => std::thread::sleep(Duration::from_millis(20)),
            }
        };
        let log = std::fs::read_to_string(dir.join("castd.log")).unwrap_or_default();
        panic!("the daemon never said it was ready ({e}); it ended: {status:?}; its log:\n{log}");
    }
    assert_eq!(ready[0], b'R');
    ours.write_all(secret.as_bytes()).unwrap();
    ours.shutdown(std::net::Shutdown::Write).unwrap();
    (child, Some(ours))
}

fn socket(dir: &Path) -> PathBuf {
    dir.join("kalango").join("cast.sock")
}

/// One request on its own connection.
fn call(dir: &Path, method: &str, params: Value) -> Value {
    let mut s = UnixStream::connect(socket(dir)).unwrap();
    s.set_read_timeout(Some(Duration::from_secs(20))).unwrap();
    writeln!(s, "{}", json!({"jsonrpc": "2.0", "id": 1, "method": method, "params": params})).unwrap();
    let mut line = String::new();
    BufReader::new(s).read_line(&mut line).unwrap();
    serde_json::from_str(&line).unwrap_or_else(|e| panic!("{e}: {line:?}"))
}

fn wait_for_socket(dir: &Path) {
    let end = Instant::now() + Duration::from_secs(10);
    while UnixStream::connect(socket(dir)).is_err() {
        assert!(Instant::now() < end, "the daemon never answered");
        std::thread::sleep(Duration::from_millis(5));
    }
}

/// A run of exactly 32 hex digits (an approval code).
fn code_in(text: &str) -> Option<String> {
    text.split(|c: char| !c.is_ascii_hexdigit()).find(|w| w.len() == 32).map(str::to_string)
}

fn record_params(dir: &Path, name: &str) -> Value {
    json!({"source": {"kind": "monitor", "connector": "DP-1"}, "path": dir.join(name), "desktop_audio": false, "mic": false})
}

/// Stops one of our programs now ([`Reaped`]'s drop).
fn stop(child: Reaped) {
    drop(child);
}

/// The app's handler connection: registers with the secret, then reads what the daemon pushes.
struct Handler {
    out: UnixStream,
    lines: BufReader<UnixStream>,
}

impl Handler {
    fn register(dir: &Path, secret: &str) -> Handler {
        let mut out = UnixStream::connect(socket(dir)).unwrap();
        out.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
        let lines = BufReader::new(out.try_clone().unwrap());
        writeln!(out, "{}", json!({"jsonrpc": "2.0", "id": 1, "method": "consent.handler.register", "params": {"secret": secret}})).unwrap();
        Handler { out, lines }
    }

    fn next(&mut self) -> Value {
        let mut line = String::new();
        self.lines.read_line(&mut line).unwrap();
        serde_json::from_str(&line).unwrap_or_else(|e| panic!("{e}: {line:?}"))
    }

    /// The next consent request pushed (skipping the replies).
    fn request(&mut self) -> Value {
        loop {
            let v = self.next();
            if v["method"] == "event" && v["params"]["type"] == "consent_requested" {
                return v["params"].clone();
            }
        }
    }

    fn send(&mut self, method: &str, params: Value) {
        writeln!(self.out, "{}", json!({"jsonrpc": "2.0", "id": 7, "method": method, "params": params})).unwrap();
    }
}

/// The race a blind critic found: the app starts the daemon, a program asks to record the moment the daemon answers
/// (before the app has registered) and another reads the daemon's log as fast as it can. The daemon holds the request
/// until the app registers (here 400 ms late), hands it to the app only, and never writes a code to its log; with no
/// app at all, a request is refused after the bound, its code still shown nowhere.
#[test]
fn a_daemon_the_app_started_never_writes_a_code_to_its_log() {
    const SECRET: &str = "0123456789abcdef0123456789abcdef0123456789abcdef";
    let dir = scratch("log");
    let stop_reading = Arc::new(AtomicBool::new(false));
    let reader = {
        let (log, stop_reading) = (dir.join("castd.log"), stop_reading.clone());
        std::thread::spawn(move || {
            let mut reads = 0u64;
            while !stop_reading.load(Ordering::Acquire) {
                if let Some(code) = std::fs::read_to_string(&log).ok().as_deref().and_then(code_in) {
                    return (Some(code), reads);
                }
                reads += 1;
            }
            (None, reads)
        })
    };
    let (daemon, _owner) = castd(&dir, Some(SECRET));
    wait_for_socket(&dir);
    let asker = {
        let dir = dir.clone();
        std::thread::spawn(move || {
            let t = Instant::now();
            (call(&dir, "record.start", record_params(&dir, "a.mp4")), t.elapsed())
        })
    };
    // the app is slow to register
    std::thread::sleep(Duration::from_millis(400));
    let mut app = Handler::register(&dir, SECRET);
    let ev = app.request();
    let (reply, waited) = asker.join().unwrap();
    assert_eq!(reply["error"]["code"], -32001, "held for the person: {reply}");
    assert_eq!(reply["error"]["data"]["request_id"], ev["request_id"], "the request the app shows is the one that waited");
    assert!(waited >= Duration::from_millis(300), "it waited for the app: {waited:?}");
    let token = ev["token"].as_str().unwrap().to_string();
    // a program holding the code still cannot decide
    assert_eq!(call(&dir, "consent.approve", json!({"token": token}))["error"]["code"], -32003);
    app.send("consent.deny", json!({"token": token}));
    loop {
        let v = app.next();
        if v["id"] == 7 {
            assert_eq!(v["result"]["denied"], true, "{v}");
            break;
        }
    }
    // the app goes away: a new request waits for it, is refused, and its code is shown nowhere
    drop(app);
    let end = Instant::now() + Duration::from_secs(5);
    while call(&dir, "capabilities", json!({}))["result"]["consent_handler"] == true {
        assert!(Instant::now() < end, "the daemon never saw the app go");
        std::thread::sleep(Duration::from_millis(10));
    }
    // (past the least time between two questions from programs other than the window)
    std::thread::sleep(Duration::from_millis(2100));
    let t = Instant::now();
    let r = call(&dir, "record.start", record_params(&dir, "b.mp4"));
    assert_eq!(r["error"]["code"], -32004, "{r}");
    assert!(t.elapsed() >= Duration::from_secs(4), "it waited for the app: {:?}", t.elapsed());
    stop_reading.store(true, Ordering::Release);
    let (leaked, reads) = reader.join().unwrap();
    assert_eq!(leaked, None, "a code reached the log");
    assert!(reads > 0);
    stop(daemon);
    let text = std::fs::read_to_string(dir.join("castd.log")).unwrap();
    assert!(!text.contains(&token) && code_in(&text).is_none(), "{text}");
    assert!(text.contains("kalango-castd"), "the log is written (the daemon's other lines are there): {text}");
    let _ = std::fs::remove_dir_all(&dir);
}

const CLI: &str = env!("CARGO_BIN_EXE_kalango-cast");

/// Whether `text` holds a run of exactly 16 hex digits (a request's id).
fn has_id(text: &str) -> bool {
    text.split(|c: char| !c.is_ascii_hexdigit()).any(|w| w.len() == 16)
}

/// The arguments of every process that runs one of our programs, as `/proc/<pid>/cmdline` shows them to any process.
fn our_command_lines() -> Vec<(u32, String)> {
    let mut out = Vec::new();
    for e in std::fs::read_dir("/proc").unwrap().flatten() {
        let Some(pid) = e.file_name().to_str().and_then(|n| n.parse::<u32>().ok()) else { continue };
        let Ok(raw) = std::fs::read(e.path().join("cmdline")) else { continue };
        let text = String::from_utf8_lossy(&raw).replace('\0', " ");
        if text.contains(CLI) || text.contains(CASTD) {
            out.push((pid, text));
        }
    }
    out
}

/// The terminal flow: `kalango-cast rpc record.start` is held, waits in its own process and asks again by itself with
/// the request's id, which it keeps in memory: while it waits, no command line of any of our processes (which any
/// process can read) holds the id; the person approves with `kalango-cast approve CODE`, whose message has no id
/// either, and the waiting program goes on (here to the compositor nobody runs, which fails: not a consent error).
#[test]
fn the_terminal_flow_never_puts_the_request_id_on_a_command_line() {
    let dir = scratch("cli");
    let (daemon, _) = castd(&dir, None);
    wait_for_socket(&dir);
    let params = record_params(&dir, "a.mp4").to_string();
    let mut cli = Reaped(
        ours(&mut Command::new(CLI))
            .args(["rpc", "record.start", &params, "--socket"])
            .arg(socket(&dir))
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap(),
    );
    // the person reads the code on the daemon's terminal
    let end = Instant::now() + Duration::from_secs(10);
    let code = loop {
        if let Some(c) = std::fs::read_to_string(dir.join("castd.log")).ok().as_deref().and_then(code_in) {
            break c;
        }
        assert!(Instant::now() < end, "no code on the daemon's terminal");
        std::thread::sleep(Duration::from_millis(20));
    };
    // while the program waits, nobody finds the id on a command line
    let mut scans = 0;
    let until = Instant::now() + Duration::from_millis(1500);
    while Instant::now() < until {
        let lines = our_command_lines();
        assert!(lines.iter().any(|(pid, _)| *pid == cli.id()), "the waiting program is seen");
        for (pid, text) in lines {
            assert!(!text.contains("request_id") && !has_id(&text), "process {pid}: {text}");
        }
        scans += 1;
        std::thread::sleep(Duration::from_millis(50));
    }
    assert!(cli.try_wait().unwrap().is_none(), "it waits for the person");
    // the person approves on the terminal
    let approved = ours(&mut Command::new(CLI)).args(["approve", &code, "--socket"]).arg(socket(&dir)).output().unwrap();
    assert!(approved.status.success(), "{approved:?}");
    let said = String::from_utf8_lossy(&approved.stderr);
    assert!(!has_id(&said) && !said.contains("request_id"), "{said}");
    // the waiting program goes on by itself (it asks again on its own; how soon depends on the machine's load, so only
    // that it does is checked: round 32, 3.46 s under heavy load failed a 3 s bound)
    let t = Instant::now();
    let end = t + Duration::from_secs(20);
    while cli.try_wait().unwrap().is_none() {
        assert!(Instant::now() < end, "the program did not go on after the approval");
        std::thread::sleep(Duration::from_millis(20));
    }
    let went_on = t.elapsed();
    let mut out = String::new();
    cli.stdout.take().unwrap().read_to_string(&mut out).unwrap();
    let mut err = String::new();
    cli.stderr.take().unwrap().read_to_string(&mut err).unwrap();
    let reply: Value = serde_json::from_str(&out).unwrap_or_else(|e| panic!("{e}: {out:?}"));
    assert_ne!(reply["error"]["code"], -32001, "past the person's consent: {reply}");
    assert_eq!(reply["error"]["code"], -32000, "it went on to the compositor, which is not there: {reply}");
    assert!(!has_id(&err) && !has_id(&out), "the id is never printed: {err} {out}");
    eprintln!("{scans} scans of every command line found no id; the program went on {went_on:?} after the approval");
    stop(daemon);
    let _ = std::fs::remove_dir_all(&dir);
}

/// `kalango-cast record` always asks (critic r1: it ran the engine in its own process and recorded the screen, the
/// microphone and the computer's sound without any dialog): it goes through the service, which holds it for the person
/// like any `record.start`; denied, nothing is recorded, no file is made, and the terminal says it was denied. With no
/// service there, it records nothing either and says why.
#[test]
fn the_cli_record_asks_the_person_through_the_service() {
    let dir = scratch("cli-rec");
    let out = dir.join("gravacao.mp4");
    let record = |socket: &Path| {
        Reaped(
            ours(&mut Command::new(CLI))
                .args(["record", "--monitor", "DP-1", "--seconds", "1", "--no-mic", "--no-desktop", "--socket"])
                .arg(socket)
                .arg("--out")
                .arg(&out)
                .stdin(Stdio::null())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .spawn()
                .unwrap(),
        )
    };
    let ended = |cli: &mut Reaped| {
        let end = Instant::now() + Duration::from_secs(20);
        let status = loop {
            if let Some(s) = cli.try_wait().unwrap() {
                break s;
            }
            assert!(Instant::now() < end, "kalango-cast record did not end");
            std::thread::sleep(Duration::from_millis(20));
        };
        let mut err = String::new();
        cli.stderr.take().unwrap().read_to_string(&mut err).unwrap();
        (status, err)
    };
    // no service: nothing is recorded, and why is said
    let mut cli = record(&dir.join("nobody.sock"));
    let (status, err) = ended(&mut cli);
    assert_eq!(status.code(), Some(1), "{err}");
    assert!(err.contains("kalango-castd"), "{err}");
    assert!(!out.exists(), "nothing recorded without the service");
    // the service asks the person (its terminal here), and the person denies
    let (daemon, _) = castd(&dir, None);
    wait_for_socket(&dir);
    let mut cli = record(&socket(&dir));
    let end = Instant::now() + Duration::from_secs(10);
    let code = loop {
        if let Some(c) = std::fs::read_to_string(dir.join("castd.log")).ok().as_deref().and_then(code_in) {
            break c;
        }
        assert!(Instant::now() < end, "the service never asked the person");
        std::thread::sleep(Duration::from_millis(20));
    };
    assert!(cli.try_wait().unwrap().is_none(), "it waits for the person");
    assert_eq!(call(&dir, "consent.deny", json!({"token": code}))["result"]["denied"], true);
    let (status, err) = ended(&mut cli);
    assert_eq!(status.code(), Some(1), "{err}");
    assert!(err.contains(cast_core::tr("Denied: the person did not allow this recording. Nothing was recorded.")), "{err}");
    assert!(!out.exists(), "denied: no file");
    stop(daemon);
    let _ = std::fs::remove_dir_all(&dir);
}

/// The person denies while `kalango-cast rpc record.start` waits (critic r1: the terminal said "it was answered, replaced
/// or has expired"): the command says it was denied, in its own words, and ends with an error; its answer says so too.
#[test]
fn a_denied_request_is_said_denied_on_the_terminal() {
    let dir = scratch("cli-deny");
    let (daemon, _) = castd(&dir, None);
    wait_for_socket(&dir);
    let params = record_params(&dir, "a.mp4").to_string();
    let mut cli = Reaped(
        ours(&mut Command::new(CLI))
            .args(["rpc", "record.start", &params, "--socket"])
            .arg(socket(&dir))
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap(),
    );
    let end = Instant::now() + Duration::from_secs(10);
    let code = loop {
        if let Some(c) = std::fs::read_to_string(dir.join("castd.log")).ok().as_deref().and_then(code_in) {
            break c;
        }
        assert!(Instant::now() < end, "no code on the daemon's terminal");
        std::thread::sleep(Duration::from_millis(20));
    };
    assert_eq!(call(&dir, "consent.deny", json!({"token": code}))["result"]["denied"], true);
    let end = Instant::now() + Duration::from_secs(20);
    let status = loop {
        if let Some(s) = cli.try_wait().unwrap() {
            break s;
        }
        assert!(Instant::now() < end, "the program did not end after the denial");
        std::thread::sleep(Duration::from_millis(20));
    };
    let mut out = String::new();
    cli.stdout.take().unwrap().read_to_string(&mut out).unwrap();
    let mut err = String::new();
    cli.stderr.take().unwrap().read_to_string(&mut err).unwrap();
    let reply: Value = serde_json::from_str(&out).unwrap_or_else(|e| panic!("{e}: {out:?}"));
    assert_eq!(reply["error"]["code"], cast_engine::rpc::DENIED, "{reply}");
    assert_eq!(reply["error"]["data"]["ended"], "denied", "{reply}");
    assert!(err.contains(cast_core::tr("Denied: the person did not allow this recording. Nothing was recorded.")), "{err}");
    assert!(!err.contains(cast_core::tr("This request is no longer waiting: it was answered, replaced or has expired. Ask again")), "{err}");
    assert_eq!(status.code(), Some(1), "a denial is not a success: {err}");
    stop(daemon);
    let _ = std::fs::remove_dir_all(&dir);
}

/// A daemon the app started is owned by it: when the app is gone (here its end of the pair closes, as when it crashes or
/// is killed), the daemon stops by itself within a bounded time, takes its socket with it, refuses nothing silently on
/// the way, and the next app starts its own daemon on the same path at once.
#[test]
fn a_daemon_whose_app_is_gone_stops_and_the_next_app_starts_its_own() {
    const SECRET: &str = "0123456789abcdef0123456789abcdef0123456789abcdef";
    let dir = scratch("owner");
    let (mut daemon, owner) = castd(&dir, Some(SECRET));
    wait_for_socket(&dir);
    // while the app lives, the daemon stays (its end shut for writing after the secret is not "gone")
    std::thread::sleep(Duration::from_millis(300));
    assert!(daemon.try_wait().unwrap().is_none(), "the app is there: the daemon stays");
    assert_eq!(call(&dir, "record.status", json!({}))["result"]["recording"], false);
    // the app is gone
    let t = Instant::now();
    drop(owner);
    let end = t + Duration::from_secs(10);
    let status = loop {
        if let Some(s) = daemon.try_wait().unwrap() {
            break s;
        }
        assert!(Instant::now() < end, "the daemon did not stop after its app was gone");
        std::thread::sleep(Duration::from_millis(5));
    };
    let stopped = t.elapsed();
    assert!(status.success(), "a clean stop: {status:?}");
    assert!(!socket(&dir).exists(), "its socket went with it");
    let log = std::fs::read_to_string(dir.join("castd.log")).unwrap();
    assert!(log.lines().count() >= 3, "{log}");
    // the next app starts its own daemon on the same path, which works as usual
    let (next, next_owner) = castd(&dir, Some(SECRET));
    wait_for_socket(&dir);
    let mut app = Handler::register(&dir, SECRET);
    let asker = {
        let dir = dir.clone();
        std::thread::spawn(move || call(&dir, "record.start", record_params(&dir, "after.mp4")))
    };
    let ev = app.request();
    assert_eq!(asker.join().unwrap()["error"]["data"]["request_id"], ev["request_id"], "the new daemon asks its app");
    // (within the 10 s bound above; how soon depends on the machine's load)
    eprintln!("the daemon stopped {stopped:?} after its app was gone");
    drop(app);
    drop(next_owner);
    stop(next);
    let _ = std::fs::remove_dir_all(&dir);
}

/// (A helper process for the test below, run by it with `KALANGO_CAST_HOLD` set to a socket: it takes as many places as
/// it can, up to 8, and keeps them; on its own it does nothing.)
#[test]
fn hold_places_helper() {
    let Some(sock) = std::env::var_os("KALANGO_CAST_HOLD") else { return };
    let mut held = Vec::new();
    let mut told = 0;
    for _ in 0..8 {
        let Ok(s) = UnixStream::connect(&sock) else { break };
        s.set_read_timeout(Some(Duration::from_millis(300))).unwrap();
        let mut b = [0u8; 256];
        match (&s).read(&mut b) {
            Ok(n) if n > 0 => told += 1,
            _ => held.push(s),
        }
    }
    println!("HELD {} TOLD {told}", held.len());
    std::thread::sleep(Duration::from_secs(20));
}

/// Places are kept for the window: a program and its fork (two processes) that take every place they can still leave the
/// window (the app that started the daemon, here this test) room to ask and to register.
#[test]
fn a_program_and_its_fork_cannot_take_the_windows_places() {
    const SECRET: &str = "0123456789abcdef0123456789abcdef0123456789abcdef";
    let dir = scratch("places");
    let (daemon, _owner) = castd(&dir, Some(SECRET));
    wait_for_socket(&dir);
    let me = std::env::current_exe().unwrap();
    let hold = || {
        Reaped(
            ours(&mut Command::new(&me))
                .args(["--exact", "hold_places_helper", "--nocapture", "--test-threads", "1"])
                .env("KALANGO_CAST_HOLD", socket(&dir))
                .stdout(Stdio::piped())
                .stderr(Stdio::null())
                .spawn()
                .unwrap(),
        )
    };
    let mut held = 0;
    let mut told = 0;
    let mut helpers = Vec::new();
    for _ in 0..2 {
        let mut h = hold();
        let mut out = BufReader::new(h.stdout.take().unwrap());
        let mut line = String::new();
        // (libtest writes "test hold_places_helper ... " before it on the same line)
        while !line.contains("HELD ") {
            line.clear();
            assert!(out.read_line(&mut line).unwrap() > 0, "the helper said nothing");
        }
        let said = &line[line.find("HELD ").unwrap()..];
        let n: Vec<usize> = said.split_whitespace().filter_map(|w| w.parse().ok()).collect();
        held += n[0];
        told += n[1];
        helpers.push(h);
    }
    assert_eq!(held, 16 - 4, "the two together stop short of the window's places");
    assert_eq!(told, 4);
    // the window still asks and registers
    assert_eq!(call(&dir, "record.status", json!({}))["result"]["recording"], false);
    let mut app = Handler::register(&dir, SECRET);
    assert_eq!(app.next()["result"]["registered"], true);
    for mut h in helpers {
        let _ = (h.kill(), h.wait());
    }
    stop(daemon);
    let _ = std::fs::remove_dir_all(&dir);
}

/// The person's own `kalango-cast rpc record.start` is not turned away by another program that just asked: each program
/// has its own turn, and while the other's question is being read (10 s) it asks again by itself, gets its own question
/// to the person, and goes on once the person allows it.
#[test]
fn the_terminal_asks_again_while_another_programs_question_is_read() {
    let dir = scratch("cli-busy");
    let (daemon, _) = castd(&dir, None);
    wait_for_socket(&dir);
    // (from before the other's question is there: however long this machine takes to say so, it is read 10 s from then)
    let t = Instant::now();
    // how long something that must come is waited for (only so that the test ends: a busy machine is slow)
    const COMES: Duration = Duration::from_secs(120);
    // another program asks first
    let other = call(&dir, "record.start", record_params(&dir, "other.mp4"));
    assert_eq!(other["error"]["code"], -32001, "{other}");
    let params = record_params(&dir, "mine.mp4").to_string();
    let mut cli = Reaped(
        ours(&mut Command::new(CLI))
            .args(["rpc", "record.start", &params, "--socket"])
            .arg(socket(&dir))
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .unwrap(),
    );
    // its own question comes after the other's was there 10 s (the code on the daemon's terminal changes)
    let end = Instant::now() + COMES;
    let first = loop {
        if let Some(c) = std::fs::read_to_string(dir.join("castd.log")).ok().as_deref().and_then(code_in) {
            break c;
        }
        assert!(Instant::now() < end, "no code on the daemon's terminal");
        std::thread::sleep(Duration::from_millis(20));
    };
    let end = Instant::now() + COMES;
    let code = loop {
        let log = std::fs::read_to_string(dir.join("castd.log")).unwrap();
        let codes: Vec<_> = log.split(|c: char| !c.is_ascii_hexdigit()).filter(|w| w.len() == 32).collect();
        if codes.len() >= 2 {
            break codes[1].to_string();
        }
        assert!(cli.try_wait().unwrap().is_none(), "the terminal gave up instead of asking again");
        assert!(Instant::now() < end, "the terminal's question never came");
        std::thread::sleep(Duration::from_millis(50));
    };
    assert_ne!(code, first);
    let asked_after = t.elapsed();
    assert!(asked_after >= Duration::from_secs(10), "the other program's question was read first: {asked_after:?}");
    let approved = ours(&mut Command::new(CLI)).args(["approve", &code, "--socket"]).arg(socket(&dir)).output().unwrap();
    assert!(approved.status.success(), "{approved:?}");
    let end = Instant::now() + COMES;
    while cli.try_wait().unwrap().is_none() {
        assert!(Instant::now() < end, "the terminal did not go on");
        std::thread::sleep(Duration::from_millis(20));
    }
    let mut out = String::new();
    cli.stdout.take().unwrap().read_to_string(&mut out).unwrap();
    let reply: Value = serde_json::from_str(&out).unwrap();
    assert_eq!(reply["error"]["code"], -32000, "past consent, to the compositor nobody runs: {reply}");
    eprintln!("the terminal's own question came {asked_after:?} after it started, and it went on after the approval");
    stop(daemon);
    let _ = std::fs::remove_dir_all(&dir);
}

/// The daemon ends cleanly, by its own exit code, with calls still in flight that use the encoders' libraries (round 37:
/// it ended with SIGSEGV when a `capabilities` call was probing the encoders while the process tore those libraries
/// down). Again and again, at different moments of the calls.
#[test]
fn the_end_is_clean_with_capabilities_in_flight() {
    use std::os::unix::process::ExitStatusExt;
    let runs = std::env::var("KALANGO_CAST_END_RUNS").ok().and_then(|n| n.parse().ok()).unwrap_or(8);
    for n in 0..runs {
        let dir = scratch(&format!("end{n}"));
        let (mut daemon, _) = castd(&dir, None);
        wait_for_socket(&dir);
        let stop = Arc::new(AtomicBool::new(false));
        let askers: Vec<_> = (0..3)
            .map(|_| {
                let (sock, stop) = (socket(&dir), stop.clone());
                std::thread::spawn(move || {
                    while !stop.load(Ordering::Acquire) {
                        let Ok(mut s) = UnixStream::connect(&sock) else {
                            std::thread::sleep(Duration::from_millis(5));
                            continue;
                        };
                        let _ = s.set_read_timeout(Some(Duration::from_secs(10)));
                        let _ = writeln!(s, "{}", json!({"jsonrpc": "2.0", "id": 1, "method": "capabilities"}));
                        let _ = BufReader::new(s).read_line(&mut String::new());
                    }
                })
            })
            .collect();
        std::thread::sleep(Duration::from_millis(150 + 70 * (n % 5)));
        // SAFETY: kill(2) with our own child's pid and a plain signal number.
        unsafe { libc::kill(daemon.id() as libc::pid_t, libc::SIGTERM) };
        let end = Instant::now() + Duration::from_secs(60);
        let status = loop {
            if let Some(s) = daemon.try_wait().unwrap() {
                break s;
            }
            assert!(Instant::now() < end, "run {n}: it did not end");
            std::thread::sleep(Duration::from_millis(10));
        };
        stop.store(true, Ordering::Release);
        for a in askers {
            a.join().unwrap();
        }
        let log = std::fs::read_to_string(dir.join("castd.log")).unwrap_or_default();
        assert_eq!((status.code(), status.signal()), (Some(0), None), "run {n}: {log}");
        let _ = std::fs::remove_dir_all(&dir);
    }
}

/// What the daemon says on its terminal is in plain words, never "os error N" (round 37: "…cast.sock: Permission
/// denied (os error 13)"): a socket in a folder it may not write.
#[test]
fn the_terminal_hears_plain_words() {
    use std::os::unix::fs::PermissionsExt;
    let dir = scratch("words");
    let shut = dir.join("shut");
    std::fs::create_dir_all(&shut).unwrap();
    std::fs::set_permissions(&shut, std::fs::Permissions::from_mode(0o500)).unwrap();
    let out = ours(&mut Command::new(CASTD))
        .arg("--socket")
        .arg(shut.join("kalango").join("cast.sock"))
        .arg("--bus")
        .arg(format!("unix:path={}", dir.join("no-bus").display()))
        .env("XDG_CONFIG_HOME", dir.join("config"))
        .stdin(Stdio::null())
        .output()
        .unwrap();
    std::fs::set_permissions(&shut, std::fs::Permissions::from_mode(0o700)).unwrap();
    let said = String::from_utf8_lossy(&out.stderr);
    assert!(!out.status.success(), "{said}");
    assert!(said.contains(&cast_core::text::os_error(libc::EACCES)) && !said.contains("os error"), "{said}");
    let _ = std::fs::remove_dir_all(&dir);
}

/// The daemon's end never runs the process's teardown (where the libraries' destructors run while another thread may
/// still be inside them: round 37's SIGSEGV), every time: a teardown of the test's own, registered in the daemon, would
/// end it with code 77 (round 38: without `_exit` the other test caught the crash only now and then).
#[test]
fn the_end_runs_no_teardown() {
    use std::os::unix::process::ExitStatusExt;
    let dir = scratch("teardown");
    let mut cmd = Command::new(CASTD);
    ours(&mut cmd)
        .arg("--socket")
        .arg(dir.join("kalango").join("cast.sock"))
        .arg("--bus")
        .arg(format!("unix:path={}", dir.join("no-bus").display()))
        .env("XDG_CONFIG_HOME", dir.join("config"))
        .env("KALANGO_CASTD_TEARDOWN_PROBE", "1")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    let mut daemon = Reaped(cmd.spawn().unwrap());
    wait_for_socket(&dir);
    // SAFETY: kill(2) with our own child's pid and a plain signal number.
    unsafe { libc::kill(daemon.id() as libc::pid_t, libc::SIGTERM) };
    let end = Instant::now() + Duration::from_secs(30);
    let status = loop {
        if let Some(s) = daemon.try_wait().unwrap() {
            break s;
        }
        assert!(Instant::now() < end, "it did not end");
        std::thread::sleep(Duration::from_millis(10));
    };
    assert_eq!((status.code(), status.signal()), (Some(0), None), "77: the end ran the teardown");
    let _ = std::fs::remove_dir_all(&dir);
}

/// Two lives of the real daemon, one after the other in the same place (a restart, as the window sees it), and a third:
/// the numbers their ids begin at are never the same (round 39: the only test ran two daemons in one process, where a
/// counter of the process alone told them apart, and a random part made constant passed it), each under 2^53 (exact in
/// any JSON) with the ids' own count below it.
#[test]
fn ids_differ_between_daemon_processes() {
    let dir = scratch("ids");
    let mut from = Vec::new();
    for _ in 0..3 {
        let (daemon, _) = castd(&dir, None);
        wait_for_socket(&dir);
        let caps = call(&dir, "capabilities", json!({}));
        from.push(caps["result"]["ids_from"].as_u64().unwrap_or_else(|| panic!("{caps}")));
        stop(daemon);
    }
    for (i, a) in from.iter().enumerate() {
        assert!(*a < 1 << 53 && *a & 0xf_ffff == 0, "{from:?}");
        assert!(from[i + 1..].iter().all(|b| b != a), "two lives with the same ids: {from:?}");
    }
    let _ = std::fs::remove_dir_all(&dir);
}

/// (A helper process for the test below, run by it with `KALANGO_CAST_ORPHANS` set to a folder: it starts a daemon of
/// its own (none owns it), one an app owns, and a `kalango-cast rpc record.start` that waits for the person, says their
/// pids, and waits to be killed; on its own it does nothing.)
#[test]
fn orphans_helper() {
    const SECRET: &str = "0123456789abcdef0123456789abcdef0123456789abcdef";
    let Some(dir) = std::env::var_os("KALANGO_CAST_ORPHANS").map(PathBuf::from) else { return };
    let owned = dir.join("own");
    for d in [&dir, &owned] {
        std::fs::create_dir_all(d.join("config")).unwrap();
    }
    let (daemon, _) = castd(&dir, None);
    let (app_daemon, owner) = castd(&owned, Some(SECRET));
    wait_for_socket(&dir);
    wait_for_socket(&owned);
    let params = record_params(&dir, "a.mp4").to_string();
    let cli = Reaped(
        ours(&mut Command::new(CLI))
            .args(["rpc", "record.start", &params, "--socket"])
            .arg(socket(&dir))
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap(),
    );
    println!("PIDS {} {} {}", daemon.id(), app_daemon.id(), cli.id());
    std::thread::sleep(Duration::from_secs(60));
    drop((cli, owner, app_daemon, daemon));
}

/// When `pid` started (`/proc/<pid>/stat`, field 22): None once it is gone (or only a zombie waiting to be reaped).
fn started(pid: u32) -> Option<u64> {
    let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    let fields: Vec<&str> = stat[stat.rfind(')')? + 2..].split(' ').collect();
    if fields.first() == Some(&"Z") {
        return None;
    }
    fields.get(19)?.parse().ok()
}

/// A test process killed from outside (by a time limit, say: SIGKILL, nothing of it runs) takes the programs it started
/// with it: its daemons, the one an app owns and the one nobody does, and the terminal's `kalango-cast rpc` waiting for
/// the person (round 40: they stayed, the daemons with nobody to stop them).
#[test]
fn a_test_killed_from_outside_leaves_none_of_its_programs() {
    let dir = scratch("orph");
    let me = std::env::current_exe().unwrap();
    let mut helper = Reaped(
        ours(&mut Command::new(&me))
            .args(["--exact", "orphans_helper", "--nocapture", "--test-threads", "1"])
            .env("KALANGO_CAST_ORPHANS", &dir)
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .unwrap(),
    );
    let mut out = BufReader::new(helper.stdout.take().unwrap());
    let mut line = String::new();
    while !line.contains("PIDS ") {
        line.clear();
        assert!(out.read_line(&mut line).unwrap() > 0, "the helper said nothing");
    }
    let pids: Vec<u32> = line[line.find("PIDS ").unwrap() + 5..].split_whitespace().map(|p| p.parse().unwrap()).collect();
    assert_eq!(pids.len(), 3, "{line}");
    let alive: Vec<(u32, u64)> = pids.iter().map(|&p| (p, started(p).unwrap_or_else(|| panic!("{p} is not running")))).collect();
    // killed from outside: nothing of the test runs any more
    // SAFETY: kill(2) with our own child's pid and a plain signal number.
    unsafe { libc::kill(helper.id() as libc::pid_t, libc::SIGKILL) };
    let _ = helper.wait();
    let t = Instant::now();
    for (pid, start) in alive {
        while started(pid) == Some(start) {
            assert!(t.elapsed() < Duration::from_secs(10), "process {pid} outlived the test that started it");
            std::thread::sleep(Duration::from_millis(10));
        }
    }
    eprintln!("its 3 programs were gone {:?} after the test was killed", t.elapsed());
    let _ = std::fs::remove_dir_all(&dir);
}
