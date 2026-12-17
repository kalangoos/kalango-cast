//! kalango-cast: Kalango Cast from the command line.
//!
//! ```text
//! kalango-cast record [--monitor CONECTOR | --window ID | --area CONECTOR:X,Y,LxA] [--seconds N] [--out ARQUIVO]
//!                     [--encoder nvenc|vaapi|openh264] [--codec h264|hevc] [--fps N] [--bitrate KBIT]
//!                     [--no-desktop] [--no-mic] [--desktop-sink NOME] [--mic-source NOME] [--no-cursor]
//!                     [--socket CAMINHO] [--overwrite] [--json]
//! kalango-cast sources [--bus ENDEREÇO]
//! kalango-cast caps
//! kalango-cast inspect ARQUIVO
//! kalango-cast recover ARQUIVO
//! kalango-cast openh264 download
//! kalango-cast rpc MÉTODO [JSON] [--socket CAMINHO]
//! kalango-cast approve CÓDIGO [--socket CAMINHO]
//! kalango-cast help [COMANDO]          (ou --help, ou COMANDO --help)
//! ```
//! The same, in the person's language, is what `--help` shows ([`help`], [`help_of`]); a wrong line says what is wrong
//! and ends with code 2, a failure with code 1.
//! `record` asks kalango-castd (the service the app starts, or one started by hand) to record, and so asks the person,
//! like any other program: nothing is captured in this process, and nothing without the person's yes (the app's dialog,
//! or `kalango-cast approve` on the service's terminal). It waits for that answer, then for the time asked; Ctrl+C stops
//! early, and withdraws a request the person has not answered yet. `rpc` talks to kalango-castd; `rpc record.start`
//! held for the person's approval waits for it in this process and asks again by itself (the request's id never has to
//! be typed).

use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::{mpsc, Arc};
use std::time::{Duration, Instant};

use cast_core::{tr, trf, EncoderKind, Source, VideoCodec};
use cast_engine::recorder::AudioChoice;
use cast_engine::rpc::{BUSY, CONSENT_REQUIRED, TOO_MANY};
use cast_mux::inspect::Inspection;
use serde_json::{json, Value};

/// Writes a line on stderr and ignores a failure: a terminal that closed under us (EIO) or a closed pipe is not a panic.
macro_rules! say {
    ($($arg:tt)*) => {{
        // (the system's errors in plain words: never "os error N")
        let _ = writeln!(std::io::stderr(), "{}", cast_core::text::humane(&format!($($arg)*)));
    }};
}

/// The same on stdout (`kalango-cast sources | head -1` is not a panic either).
macro_rules! put {
    ($($arg:tt)*) => {{
        let _ = writeln!(std::io::stdout(), $($arg)*);
    }};
}

/// What `record` asks of the recording service (kalango-castd): every capture goes through it, and so through the
/// person's consent. The tests stand in for it; nothing else does.
trait Service: Send + Sync + 'static {
    /// One call: the service's whole answer (its `result` or its `error`), or why the service could not be reached.
    fn call(&self, method: &str, params: Value) -> Result<Value, String>;
    /// What a finished file holds (read here: the person's own file).
    fn inspect(&self, path: &Path) -> Option<Inspection>;
}

/// The service on its socket.
struct Socket(PathBuf);

impl Service for Socket {
    fn call(&self, method: &str, params: Value) -> Result<Value, String> {
        cast_engine::rpc::request(&self.0, method, params).map_err(|e| match e.kind() {
            std::io::ErrorKind::NotFound | std::io::ErrorKind::ConnectionRefused => not_running(&self.0),
            _ => format!("{}: {e}", self.0.display()),
        })
    }
    fn inspect(&self, path: &Path) -> Option<Inspection> {
        cast_mux::inspect::inspect_file(path).ok()
    }
}

/// What is said when no service answers on `socket`.
fn not_running(socket: &Path) -> String {
    trf(
        "The recording service (kalango-castd) is not running at {socket}: open Kalango Cast, or start kalango-castd. Every recording goes through it, and it asks you first.",
        &[("socket", socket.display().to_string())],
    )
}

/// The service's socket: the one asked for, or the session's.
fn socket_of(asked: Option<PathBuf>) -> Result<PathBuf, String> {
    asked.or_else(cast_engine::rpc::default_socket).ok_or_else(|| tr("XDG_RUNTIME_DIR is not set: pass --socket").to_string())
}

/// Where `record` speaks: its answer (stdout, `--json`) and its lines for the person (stderr). A line that cannot be
/// written (the terminal closed under a job that got no SIGHUP: EIO; a closed pipe) is dropped, never a panic: the
/// recording goes on and is finished.
struct Console<'a> {
    out: &'a mut dyn Write,
    err: &'a mut dyn Write,
}

impl Console<'_> {
    fn say(&mut self, line: impl std::fmt::Display) {
        let _ = writeln!(self.err, "{}", cast_core::text::humane(&line.to_string()));
    }

    fn answer(&mut self, v: &Value) {
        // (what it says of a failure in plain words: never "os error N")
        let v = match v {
            Value::Object(o) => Value::Object(
                o.iter()
                    .map(|(k, v)| (k.clone(), v.as_str().filter(|_| k == "error").map_or_else(|| v.clone(), |e| cast_core::text::humane(e).into())))
                    .collect(),
            ),
            v => v.clone(),
        };
        let _ = writeln!(self.out, "{v}");
        let _ = self.out.flush();
    }

    /// A failure: said, exit code 1.
    fn failed(&mut self, why: impl std::fmt::Display) -> i32 {
        self.say(format_args!("kalango-cast: {why}"));
        1
    }

    /// A failure said in JSON too (with --json): exit code 1.
    fn failed_json(&mut self, json: bool, why: &str) -> i32 {
        if json {
            self.answer(&json!({"error": why}));
        }
        self.failed(why)
    }

    /// A start that was cancelled (a signal before it was the person's): said so, also in JSON; exit code 1.
    fn cancelled(&mut self, json: bool) -> i32 {
        if json {
            self.answer(&json!({"cancelled": true}));
        }
        self.failed(tr("The start was cancelled"))
    }
}

/// The signals that end a recording: Ctrl+C, SIGTERM and SIGHUP (the terminal closing).
const ENDING: [libc::c_int; 3] = [libc::SIGINT, libc::SIGTERM, libc::SIGHUP];

/// Holds the ending signals for this thread and every thread started after it; they are then waited for. One that
/// whoever started us ignores (nohup's SIGHUP, the SIGINT of a job a script put in the background) is left alone and stays
/// ignored: held, the kernel would keep it pending (a held signal is never dropped) and it would end the recording.
fn hold_signals() -> libc::sigset_t {
    // SAFETY: sigaction only reads the disposition (no new one is given); sigset operations on local sets;
    // pthread_sigmask blocks the set for this thread (and the ones it starts later)
    unsafe {
        let mut set: libc::sigset_t = std::mem::zeroed();
        libc::sigemptyset(&mut set);
        for sig in ENDING {
            let mut now: libc::sigaction = std::mem::zeroed();
            if libc::sigaction(sig, std::ptr::null(), &mut now) == 0 && now.sa_sigaction == libc::SIG_IGN {
                continue;
            }
            libc::sigaddset(&mut set, sig);
        }
        libc::pthread_sigmask(libc::SIG_BLOCK, &set, std::ptr::null_mut());
        set
    }
}

/// Whether one of the signals of `set` (held, not delivered) came already.
fn pending(set: &libc::sigset_t) -> bool {
    // SAFETY: sigpending fills a local set; sigismember reads it and `set`, both initialized.
    unsafe {
        let mut now: libc::sigset_t = std::mem::zeroed();
        libc::sigemptyset(&mut now);
        if libc::sigpending(&mut now) != 0 {
            return false;
        }
        ENDING.iter().any(|&sig| libc::sigismember(set, sig) == 1 && libc::sigismember(&now, sig) == 1)
    }
}

/// Takes one of the held signals of `set`, waiting up to `wait` for it to come.
fn take_signal(set: &libc::sigset_t, wait: Duration) -> Option<libc::c_int> {
    let ts = libc::timespec { tv_sec: wait.as_secs() as libc::time_t, tv_nsec: wait.subsec_nanos() as libc::c_long };
    // SAFETY: waits for a held signal of `set` (initialized) or the timeout; no siginfo is asked for
    let sig = unsafe { libc::sigtimedwait(set, std::ptr::null_mut(), &ts) };
    (sig > 0).then_some(sig)
}

/// How a wait on another thread's work ended.
enum Waited<T> {
    Done(T),
    /// One of the held signals came first.
    Interrupted,
    /// The thread ended without an answer (a panic).
    Gone,
}

/// Waits for another thread's work while watching the held signals: one of them ends the wait at once, even when the
/// service never answers.
fn wait_watching<T>(rx: &mpsc::Receiver<T>, set: &libc::sigset_t) -> Waited<T> {
    loop {
        match rx.recv_timeout(Duration::from_millis(20)) {
            Ok(v) => return Waited::Done(v),
            Err(mpsc::RecvTimeoutError::Disconnected) => return Waited::Gone,
            Err(mpsc::RecvTimeoutError::Timeout) => {}
        }
        if take_signal(set, Duration::ZERO).is_some() {
            return Waited::Interrupted;
        }
    }
}

/// A call to the service on a thread of its own (it holds the signals too: started after them).
fn call_apart<S: Service>(svc: &Arc<S>, method: &'static str, params: Value) -> mpsc::Receiver<Result<Value, String>> {
    let (tx, rx) = mpsc::channel();
    let svc = svc.clone();
    std::thread::spawn(move || {
        let _ = tx.send(svc.call(method, params));
    });
    rx
}

/// One call to the service, the held signals watched meanwhile (a service that does not answer never keeps a Ctrl+C
/// waiting).
fn ask<S: Service>(svc: &Arc<S>, set: &libc::sigset_t, method: &'static str, params: Value) -> Waited<Result<Value, String>> {
    wait_watching(&call_apart(svc, method, params), set)
}

/// The longest recording `--seconds` asks for (7 days): a larger number (or not a number: inf, NaN) is refused before
/// anything starts, never a panic in the middle of a recording.
const MAX_SECONDS: f64 = 7.0 * 24.0 * 3600.0;

/// Whether `--seconds` is a duration the recording can take.
fn seconds_ok(s: f64) -> bool {
    s.is_finite() && s > 0.0 && s <= MAX_SECONDS
}

/// How often the recording's wait looks at the signals.
const TICK: Duration = Duration::from_millis(100);

/// How often the service is asked how the recording goes: a failure (a full disk), or a stop from the app, is said
/// within this, not at the end.
const STATUS_EVERY: Duration = Duration::from_secs(1);

/// How long a start the person had already allowed is given to answer after a signal (the service holds a request it
/// asks the person about and answers at once: a start that takes longer is the recording's own, under way).
const START_GRACE: Duration = Duration::from_secs(2);

/// `record`'s command line.
struct RecordArgs {
    source: Option<Source>,
    seconds: f64,
    out: Option<PathBuf>,
    encoder: Option<EncoderKind>,
    codec: VideoCodec,
    fps: u32,
    bitrate: u32,
    desktop: AudioChoice,
    mic: AudioChoice,
    socket: Option<PathBuf>,
    json: bool,
    cursor: bool,
    overwrite: bool,
}

impl RecordArgs {
    /// What is wrong with the command line, in words.
    fn parse(args: &[String]) -> Result<RecordArgs, String> {
        let mut a = RecordArgs {
            source: None,
            seconds: 10.0,
            out: None,
            encoder: None,
            codec: VideoCodec::H264,
            fps: 60,
            bitrate: 0,
            desktop: AudioChoice::Default,
            mic: AudioChoice::Default,
            socket: None,
            json: false,
            cursor: true,
            overwrite: false,
        };
        let mut it = args.iter();
        while let Some(arg) = it.next() {
            let opt = arg.as_str();
            let mut val = || it.next().cloned().ok_or_else(|| trf("{opt} needs a value", &[("opt", shown(opt))]));
            // a value that is not what the option takes: said with what it takes
            let whole = |v: &str| trf("{opt} takes a whole number, not '{value}'", &[("opt", opt.to_string()), ("value", shown(v))]);
            match opt {
                "--monitor" => a.source = Some(Source::Monitor { connector: val()? }),
                "--window" => {
                    let v = val()?;
                    a.source = Some(Source::Window { id: v.parse().map_err(|_| whole(&v))? })
                }
                "--area" => {
                    let v = val()?;
                    a.source = Some(parse_area(&v).ok_or_else(|| {
                        trf("--area takes CONNECTOR:X,Y,WxH (for example DP-1:0,0,1280x720), not '{value}'", &[("value", shown(&v))])
                    })?)
                }
                // any number here; its range is checked after (said in words, before anything starts)
                "--seconds" => {
                    let v = val()?;
                    a.seconds =
                        v.parse().map_err(|_| trf("{opt} takes a number, not '{value}'", &[("opt", opt.to_string()), ("value", shown(&v))]))?
                }
                "--out" => a.out = Some(PathBuf::from(val()?)),
                "--encoder" => {
                    let v = val()?;
                    a.encoder = Some(
                        EncoderKind::parse(&v)
                            .ok_or_else(|| trf("--encoder takes nvenc, vaapi or openh264, not '{value}'", &[("value", shown(&v))]))?,
                    )
                }
                "--codec" => {
                    let v = val()?;
                    a.codec = match v.as_str() {
                        "h264" => VideoCodec::H264,
                        "hevc" | "h265" => VideoCodec::Hevc,
                        _ => return Err(trf("--codec takes h264 or hevc, not '{value}'", &[("value", shown(&v))])),
                    }
                }
                "--fps" => {
                    let v = val()?;
                    a.fps = v.parse().map_err(|_| whole(&v))?
                }
                "--bitrate" => {
                    let v = val()?;
                    a.bitrate = v.parse().map_err(|_| whole(&v))?
                }
                "--no-desktop" => a.desktop = AudioChoice::Off,
                "--no-mic" => a.mic = AudioChoice::Off,
                "--desktop-sink" => a.desktop = AudioChoice::Named(val()?),
                "--mic-source" => a.mic = AudioChoice::Named(val()?),
                "--no-cursor" => a.cursor = false,
                "--overwrite" => a.overwrite = true,
                "--socket" => a.socket = Some(PathBuf::from(val()?)),
                "--json" => a.json = true,
                o if o.starts_with('-') => return Err(trf("unknown option for {cmd}: {opt}", &[("cmd", "record".into()), ("opt", shown(o))])),
                o => return Err(trf("record takes no '{value}' (the file goes after --out)", &[("value", shown(o))])),
            }
        }
        Ok(a)
    }

    /// What `record.start` is asked: the same recording, each choice said (what the person approves is what runs).
    fn start_params(&self, source: &Source, path: &Path) -> Value {
        let sound = |c: &AudioChoice| match c {
            AudioChoice::Default => json!(true),
            AudioChoice::Off => json!(false),
            AudioChoice::Named(n) => json!(n),
        };
        json!({
            "source": source,
            "path": path,
            "overwrite": self.overwrite,
            "encoder": self.encoder.map(|e| e.name()),
            "codec": self.codec,
            "fps": self.fps,
            "bitrate_kbps": self.bitrate,
            "cursor": self.cursor,
            "desktop_audio": sound(&self.desktop),
            "mic": sound(&self.mic),
        })
    }
}

/// `kalango-cast recover FILE`: finishes a recording that was cut short (a crash, a full disk), wherever it is: its torn
/// tail is kept in `.recuperação` beside it, nothing is re-encoded. Refuses anything else (a finished recording, another
/// program's file, one still being recorded).
fn recover_file(path: &Path) -> Result<String, String> {
    let path = if path.is_absolute() { path.to_path_buf() } else { std::env::current_dir().unwrap_or_default().join(path) };
    let keep = path.parent().unwrap_or(Path::new("/")).join(".recuperação");
    // the markers a write left behind when its process ended (a stuck disk): adopted, as the app's scan does
    cast_core::markers::adopt_leftovers_in(path.parent().unwrap_or(Path::new("/")));
    // names as shown: escaped (a newline in a name never splits what is said)
    let shown = |p: &Path| cast_core::text::escape_unsafe(&p.display().to_string());
    // a recording in which nothing was recorded (provably only its header, or an empty `.mp4`: stopped before its first
    // piece) is no file to finish: it is set aside in `.recuperação` (never deleted), and what and where is said
    if let Ok(Some(moved)) = cast_mux::recover::set_aside_if_nothing(&path, &keep, true) {
        return Ok(trf(
            "Nothing was recorded in {path} (it stopped before its first piece): moved to {kept}",
            &[("path", shown(&path)), ("kept", shown(&moved))],
        ));
    }
    let r = cast_mux::recover::finish_interrupted(&path, &keep).map_err(|e| format!("{}: {e}", shown(&path)))?;
    let mut said = trf("Finished: {path} · {dur} s playable", &[("path", shown(&path)), ("dur", format!("{:.2}", r.duration_s))]);
    if r.sound_only {
        said.push_str(tr(" · sound only: no picture reached the disk"));
    }
    if let Some(k) = &r.kept {
        said.push_str(&if r.cut_bytes == 1 {
            trf(" · its torn end (1 byte) kept in {kept}", &[("kept", shown(k))])
        } else {
            trf(" · its torn end ({bytes} bytes) kept in {kept}", &[("bytes", r.cut_bytes.to_string()), ("kept", shown(k))])
        });
    }
    Ok(said)
}

/// Something typed, fit to show on a terminal (a control character never does anything there).
fn shown(s: &str) -> String {
    cast_core::text::escape_unsafe(s)
}

/// A simple command's line: its operands, and the options it takes (each with a value).
#[derive(Debug, Default, PartialEq)]
struct Args {
    operands: Vec<String>,
    values: Vec<(&'static str, String)>,
}

impl Args {
    fn value(&self, opt: &str) -> Option<&str> {
        self.values.iter().rev().find(|(o, _)| *o == opt).map(|(_, v)| v.as_str())
    }
}

/// `cmd`'s line `rest`: operands and the `options` it takes (each with a value), what is wrong said in words. The
/// argument after a `--` is an operand whatever it starts with (the suggested commands put one before a quoted name or
/// code, so one that starts with `-` is never read as an option), and options may still follow it (`approve -- CODE
/// --socket PATH`, as before); otherwise an option is never taken for a file or a code.
fn args_of(cmd: &str, rest: &[String], options: &[&'static str]) -> Result<Args, String> {
    let mut a = Args::default();
    let mut it = rest.iter();
    while let Some(arg) = it.next() {
        if arg == "--" {
            if let Some(next) = it.next() {
                a.operands.push(next.clone());
            }
        } else if arg.starts_with('-') && arg.len() > 1 {
            let Some(opt) = options.iter().find(|o| **o == arg) else {
                return Err(trf("unknown option for {cmd}: {opt}", &[("cmd", cmd.to_string()), ("opt", shown(arg))]));
            };
            let v = it.next().ok_or_else(|| trf("{opt} needs a value", &[("opt", opt.to_string())]))?;
            a.values.push((opt, v.clone()));
        } else {
            a.operands.push(arg.clone());
        }
    }
    Ok(a)
}

/// The one file (or code) `cmd` takes, and nothing more.
fn one_operand(cmd: &str, a: &Args, missing: String) -> Result<String, String> {
    match a.operands.as_slice() {
        [one] => Ok(one.clone()),
        [] => Err(missing),
        [_, extra, ..] => Err(trf("too many arguments for {cmd}: {extra}", &[("cmd", cmd.to_string()), ("extra", shown(extra))])),
    }
}

/// Whether the command was asked for its help (`--help` or `-h` before any `--`).
fn wants_help(rest: &[String]) -> bool {
    rest.iter().take_while(|a| *a != "--").any(|a| a == "--help" || a == "-h")
}

/// Every command, with what it does.
fn help() -> &'static str {
    tr("usage: kalango-cast COMMAND [OPTIONS]\n\nCommands:\n  record     record the screen, a window or an area (through kalango-castd: the person approves)\n  approve    approve a recording request with the code kalango-castd showed\n  rpc        call a method of kalango-castd and show its answer (JSON)\n  sources    list the screens and windows that can be recorded\n  caps       list the video encoders of this computer\n  inspect    show the tracks and fragments of an MP4 recording\n  recover    finish a recording that was cut short (a crash, a full disk)\n  openh264   download Cisco's OpenH264 encoder\n\nkalango-cast COMMAND --help shows the options of a command.")
}

/// A command's help: what it takes and does (None: no such command).
fn help_of(cmd: &str) -> Option<&'static str> {
    Some(match cmd {
        "record" => tr("usage: kalango-cast record [OPTIONS]\n\nWhat to record (one of them; the first screen when none is given):\n  --monitor CONNECTOR          a whole screen (DP-1, HDMI-A-1…)\n  --window ID                  one window (the compositor's id)\n  --area CONNECTOR:X,Y,WxH     an area of a screen (for example DP-1:0,0,1280x720)\n\nOptions:\n  --seconds N                  how long, in seconds (default 10; at most 7 days)\n  --out FILE                   where (default kalango-cast-PID.mp4 in this folder)\n  --overwrite                  replace FILE if it exists\n  --encoder nvenc|vaapi|openh264\n  --codec h264|hevc            (default h264)\n  --fps N                      frames per second (default 60)\n  --bitrate KBIT               video rate in kbit/s (default: by the size and the frames per second)\n  --no-desktop                 without the computer's sound\n  --no-mic                     without the microphone\n  --desktop-sink NAME          the computer's sound from this output\n  --mic-source NAME            this microphone\n  --no-cursor                  without the mouse pointer\n  --socket PATH                kalango-castd's socket\n  --json                       the result as JSON\n\nCtrl+C stops early (and withdraws a request the person has not answered)."),
        "approve" => tr("usage: kalango-cast approve CODE [--socket PATH]\n\nApproves the recording request whose code kalango-castd showed on its terminal (a CODE that starts with - goes after --)."),
        "rpc" => tr("usage: kalango-cast rpc METHOD [JSON] [--socket PATH]\n\nCalls a method of kalango-castd and shows its answer (record.start, record.status, record.pause, record.resume, record.stop, live.start, live.status… the README lists them all); an error answer ends with code 1. A record.start held for the person's approval waits for it."),
        "sources" => tr("usage: kalango-cast sources [--bus ADDRESS]\n\nLists the screens and windows the compositor offers (JSON). --bus: another D-Bus session bus."),
        "caps" => tr("usage: kalango-cast caps\n\nLists the video encoders of this computer and what they can do (JSON)."),
        "inspect" => tr("usage: kalango-cast inspect FILE\n\nShows the tracks of an MP4 (id, kind, codec, samples, from–to) and its fragments. A file that is not an MP4 is an error."),
        "recover" => tr("usage: kalango-cast recover FILE\n\nFinishes a recording that was cut short (a crash, a full disk) without encoding it again; its torn end is kept in .recuperação beside it."),
        "openh264" => tr("usage: kalango-cast openh264 download\n\nDownloads Cisco's OpenH264 (Cisco licenses the H.264 patents for its binary) and checks it by its SHA-256."),
        _ => return None,
    })
}

/// A wrong command line: what is wrong, and where the help is (exit code 2).
fn wrong(cmd: Option<&str>, why: impl std::fmt::Display) -> ! {
    say!("kalango-cast: {why}");
    match cmd {
        Some(c) => say!("{}", trf("kalango-cast {cmd} --help shows its options.", &[("cmd", c.to_string())])),
        None => say!("{}", tr("kalango-cast --help lists the commands.")),
    }
    std::process::exit(2)
}

fn fail(msg: impl std::fmt::Display) -> ! {
    say!("kalango-cast: {msg}");
    std::process::exit(1)
}

/// What `inspect` shows of `path`: an error for anything that is not an MP4 (a folder, an empty file, another kind of
/// file), never a made-up summary.
fn inspect_lines(path: &Path) -> Result<Vec<String>, String> {
    let name = shown(&path.display().to_string());
    let meta = std::fs::metadata(path).map_err(|e| format!("{name}: {e}"))?;
    if meta.is_dir() {
        return Err(trf("{path} is a folder, not a video file", &[("path", name)]));
    }
    if meta.len() == 0 {
        return Err(trf("{path} is empty", &[("path", name)]));
    }
    let i = cast_mux::inspect::inspect_file(path).map_err(|e| format!("{name}: {e}"))?;
    if i.brand.is_empty() && i.tracks.is_empty() && i.fragments == 0 {
        return Err(trf("{path} is not an MP4 video", &[("path", name)]));
    }
    let mut lines: Vec<String> =
        i.tracks.iter().map(|t| format!("{} {} {} · {} · {:.3}–{:.3} s", t.id, t.handler, t.codec, t.samples, t.start_s(), t.end_s())).collect();
    lines.push(format!("{} {} · mfra {} · tail {}", i.fragments, tr("fragments"), i.has_mfra, i.tail_bytes));
    Ok(lines)
}

/// The socket of `kalango-castd`: `--socket`, or the user's.
fn socket_or_fail(a: &Args) -> PathBuf {
    a.value("--socket")
        .map(PathBuf::from)
        .or_else(cast_engine::rpc::default_socket)
        .unwrap_or_else(|| fail(tr("XDG_RUNTIME_DIR is not set: pass --socket")))
}

fn parse_area(s: &str) -> Option<Source> {
    let (connector, rect) = s.rsplit_once(':')?;
    let (xy, wh) = rect.split_once(',').and_then(|(x, rest)| rest.split_once(',').map(|(y, wh)| ((x, y), wh)))?;
    let (w, h) = wh.split_once('x')?;
    Some(Source::Area { connector: connector.into(), x: xy.0.parse().ok()?, y: xy.1.parse().ok()?, width: w.parse().ok()?, height: h.parse().ok()? })
}

/// How often a held `record.start` is asked again while the person decides.
const ASK_AGAIN: Duration = Duration::from_secs(1);

/// The longest a held `record.start` is waited for (an approval request lives 120 s; the daemon says when it ended).
const LONGEST_WAIT: Duration = Duration::from_secs(130);

/// `record.start` held for the person's approval (`reply` is its first answer; one refused because another request
/// waits is asked again first): this process waits and asks again
/// every [`ASK_AGAIN`] with the request's id, kept in memory and sent on the socket only (never an argument, which
/// any process could read in `/proc/<pid>/cmdline` and which lands in the shell's history), until the person answers
/// or the request ends. Returns the last answer.
fn wait_for_approval(socket: &std::path::Path, mut params: serde_json::Value, mut reply: serde_json::Value) -> serde_json::Value {
    // another program's request waits for the person (or the service is asked too often): ask again in a moment
    let later = |r: &serde_json::Value| matches!(r["error"]["code"].as_i64(), Some(cast_engine::rpc::BUSY | cast_engine::rpc::TOO_MANY));
    if later(&reply) {
        say!("{}", tr("Another recording request is waiting for the person: asking again in a moment…"));
        let end = std::time::Instant::now() + LONGEST_WAIT;
        while later(&reply) && std::time::Instant::now() < end {
            std::thread::sleep(ASK_AGAIN);
            match cast_engine::rpc::request(socket, "record.start", params.clone()) {
                Ok(v) => reply = v,
                Err(e) => fail(format!("{}: {e}", socket.display())),
            }
        }
    }
    let held = |r: &serde_json::Value| r["error"]["code"] == cast_engine::rpc::CONSENT_REQUIRED;
    let Some(id) = reply["error"]["data"]["request_id"].as_str().filter(|_| held(&reply)).map(str::to_string) else { return reply };
    // as long as the daemon says the request lives
    let left = reply["error"]["data"]["ttl_s"].as_u64().map(Duration::from_secs).map_or(LONGEST_WAIT, |t| t.min(LONGEST_WAIT));
    say!(
        "{}",
        trf(
            "Waiting up to {n} s for the person's approval (in Kalango Cast, or with kalango-cast approve CODE on the terminal of kalango-castd)…",
            &[("n", left.as_secs().to_string())]
        )
    );
    params["request_id"] = serde_json::json!(id);
    let end = std::time::Instant::now() + left + ASK_AGAIN;
    while held(&reply) && std::time::Instant::now() < end {
        std::thread::sleep(ASK_AGAIN);
        match cast_engine::rpc::request(socket, "record.start", params.clone()) {
            Ok(v) => reply = v,
            Err(e) => fail(format!("{}: {e}", socket.display())),
        }
    }
    reply
}

/// What the terminal says of a start the person did not allow, from the service's last answer (None: it was not that):
/// denied, expired, replaced or withdrawn, each in its own words; still held when this process stopped waiting is
/// expired too.
fn not_allowed(reply: &serde_json::Value) -> Option<&'static str> {
    use cast_engine::rpc::{CONSENT_REQUIRED, DENIED, EXPIRED, REPLACED, WITHDRAWN};
    Some(match reply["error"]["code"].as_i64()? {
        DENIED => tr("Denied: the person did not allow this recording. Nothing was recorded."),
        EXPIRED | CONSENT_REQUIRED => tr("Expired: the person did not answer in time. Nothing was recorded."),
        REPLACED => tr("Replaced: another request took this one's place before the person answered. Nothing was recorded."),
        WITHDRAWN => tr("Withdrawn: the request was taken back before the person answered. Nothing was recorded."),
        _ => return None,
    })
}

fn main() {
    // (`recover` and the replay's clips write files: past a `ulimit -f`, told, not killed: F7)
    cast_core::no_death_by_file_size();
    let args: Vec<String> = std::env::args().skip(1).collect();
    let Some(cmd) = args.first() else {
        say!("{}", help());
        std::process::exit(2)
    };
    let rest = &args[1..];
    // the help: of everything, or of a command (asked as `--help`, `-h` or `help COMMAND`)
    match cmd.as_str() {
        "--help" | "-h" => {
            put!("{}", help());
            std::process::exit(0);
        }
        "help" => match rest.first() {
            None => {
                put!("{}", help());
                std::process::exit(0);
            }
            Some(c) => match help_of(c) {
                Some(h) => {
                    put!("{h}");
                    std::process::exit(0);
                }
                None => wrong(None, trf("unknown command: {cmd}", &[("cmd", shown(c))])),
            },
        },
        _ => {}
    }
    let Some(this_help) = help_of(cmd) else { wrong(None, trf("unknown command: {cmd}", &[("cmd", shown(cmd))])) };
    if wants_help(rest) {
        put!("{this_help}");
        std::process::exit(0);
    }
    let c = Some(cmd.as_str());
    let too_many = |extra: &str| trf("too many arguments for {cmd}: {extra}", &[("cmd", cmd.clone()), ("extra", shown(extra))]);
    match cmd.as_str() {
        "record" => {
            let service = |asked| socket_of(asked).map(|s| Arc::new(Socket(s)));
            let code = record(rest, service, &mut Console { out: &mut std::io::stdout(), err: &mut std::io::stderr() });
            std::process::exit(code)
        }
        "sources" => {
            let a = args_of(cmd, rest, &["--bus"]).unwrap_or_else(|e| wrong(c, e));
            if let Some(extra) = a.operands.first() {
                wrong(c, too_many(extra));
            }
            let cast = cast_capture::ScreenCast::connect(a.value("--bus")).unwrap_or_else(|e| fail(e));
            let s = cast.sources().unwrap_or_else(|e| fail(e));
            put!("{}", serde_json::to_string_pretty(&s).unwrap_or_default());
        }
        "caps" => {
            let a = args_of(cmd, rest, &[]).unwrap_or_else(|e| wrong(c, e));
            if let Some(extra) = a.operands.first() {
                wrong(c, too_many(extra));
            }
            put!("{}", serde_json::to_string_pretty(&cast_encode::probe()).unwrap_or_default())
        }
        "recover" | "inspect" => {
            let a = args_of(cmd, rest, &[]).unwrap_or_else(|e| wrong(c, e));
            let path = one_operand(cmd, &a, trf("{cmd} needs a file", &[("cmd", cmd.clone())])).unwrap_or_else(|e| wrong(c, e));
            let path = std::path::Path::new(&path);
            if cmd == "recover" {
                match recover_file(path) {
                    Ok(said) => say!("{said}"),
                    Err(e) => fail(e),
                }
            } else {
                for line in inspect_lines(path).unwrap_or_else(|e| fail(e)) {
                    put!("{line}");
                }
            }
        }
        "openh264" => {
            let a = args_of(cmd, rest, &[]).unwrap_or_else(|e| wrong(c, e));
            if a.operands != ["download"] {
                wrong(c, tr("openh264 takes one thing: kalango-cast openh264 download"));
            }
            let dir = cast_encode::openh264::download::cache_dir().unwrap_or_else(|| fail("HOME"));
            say!("{}", tr("Downloading OpenH264 from Cisco (openh264.org); Cisco licenses the H.264 patents for its binary."));
            match cast_encode::openh264::download::fetch(&dir) {
                Ok(p) => say!("{}: {}", tr("Verified and installed"), p.display()),
                Err(e) => fail(e),
            }
        }
        "approve" => {
            let a = args_of(cmd, rest, &["--socket"]).unwrap_or_else(|e| wrong(c, e));
            let token = one_operand(cmd, &a, tr("approve needs the code kalango-castd showed").into()).unwrap_or_else(|e| wrong(c, e));
            let socket = socket_or_fail(&a);
            match cast_engine::rpc::request(&socket, "consent.approve", serde_json::json!({"token": token})) {
                Ok(v) if v.get("error").is_none() => {
                    say!("{}", tr("Approved: the program that asked can start the held recording now (a waiting kalango-cast rpc record.start does it by itself)"))
                }
                Ok(v) => fail(v["error"]["message"].as_str().unwrap_or("error")),
                Err(e) => fail(format!("{}: {e}", socket.display())),
            }
        }
        "rpc" => {
            let a = args_of(cmd, rest, &["--socket"]).unwrap_or_else(|e| wrong(c, e));
            let (method, params) = match a.operands.as_slice() {
                [] => wrong(c, tr("rpc needs a method (record.status, live.status…)")),
                [m] => (m.clone(), serde_json::json!({})),
                [m, p] => {
                    let p = serde_json::from_str(p).unwrap_or_else(|e: serde_json::Error| {
                        let at = [("line", e.line().to_string()), ("column", e.column().to_string())];
                        wrong(c, trf("the parameters are not valid JSON (line {line}, column {column})", &at))
                    });
                    (m.clone(), p)
                }
                [_, _, extra, ..] => wrong(c, too_many(extra)),
            };
            let socket = socket_or_fail(&a);
            match cast_engine::rpc::request(&socket, &method, params.clone()) {
                Ok(v) => {
                    let v = if method == "record.start" { wait_for_approval(&socket, params, v) } else { v };
                    put!("{}", serde_json::to_string_pretty(&v).unwrap_or_default());
                    // a start the person did not allow: said in words (each case its own), and not a success
                    if let Some(why) = (method == "record.start").then(|| not_allowed(&v)).flatten() {
                        fail(why);
                    }
                    // the service's error answer is not a success either (a script sees it in the exit code)
                    if v.get("error").is_some() {
                        std::process::exit(1);
                    }
                }
                Err(e) => fail(format!("{}: {e}", socket.display())),
            }
        }
        _ => wrong(None, trf("unknown command: {cmd}", &[("cmd", shown(cmd))])),
    }
}

/// The longest the service's answer to a stop is waited for: it answers within its own wait (a file still being
/// finished is said so), so this only guards against a service that is stuck; the recording is finished and kept by the
/// service whatever happens here.
const STOP_WAIT: Duration = Duration::from_secs(60);

/// A call waited for up to `wait`: a stuck service never keeps this process waiting for good.
fn bounded<S: Service>(svc: &Arc<S>, method: &'static str, params: Value, wait: Duration) -> Result<Value, String> {
    call_apart(svc, method, params).recv_timeout(wait).map_err(|_| tr("The recording service did not answer in time").to_string())?
}

/// What is said of a start the service refused: the person's answer in its own words (denied, expired, replaced,
/// withdrawn), or the service's reason.
fn refusal(reply: &Value) -> String {
    not_allowed(reply).map(str::to_string).unwrap_or_else(|| reply["error"]["message"].as_str().unwrap_or("error").to_string())
}

/// How asking the service to start ended.
enum Started {
    /// Recording: the service's status at the start.
    Recording(Value),
    /// It started as a signal came: stopped at once (the stop's answer).
    Stopped(Value),
    /// Not started: why (the person's answer, or the service's reason).
    Refused(String),
    /// A signal came before anything was recorded: the request withdrawn, or the start under way undone.
    Cancelled,
}

/// Asks the service to start, and so the person: a request held for their answer is asked about again every
/// [`ASK_AGAIN`] with its id (kept in memory and sent on the socket only, never on a command line) until they answer or
/// it ends; one refused because another request waits is asked again too. A signal withdraws a request still waiting
/// (the dialog goes away) and undoes a start under way.
fn start<S: Service>(svc: &Arc<S>, set: &libc::sigset_t, mut params: Value, con: &mut Console) -> Started {
    let mut until = Instant::now() + LONGEST_WAIT;
    let mut said_busy = false;
    let mut held: Option<String> = None;
    loop {
        let asked = call_apart(svc, "record.start", params.clone());
        let reply = match wait_watching(&asked, set) {
            Waited::Done(Ok(v)) => v,
            Waited::Done(Err(e)) => return Started::Refused(e),
            Waited::Gone => return Started::Refused(tr("The start failed unexpectedly").into()),
            Waited::Interrupted => return withdraw(svc, &asked, held.as_deref()),
        };
        if reply.get("error").is_none() {
            return Started::Recording(reply["result"].clone());
        }
        let id = reply["error"]["data"]["request_id"].as_str();
        match reply["error"]["code"].as_i64() {
            Some(BUSY | TOO_MANY) if !said_busy => {
                con.say(tr("Another recording request is waiting for the person: asking again in a moment…"));
                said_busy = true;
            }
            Some(BUSY | TOO_MANY) => {}
            Some(CONSENT_REQUIRED) if held.is_none() && id.is_some() => {
                // as long as the service says the request lives
                let left = reply["error"]["data"]["ttl_s"].as_u64().map(Duration::from_secs).map_or(LONGEST_WAIT, |t| t.min(LONGEST_WAIT));
                con.say(trf(
                    "Waiting up to {n} s for the person's approval (in Kalango Cast, or with kalango-cast approve CODE on the terminal of kalango-castd)…",
                    &[("n", left.as_secs().to_string())],
                ));
                params["request_id"] = json!(id);
                held = id.map(str::to_string);
                until = Instant::now() + left + ASK_AGAIN;
            }
            Some(CONSENT_REQUIRED) if held.is_some() => {}
            _ => return Started::Refused(refusal(&reply)),
        }
        // still unanswered when the wait ends: withdrawn (no dialog is left behind), and said expired
        if Instant::now() >= until {
            withdraw_held(svc, held.as_deref());
            return Started::Refused(refusal(&reply));
        }
        if take_signal(set, ASK_AGAIN).is_some() {
            withdraw_held(svc, held.as_deref());
            return Started::Cancelled;
        }
    }
}

/// Takes back the request held for the person (`id`), if any: its dialog goes away.
fn withdraw_held<S: Service>(svc: &Arc<S>, id: Option<&str>) {
    if let Some(id) = id {
        let _ = bounded(svc, "consent.cancel", json!({"request_id": id}), START_GRACE);
    }
}

/// A signal came while a start was asked (`asked`): its answer decides, within [`START_GRACE`]. A recording that
/// started is stopped at once (it is this one: the answer says so); a request still held is withdrawn. A call with no
/// answer by then is the start itself under way (a held request is answered at once): the service is told to undo it.
fn withdraw<S: Service>(svc: &Arc<S>, asked: &mpsc::Receiver<Result<Value, String>>, held: Option<&str>) -> Started {
    let stopped = match asked.recv_timeout(START_GRACE) {
        Ok(Ok(v)) if v.get("error").is_none() => bounded(svc, "record.stop", json!({}), STOP_WAIT).ok(),
        Ok(_) | Err(mpsc::RecvTimeoutError::Disconnected) => None,
        // (a start that ended meanwhile is stopped by the same call, and what it recorded said)
        Err(mpsc::RecvTimeoutError::Timeout) => bounded(svc, "record.stop", json!({}), STOP_WAIT).ok().filter(|v| v["result"]["path"].is_string()),
    };
    withdraw_held(svc, held);
    stopped.map_or(Started::Cancelled, Started::Stopped)
}

/// `kalango-cast record`: its exit code (0 recorded; 1 failed, not allowed by the person, or cancelled before anything
/// was recorded; 2 a wrong command line). The recording is the service's (`service` reaches it, on the socket asked
/// for): it asks the person first, as it does for any program.
fn record<S: Service>(args: &[String], service: impl FnOnce(Option<PathBuf>) -> Result<Arc<S>, String>, con: &mut Console) -> i32 {
    // Ctrl+C, SIGTERM and SIGHUP (the terminal closing) end the recording cleanly (the service finishes the file, or
    // takes back the question): held from the very start, before any thread exists, and waited for
    let set = hold_signals();
    let a = match RecordArgs::parse(args) {
        Ok(a) => a,
        Err(why) => {
            con.say(format_args!("kalango-cast: {why}"));
            con.say(trf("kalango-cast {cmd} --help shows its options.", &[("cmd", "record".into())]));
            return 2;
        }
    };
    if !seconds_ok(a.seconds) {
        con.say(format_args!(
            "kalango-cast: {}",
            trf("--seconds takes a number of seconds above 0 and up to {max} (7 days)", &[("max", format!("{MAX_SECONDS:.0}"))])
        ));
        return 2;
    }
    // an area too small to show anything or past any screen: said now (never recorded as the whole monitor)
    if let Some(Err(e)) = a.source.as_ref().map(|s| s.check_area()) {
        con.say(format_args!("kalango-cast: {e}"));
        return 2;
    }
    let svc = match service(a.socket.clone()) {
        Ok(s) => s,
        Err(e) => return con.failed(e),
    };
    // with no source given, the service's first monitor (asked while the signals are watched)
    let source = match &a.source {
        Some(s) => s.clone(),
        None => match ask(&svc, &set, "sources.list", json!({})) {
            Waited::Done(Ok(v)) => match v["result"]["monitors"][0]["connector"].as_str() {
                Some(connector) => Source::Monitor { connector: connector.into() },
                None => return con.failed(v["error"]["message"].as_str().unwrap_or(tr("No monitor to record"))),
            },
            Waited::Done(Err(e)) => return con.failed(e),
            Waited::Gone => return con.failed(tr("No monitor to record")),
            Waited::Interrupted => return con.cancelled(a.json),
        },
    };
    // a signal that came meanwhile: nothing is asked
    if pending(&set) {
        return con.cancelled(a.json);
    }
    let out = a.out.clone().unwrap_or_else(|| PathBuf::from(format!("kalango-cast-{}.mp4", std::process::id())));
    let out = if out.is_absolute() { out } else { std::env::current_dir().unwrap_or_default().join(out) };
    let s = match start(&svc, &set, a.start_params(&source, &out), con) {
        Started::Recording(s) => s,
        Started::Stopped(reply) => return finish(con, &svc, &a, &out, Ok(reply)),
        Started::Refused(why) => return con.failed_json(a.json, &why),
        Started::Cancelled => return con.cancelled(a.json),
    };
    let text = |v: &Value| v.as_str().unwrap_or_default().to_string();
    let num = |v: &Value| v.as_f64().unwrap_or(0.0);
    if !a.json {
        con.say(trf(
            "Recording {w}×{h} with {encoder} ({device}{zc}) to {path}",
            &[
                ("w", num(&s["width"]).to_string()),
                ("h", num(&s["height"]).to_string()),
                ("encoder", text(&s["encoder"])),
                ("device", text(&s["device"])),
                ("zc", if s["zero_copy"] == true { format!(", {}", tr("zero-copy")) } else { String::new() }),
                ("path", s["path"].as_str().map_or_else(|| out.display().to_string(), str::to_string)),
            ],
        ));
    }
    let begun = Instant::now();
    let mut next_status = STATUS_EVERY;
    loop {
        let left = a.seconds - begun.elapsed().as_secs_f64();
        if left <= 0.0 || take_signal(&set, Duration::from_secs_f64(left).min(TICK)).is_some() {
            break;
        }
        if begun.elapsed() < next_status {
            continue;
        }
        next_status += STATUS_EVERY;
        let s = match ask(&svc, &set, "record.status", json!({})) {
            Waited::Done(Ok(v)) if v["result"].is_object() => v["result"].clone(),
            Waited::Interrupted => break,
            // a status that did not come: the next one
            _ => continue,
        };
        // it ended under us: it failed (the disk is full, the file too large), or the person stopped it in the app
        if s["recording"] == false {
            return ended_elsewhere(con, &svc, &a, &out, &s);
        }
        if !a.json {
            con.say(trf(
                "{t} s · {fps} fps · {frames} · {dropped} · encode {enc} ms · latency {lat} ms · {kbps} kbit/s · CPU {cpu} %",
                &[
                    ("t", format!("{:.0}", num(&s["duration_s"]))),
                    ("fps", format!("{:.1}", num(&s["fps"]))),
                    ("frames", frames_text(num(&s["frames"]))),
                    ("dropped", dropped_text(num(&s["dropped"]))),
                    ("enc", format!("{:.2}", num(&s["encode_ms_avg"]))),
                    ("lat", format!("{:.1}", num(&s["latency_ms_avg"]))),
                    ("kbps", format!("{:.0}", num(&s["bitrate_kbps"]))),
                    ("cpu", format!("{:.1}", num(&s["cpu_percent"]))),
                ],
            ));
            // a source that sends no picture: said at once, every status while it lasts (F1, F11)
            for line in stalled_lines(&s["stalled_sources"], true) {
                con.say(line);
            }
            // a microphone that gives nothing (unplugged, gone; not muted, not paused): F26
            if s["captures_mic"] == true && s["mic_signal"] == "nothing" && s["muted_mic"] != true && s["paused"] != true {
                con.say(tr("WARNING: the microphone gives nothing (unplugged, or gone): the recording has no voice until it is back"));
            }
        }
    }
    let reply = bounded(&svc, "record.stop", json!({}), STOP_WAIT);
    finish(con, &svc, &a, &out, reply)
}

/// A count of frames, said in the words of one or of many (never "1 frames").
fn frames_text(n: f64) -> String {
    if n == 1.0 {
        tr("1 frame").to_string()
    } else {
        trf("{n} frames", &[("n", n.to_string())])
    }
}

/// A count of frames dropped, said in the words of one or of many.
fn dropped_text(n: f64) -> String {
    if n == 1.0 {
        tr("1 dropped").to_string()
    } else {
        trf("{n} dropped", &[("n", n.to_string())])
    }
}

/// A count of the file's fragments, said in the words of one or of many.
fn fragments_text(n: f64) -> String {
    if n == 1.0 {
        tr("1 fragment").to_string()
    } else {
        trf("{n} fragments", &[("n", n.to_string())])
    }
}

/// What the terminal says of each source on the air that sends no picture (`list`: the status's `stalled_sources`; those
/// that never sent one only with `never_too`).
fn stalled_lines(list: &Value, never_too: bool) -> Vec<String> {
    let source = |v: &Value| match (v["kind"].as_str(), v["connector"].as_str(), v["id"].as_u64(), v["node"].as_str()) {
        (Some("window"), _, Some(id), _) => trf("window {id}", &[("id", id.to_string())]),
        (Some("camera"), _, _, Some(node)) => trf("camera {name}", &[("name", cast_core::text::escape_unsafe(node))]),
        (_, Some(c), _, _) => trf("screen {name}", &[("name", cast_core::text::escape_unsafe(c))]),
        _ => tr("a source").to_string(),
    };
    list.as_array()
        .into_iter()
        .flatten()
        .filter(|l| never_too || l["never"] != true)
        .map(|l| {
            let what = source(&l["source"]);
            if l["never"] == true {
                trf("WARNING: {source} has sent no picture since the recording started: it is not in the video", &[("source", what)])
            } else {
                trf(
                    "WARNING: {source} has sent nothing for {seconds} s: the recording keeps its last picture (a screen off or locked, a window minimised, a capture that stopped)",
                    &[("source", what), ("seconds", l["still_s"].as_u64().unwrap_or(0).to_string())],
                )
            }
        })
        .collect()
}

/// The recording ended under this process (`s`, the service's status): a failure is said with where what was
/// recorded was kept (the stop's final word, as the app's), exit code 1; a stop from the app is said, exit code 0.
fn ended_elsewhere<S: Service>(con: &mut Console, svc: &Arc<S>, a: &RecordArgs, out: &Path, s: &Value) -> i32 {
    let Some(why) = s["error"].as_str().or(s["last_error"].as_str()) else {
        if a.json {
            con.answer(&json!({"path": out, "stopped_elsewhere": true}));
        }
        con.say(trf("The recording was stopped elsewhere (in Kalango Cast): {path}", &[("path", out.display().to_string())]));
        return 0;
    };
    let said = match bounded(svc, "record.stop", json!({}), STOP_WAIT) {
        Ok(v) => v["error"]["message"].as_str().unwrap_or(why).to_string(),
        Err(_) => why.to_string(),
    };
    if a.json {
        con.answer(&json!({"error": said, "path": out}));
    }
    con.failed(said)
}

/// What the stop's answer (`reply`) says: the summary (and, with --json, what the file holds), a file still being
/// finished by the service, a start that was undone, or why it failed.
fn finish<S: Service>(con: &mut Console, svc: &Arc<S>, a: &RecordArgs, out: &Path, reply: Result<Value, String>) -> i32 {
    let reply = match reply {
        Ok(v) => v,
        Err(e) => return con.failed_json(a.json, &e),
    };
    if let Some(e) = reply["error"]["message"].as_str() {
        return con.failed_json(a.json, e);
    }
    let r = &reply["result"];
    if r["cancelled"] == true {
        return con.cancelled(a.json);
    }
    let out = r["path"].as_str().map_or_else(|| out.to_path_buf(), PathBuf::from);
    if r["finishing"] == true {
        if a.json {
            con.answer(&json!({"path": out, "finishing": true, "status": r["status"]}));
        } else {
            con.say(trf("Stopped: the service is still finishing {path} on the disk", &[("path", out.display().to_string())]));
        }
        return 0;
    }
    let num = |v: &Value| v.as_f64().unwrap_or(0.0);
    let st = &r["status"];
    let inspection = svc.inspect(&out);
    if a.json {
        let audio: Vec<_> = inspection
            .iter()
            .flat_map(|i| i.audio())
            .map(|a| json!({"name": a.name, "packets": a.samples, "start_s": a.start_s(), "duration_s": a.duration_s()}))
            .collect();
        let video = inspection
            .as_ref()
            .and_then(|i| i.video())
            .map(|v| json!({"frames": v.samples, "keyframes": v.sync_samples, "start_s": v.start_s(), "duration_s": v.duration_s()}));
        con.answer(&json!({
            "path": out,
            "duration_s": r["duration_s"],
            "bytes": r["bytes"],
            "fragments": r["fragments"],
            "video": video,
            "audio": audio,
            "status": st,
        }));
        return no_picture_at_all(con, st);
    }
    con.say(trf(
        "Done: {path} · {dur} s · {frames} · {dropped} · {mb} MB · {frags} · encode {enc} ms (max {encmax}) · latency {lat} ms (max {latmax}) · CPU {cpu} % · RSS {rss} MB",
        &[
            ("path", out.display().to_string()),
            ("dur", format!("{:.2}", num(&r["duration_s"]))),
            ("frames", frames_text(num(&r["video_frames"]))),
            ("dropped", dropped_text(num(&st["dropped"]))),
            ("mb", format!("{:.1}", num(&r["bytes"]) / 1e6)),
            ("frags", fragments_text(num(&r["fragments"]))),
            ("enc", format!("{:.2}", num(&st["encode_ms_avg"]))),
            ("encmax", format!("{:.2}", num(&st["encode_ms_max"]))),
            ("lat", format!("{:.1}", num(&st["latency_ms_avg"]))),
            ("latmax", format!("{:.1}", num(&st["latency_ms_max"]))),
            ("cpu", format!("{:.1}", num(&st["cpu_percent"]))),
            ("rss", format!("{:.0}", num(&st["rss_mb"]))),
        ],
    ));
    if let Some(i) = inspection {
        for a in i.audio() {
            con.say(format_args!("  {} · {} × 20 ms · {:.2}–{:.2} s", a.name, a.samples, a.start_s(), a.end_s()));
        }
    }
    // a picture that stopped before the end: said with the summary
    for line in stalled_lines(&st["stalled_sources"], false) {
        con.say(line);
    }
    no_picture_at_all(con, st)
}

/// The source recorded never sent a picture (`st`, the final status): the file opens, but black; the recording failed
/// at what it was for, and says so with exit code 1 (F1: "Done … 0 frames", exit code 0, a file no player opened).
fn no_picture_at_all(con: &mut Console, st: &Value) -> i32 {
    match st["stalled_sources"].as_array().and_then(|l| l.iter().find(|s| s["never"] == true)) {
        Some(_) => con.failed(tr("The source sent no picture during the whole recording: the video is black (only the sound, if any, is in it)")),
        None => 0,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use cast_engine::rpc::{DENIED, EXPIRED, REPLACED, WITHDRAWN};
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::{Mutex, MutexGuard};

    /// The signals a recording must end on, written out (not ENDING: a signal left out of it must fail these tests).
    const ALL: [libc::c_int; 3] = [libc::SIGINT, libc::SIGTERM, libc::SIGHUP];

    /// The signal tests change what the whole process does with a signal (its disposition): one at a time.
    static SIGNALS: Mutex<()> = Mutex::new(());

    fn one_at_a_time() -> MutexGuard<'static, ()> {
        SIGNALS.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// While alive, the process does `how` with each ending signal (SIG_DFL, or SIG_IGN as nohup leaves SIGHUP); what it
    /// did before comes back after.
    struct Dispositions(Vec<(libc::c_int, libc::sigaction)>);

    impl Dispositions {
        fn set(how: impl Fn(libc::c_int) -> libc::sighandler_t) -> Dispositions {
            Dispositions(
                ALL.iter()
                    .map(|&sig| {
                        // SAFETY: only SIG_DFL or SIG_IGN is given (no handler code runs); the old one is kept to put back
                        unsafe {
                            let mut new: libc::sigaction = std::mem::zeroed();
                            new.sa_sigaction = how(sig);
                            let mut old: libc::sigaction = std::mem::zeroed();
                            libc::sigaction(sig, &new, &mut old);
                            (sig, old)
                        }
                    })
                    .collect(),
            )
        }

        /// Every ending signal as a program starts with them (so they are held).
        fn fresh() -> Dispositions {
            Dispositions::set(|_| libc::SIG_DFL)
        }
    }

    impl Drop for Dispositions {
        fn drop(&mut self) {
            for (sig, old) in &self.0 {
                // SAFETY: puts back the disposition read before
                unsafe { libc::sigaction(*sig, old, std::ptr::null_mut()) };
            }
        }
    }

    /// Whether this thread holds `sig`.
    fn held_here(sig: libc::c_int) -> bool {
        // SAFETY: reads this thread's mask into a local set
        unsafe {
            let mut now: libc::sigset_t = std::mem::zeroed();
            libc::pthread_sigmask(libc::SIG_BLOCK, std::ptr::null(), &mut now);
            libc::sigismember(&now, sig) == 1
        }
    }

    type Answer = Box<dyn Fn(&Fake, &str, &Value) -> Result<Value, String> + Send + Sync>;

    /// A recording service that is not real: it answers as a test says, notes every call, and can raise a signal at the
    /// thread that runs `record` (as a terminal's Ctrl+C reaches the process) in the middle of a call.
    struct Fake {
        calls: Mutex<Vec<(String, Value)>>,
        answer: Answer,
        caller: Mutex<Option<libc::pthread_t>>,
    }

    impl Fake {
        fn new(answer: impl Fn(&Fake, &str, &Value) -> Result<Value, String> + Send + Sync + 'static) -> Arc<Fake> {
            Arc::new(Fake { calls: Mutex::default(), answer: Box::new(answer), caller: Mutex::default() })
        }

        /// The methods called, in order.
        fn methods(&self) -> Vec<String> {
            self.calls.lock().unwrap().iter().map(|(m, _)| m.clone()).collect()
        }

        /// The parameters of the `n`th call of `method`.
        fn params(&self, method: &str, n: usize) -> Value {
            self.calls.lock().unwrap().iter().filter(|(m, _)| m == method).nth(n).map(|(_, p)| p.clone()).unwrap_or_default()
        }

        /// How many calls of `method` came.
        fn count(&self, method: &str) -> usize {
            self.calls.lock().unwrap().iter().filter(|(m, _)| m == method).count()
        }

        /// Raises `sig` at the thread that runs `record` (it holds it: it waits there).
        fn raise(&self, sig: libc::c_int) {
            let caller = self.caller.lock().unwrap().expect("record runs");
            // SAFETY: the thread that runs `record` is alive while it waits for this call
            unsafe { libc::pthread_kill(caller, sig) };
        }
    }

    impl Service for Fake {
        fn call(&self, method: &str, params: Value) -> Result<Value, String> {
            self.calls.lock().unwrap().push((method.to_string(), params.clone()));
            (self.answer)(self, method, &params)
        }
        fn inspect(&self, _path: &Path) -> Option<Inspection> {
            None
        }
    }

    fn ok(v: Value) -> Result<Value, String> {
        Ok(json!({"result": v}))
    }

    fn refused(code: i64, message: &str, data: Value) -> Result<Value, String> {
        Ok(json!({"error": {"code": code, "message": message, "data": data}}))
    }

    /// The request held for the person, as the service says it.
    fn held() -> Result<Value, String> {
        refused(CONSENT_REQUIRED, "consent_required", json!({"request_id": "r1", "ttl_s": 120}))
    }

    /// What a service that records answers (the start, the status, the stop, the monitors).
    fn recording(method: &str) -> Result<Value, String> {
        match method {
            "sources.list" => ok(json!({"monitors": [{"connector": "FAKE-1"}], "windows": [], "cameras": []})),
            "record.start" => {
                ok(json!({"recording": true, "path": "/x/a.mp4", "width": 1280, "height": 720, "encoder": "openh264", "device": "cpu"}))
            }
            "record.status" => ok(json!({"recording": true, "path": "/x/a.mp4", "frames": 5, "duration_s": 1.0})),
            "record.stop" => {
                ok(json!({"path": "/x/a.mp4", "duration_s": 0.3, "video_frames": 5, "fragments": 1, "bytes": 1000, "status": {"dropped": 0}}))
            }
            "consent.cancel" => ok(json!({"cancelled": true})),
            _ => refused(-32601, "Unknown method", Value::Null),
        }
    }

    /// A writer the test reads afterwards, or one that always fails as a closed terminal does (EIO), counting the tries.
    #[derive(Clone, Default)]
    struct Sink {
        text: Arc<Mutex<Vec<u8>>>,
        closed: bool,
        tries: Arc<AtomicUsize>,
    }

    impl Write for Sink {
        fn write(&mut self, b: &[u8]) -> std::io::Result<usize> {
            self.tries.fetch_add(1, Ordering::SeqCst);
            if self.closed {
                return Err(std::io::Error::from_raw_os_error(libc::EIO));
            }
            self.text.lock().unwrap().extend_from_slice(b);
            Ok(b.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            if self.closed {
                return Err(std::io::Error::from_raw_os_error(libc::EIO));
            }
            Ok(())
        }
    }

    impl Sink {
        fn text(&self) -> String {
            String::from_utf8_lossy(&self.text.lock().unwrap()).into_owned()
        }
    }

    /// Runs `record` against `svc` on a thread of its own (the signals it holds are its own), with a watchdog: its exit
    /// code.
    fn run_with(args: &[&str], svc: &Arc<Fake>, out: Sink, err: Sink) -> i32 {
        let args: Vec<String> = args.iter().map(|a| a.to_string()).collect();
        let svc = svc.clone();
        let (tx, rx) = mpsc::channel();
        std::thread::spawn(move || {
            // SAFETY: the calling thread's own id
            *svc.caller.lock().unwrap() = Some(unsafe { libc::pthread_self() });
            let (mut out, mut err) = (out, err);
            let _ = tx.send(record(&args, move |_| Ok(svc), &mut Console { out: &mut out, err: &mut err }));
        });
        match rx.recv_timeout(Duration::from_secs(30)) {
            Ok(code) => code,
            Err(mpsc::RecvTimeoutError::Timeout) => panic!("record did not end in 30 s (a held signal ends it at once)"),
            Err(mpsc::RecvTimeoutError::Disconnected) => panic!("record panicked"),
        }
    }

    /// The same, with what it said on stdout and stderr.
    fn run(args: &[&str], svc: &Arc<Fake>) -> (i32, String, String) {
        let (out, err) = (Sink::default(), Sink::default());
        let code = run_with(args, svc, out.clone(), err.clone());
        (code, out.text(), err.text())
    }

    const CANCELLED_JSON: &str = r#"{"cancelled":true}"#;

    /// Every recording is the service's, and so asked of the person (critic r1: `record` ran the engine in this process
    /// and recorded the screen, the microphone and the sound with no dialog): the start waits while the person decides,
    /// asking again with the request's id; another request waiting is waited for too; the first monitor is the
    /// service's; what runs is what was asked.
    #[test]
    fn every_recording_is_asked_of_the_person_through_the_service() {
        let _one = one_at_a_time();
        let _default = Dispositions::fresh();
        let starts = AtomicUsize::new(0);
        let svc = Fake::new(move |_, method, _| {
            if method != "record.start" {
                return recording(method);
            }
            match starts.fetch_add(1, Ordering::SeqCst) {
                0 => refused(BUSY, "busy", Value::Null),
                1 | 2 => held(),
                _ => recording(method),
            }
        });
        let (code, _, err) = run(&["--seconds", "0.3", "--out", "/x/a.mp4", "--no-mic", "--desktop-sink", "alto"], &svc);
        assert_eq!(code, 0, "{err}");
        assert_eq!(svc.methods(), ["sources.list", "record.start", "record.start", "record.start", "record.start", "record.stop"]);
        assert!(err.contains(tr("Another recording request is waiting for the person: asking again in a moment…")), "{err}");
        assert!(err.contains("kalango-cast approve"), "the person is waited for: {err}");
        assert!(err.contains("/x/a.mp4"), "the start's and the end's lines: {err}");
        let first = svc.params("record.start", 0);
        assert_eq!(first["source"], json!({"kind": "monitor", "connector": "FAKE-1"}), "the service's first monitor");
        assert_eq!((&first["path"], &first["mic"], &first["desktop_audio"]), (&json!("/x/a.mp4"), &json!(false), &json!("alto")));
        assert!(first.get("request_id").is_none());
        assert_eq!(svc.params("record.start", 2)["request_id"], "r1", "asked again by its id");
        assert_eq!(svc.params("record.start", 3)["request_id"], "r1");
    }

    /// Each way the person does not allow it (denied, expired, replaced, withdrawn) is said in its own words: exit code
    /// 1, in JSON too, nothing recorded (no stop, nothing to stop).
    #[test]
    fn each_way_it_is_not_allowed_is_said_and_nothing_is_recorded() {
        let _one = one_at_a_time();
        let _default = Dispositions::fresh();
        for (code, word) in [
            (DENIED, "Denied: the person did not allow this recording. Nothing was recorded."),
            (EXPIRED, "Expired: the person did not answer in time. Nothing was recorded."),
            (REPLACED, "Replaced: another request took this one's place before the person answered. Nothing was recorded."),
            (WITHDRAWN, "Withdrawn: the request was taken back before the person answered. Nothing was recorded."),
        ] {
            for json in [false, true] {
                let starts = AtomicUsize::new(0);
                let svc = Fake::new(move |_, method, _| match method {
                    "record.start" if starts.fetch_add(1, Ordering::SeqCst) == 0 => held(),
                    "record.start" => refused(code, "ended", json!({"ended": "x"})),
                    _ => recording(method),
                });
                let mut args = vec!["--monitor", "FAKE-1", "--seconds", "600", "--out", "/x/a.mp4"];
                if json {
                    args.push("--json");
                }
                let (exit, out, err) = run(&args, &svc);
                assert_eq!(exit, 1, "{code}: {err}");
                assert!(err.contains(tr(word)), "{code}: {err}");
                assert_eq!(svc.methods(), ["record.start", "record.start"], "{code}");
                if json {
                    let v: Value = serde_json::from_str(out.trim()).unwrap();
                    assert_eq!(v["error"], tr(word), "{out}");
                }
            }
        }
    }

    /// A request nobody answers ends when the service says it does: withdrawn (its dialog goes away), said expired.
    #[test]
    fn a_request_nobody_answers_expires_and_is_withdrawn() {
        let _one = one_at_a_time();
        let _default = Dispositions::fresh();
        let svc = Fake::new(|_, method, _| match method {
            "record.start" => refused(CONSENT_REQUIRED, "consent_required", json!({"request_id": "r1", "ttl_s": 0})),
            _ => recording(method),
        });
        let (code, _, err) = run(&["--monitor", "FAKE-1", "--seconds", "600", "--out", "/x/a.mp4"], &svc);
        assert_eq!(code, 1, "{err}");
        assert!(err.contains(tr("Expired: the person did not answer in time. Nothing was recorded.")), "{err}");
        assert_eq!(svc.methods().last().map(String::as_str), Some("consent.cancel"));
        assert_eq!(svc.params("consent.cancel", 0)["request_id"], "r1");
        assert_eq!(svc.count("record.stop"), 0);
    }

    /// Each signal while the person decides withdraws the request (its dialog goes away) and starts nothing: exit code
    /// 1, said cancelled.
    #[test]
    fn a_signal_while_the_person_decides_withdraws_the_request() {
        let _one = one_at_a_time();
        let _default = Dispositions::fresh();
        for sig in ALL {
            let starts = AtomicUsize::new(0);
            let svc = Fake::new(move |fake, method, _| match method {
                "record.start" => {
                    if starts.fetch_add(1, Ordering::SeqCst) == 1 {
                        fake.raise(sig);
                    }
                    held()
                }
                _ => recording(method),
            });
            let (code, out, err) = run(&["--monitor", "FAKE-1", "--seconds", "600", "--out", "/x/a.mp4", "--json"], &svc);
            assert_eq!(code, 1, "signal {sig}: {err}");
            assert_eq!(out.trim(), CANCELLED_JSON, "signal {sig}");
            assert!(err.contains(tr("The start was cancelled")), "{err}");
            assert_eq!(svc.params("consent.cancel", 0)["request_id"], "r1", "signal {sig}: withdrawn");
            assert_eq!(svc.count("record.stop"), 0, "signal {sig}: nothing to stop");
        }
    }

    /// A start under way that never ends (the compositor never answers) is undone at the first signal, at once.
    #[test]
    fn a_signal_undoes_a_start_stuck_on_the_compositor() {
        let _one = one_at_a_time();
        let _default = Dispositions::fresh();
        for sig in ALL {
            let svc = Fake::new(move |fake, method, _| match method {
                "record.start" => {
                    fake.raise(sig);
                    loop {
                        std::thread::park();
                    }
                }
                "record.stop" => ok(json!({"cancelled": true})),
                _ => recording(method),
            });
            let began = Instant::now();
            let (code, out, err) = run(&["--monitor", "FAKE-1", "--seconds", "600", "--out", "/x/a.mp4", "--json"], &svc);
            assert!(began.elapsed() < Duration::from_secs(6), "at once: {:?}", began.elapsed());
            assert_eq!(code, 1, "signal {sig}: {err}");
            assert_eq!(out.trim(), CANCELLED_JSON, "signal {sig}");
            assert_eq!(svc.methods(), ["record.start", "record.stop"], "signal {sig}: undone");
        }
    }

    /// Each signal ends a recording under way at once: the service stops it and finishes the file, exit code 0.
    #[test]
    fn each_signal_ends_the_recording() {
        let _one = one_at_a_time();
        let _default = Dispositions::fresh();
        for sig in ALL {
            for during_the_start in [false, true] {
                let svc = Fake::new(move |fake, method, _| {
                    let r = recording(method);
                    match method {
                        "record.start" if during_the_start => fake.raise(sig),
                        "record.status" => fake.raise(sig),
                        _ => {}
                    }
                    r
                });
                let (code, _, err) = run(&["--monitor", "FAKE-1", "--seconds", "600", "--out", "/x/a.mp4"], &svc);
                assert_eq!(code, 0, "signal {sig}: {err}");
                assert!(err.contains("/x/a.mp4"), "{err}");
                assert_eq!(svc.count("record.stop"), 1, "signal {sig}, during the start {during_the_start}");
                assert_eq!(svc.methods().last().map(String::as_str), Some("record.stop"));
            }
        }
    }

    /// A signal that whoever started us ignores (nohup's SIGHUP; the SIGINT of a job a script put in the background) is
    /// not held: it stays ignored, and the recording goes on to its end.
    #[test]
    fn a_signal_the_parent_ignores_stays_ignored() {
        let _one = one_at_a_time();
        for ignored in ALL {
            let _nohup = Dispositions::set(|sig| if sig == ignored { libc::SIG_IGN } else { libc::SIG_DFL });
            std::thread::spawn(move || {
                let set = hold_signals();
                for sig in ALL {
                    // SAFETY: reads the initialized set
                    let held = unsafe { libc::sigismember(&set, sig) } == 1;
                    assert_eq!(held, sig != ignored, "signal {sig} with {ignored} ignored");
                    assert_eq!(held_here(sig), sig != ignored);
                }
            })
            .join()
            .unwrap();
            let svc = Fake::new(move |fake, method, _| {
                if method == "record.start" {
                    fake.raise(ignored);
                }
                recording(method)
            });
            let (code, out, err) = run(&["--monitor", "FAKE-1", "--seconds", "0.3", "--out", "/x/a.mp4", "--json"], &svc);
            assert_eq!(code, 0, "signal {ignored} ignored: {err}");
            assert!(out.contains(r#""duration_s""#), "the recording's summary: {out}");
            assert_eq!(svc.methods(), ["record.start", "record.stop"], "signal {ignored} ignored");
        }
    }

    /// A held SIGTERM is seen as pending; none is not.
    #[test]
    fn a_held_signal_is_seen() {
        let _one = one_at_a_time();
        // SAFETY: the signal is blocked for this thread before it is raised at it, and taken back after
        unsafe {
            let mut set: libc::sigset_t = std::mem::zeroed();
            libc::sigemptyset(&mut set);
            libc::sigaddset(&mut set, libc::SIGTERM);
            libc::pthread_sigmask(libc::SIG_BLOCK, &set, std::ptr::null_mut());
            assert!(!pending(&set));
            libc::pthread_kill(libc::pthread_self(), libc::SIGTERM);
            assert!(pending(&set), "the held SIGTERM");
            assert_eq!(take_signal(&set, Duration::ZERO), Some(libc::SIGTERM));
            libc::pthread_sigmask(libc::SIG_UNBLOCK, &set, std::ptr::null_mut());
        }
    }

    /// A recording that fails under way (the disk is full, the file too large) ends at once, not when its time is up:
    /// the stop's final word says why and where what was recorded is; exit code 1 (and the reason in JSON with --json).
    #[test]
    fn a_recording_that_fails_ends_at_once_and_says_why() {
        let _one = one_at_a_time();
        let _default = Dispositions::fresh();
        for json in [false, true] {
            let svc = Fake::new(|_, method, _| match method {
                "record.status" => ok(json!({"recording": false, "error": "File too large (os error 27)"})),
                "record.stop" => refused(-32000, "File too large (os error 27): what was recorded is in /x/a.mp4, unfinished", Value::Null),
                _ => recording(method),
            });
            let mut args = vec!["--monitor", "FAKE-1", "--seconds", "600", "--out", "/x/a.mp4"];
            if json {
                args.push("--json");
            }
            let began = Instant::now();
            let (code, out, err) = run(&args, &svc);
            assert!(began.elapsed() < Duration::from_secs(5), "ended at the failure, not at 600 s: {:?}", began.elapsed());
            assert_eq!(code, 1, "{err}");
            let plain = cast_core::text::os_error(libc::EFBIG);
            assert!(err.contains(&plain) && err.contains("/x/a.mp4"), "the reason and where: {err}");
            assert!(!err.contains("os error"), "in plain words: {err}");
            if json {
                let v: Value = serde_json::from_str(out.trim()).unwrap();
                assert!(v["error"].as_str().is_some_and(|e| e.contains(&plain) && !e.contains("os error")), "{out}");
            }
        }
    }

    /// A recording the person stops in the app ends here too, said so: exit code 0, nothing stopped twice.
    #[test]
    fn a_recording_stopped_in_the_app_ends_here_too() {
        let _one = one_at_a_time();
        let _default = Dispositions::fresh();
        let svc = Fake::new(|_, method, _| match method {
            "record.status" => ok(json!({"recording": false})),
            _ => recording(method),
        });
        let (code, _, err) = run(&["--monitor", "FAKE-1", "--seconds", "600", "--out", "/x/a.mp4"], &svc);
        assert_eq!(code, 0, "{err}");
        assert!(err.contains(&trf("The recording was stopped elsewhere (in Kalango Cast): {path}", &[("path", "/x/a.mp4".into())])), "{err}");
        assert_eq!(svc.count("record.stop"), 0);
    }

    /// A terminal that can no longer take what is said (it closed under a job that got no SIGHUP: EIO) does not end the
    /// recording: the lines are dropped and it is finished as asked.
    #[test]
    fn a_closed_terminal_does_not_end_the_recording() {
        let _one = one_at_a_time();
        let _default = Dispositions::fresh();
        for json in [false, true] {
            let closed = Sink { closed: true, ..Sink::default() };
            let svc = Fake::new(|_, method, _| recording(method));
            let mut args = vec!["--monitor", "FAKE-1", "--seconds", "1.05", "--out", "/x/a.mp4"];
            if json {
                args.push("--json");
            }
            let code = run_with(&args, &svc, closed.clone(), closed.clone());
            assert_eq!(code, 0, "json {json}");
            assert_eq!(svc.methods(), ["record.start", "record.status", "record.stop"], "json {json}");
            // the start's line, a status line at 1 s and the end's line (or the JSON summary) were tried
            assert!(closed.tries.load(Ordering::SeqCst) >= if json { 1 } else { 3 }, "json {json}");
        }
    }

    /// With no service there, nothing is recorded and why is said: exit code 1 (there is no other way to record).
    #[test]
    fn with_no_service_nothing_is_recorded() {
        let dir = cast_core::testing::path("kalango-cast-cli-noservice");
        let _ = std::fs::create_dir_all(&dir);
        let socket = dir.join("none.sock");
        let (out, err) = (Sink::default(), Sink::default());
        let (mut o, mut e, s) = (out.clone(), err.clone(), socket.clone());
        let args: Vec<String> = ["--monitor", "FAKE-1", "--seconds", "1"].iter().map(|a| a.to_string()).collect();
        let code =
            std::thread::spawn(move || record(&args, move |_| Ok(Arc::new(Socket(s))), &mut Console { out: &mut o, err: &mut e })).join().unwrap();
        assert_eq!(code, 1);
        assert!(err.text().contains(&not_running(&socket)), "{}", err.text());
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A duration out of range (zero, negative, 1e20, inf, NaN) is refused in words before anything is asked: exit code 2.
    #[test]
    fn a_duration_out_of_range_is_refused_before_anything_starts() {
        let _one = one_at_a_time();
        let _default = Dispositions::fresh();
        for s in ["1e20", "inf", "NaN", "-3", "0", "604801"] {
            let svc = Fake::new(|_, method, _| recording(method));
            let (code, _, err) = run(&["--monitor", "FAKE-1", "--seconds", s, "--out", "/x/a.mp4"], &svc);
            assert_eq!(code, 2, "{s}: {err}");
            assert!(err.contains("604800"), "the range is said: {err}");
            assert!(svc.methods().is_empty(), "{s}: nothing asked");
        }
        assert!(seconds_ok(MAX_SECONDS) && seconds_ok(0.5));
    }

    /// An area too small to show anything (1×1, 0×0, 15 px wide) or past any screen is refused with its reason before
    /// anything is asked (never recorded as the whole monitor).
    #[test]
    fn a_tiny_or_off_screen_area_is_refused_before_anything_starts() {
        let _one = one_at_a_time();
        let _default = Dispositions::fresh();
        for area in ["FAKE-1:0,0,1x1", "FAKE-1:0,0,0x0", "FAKE-1:0,0,15x300", "FAKE-1:70000,0,640x360"] {
            let svc = Fake::new(|_, method, _| recording(method));
            let (code, _, err) = run(&["--area", area, "--seconds", "1", "--out", "/x/a.mp4"], &svc);
            assert_eq!(code, 2, "{area}: {err}");
            assert!(err.contains("16×16") || err.contains(tr("The area is not on the screen")), "{area}: the reason is said: {err}");
            assert!(svc.methods().is_empty(), "{area}: nothing asked");
        }
    }

    /// A wrong command line is said (exit code 2) and asks nothing; `--bus` is the service's own, not `record`'s.
    #[test]
    fn a_wrong_command_line_starts_nothing() {
        let _one = one_at_a_time();
        let _default = Dispositions::fresh();
        for args in [&["--seconds", "x"][..], &["--monitor"], &["--fps", "x"], &["--codec", "vp9"], &["--what"], &["--bus", "unix:path=/x"]] {
            let svc = Fake::new(|_, method, _| recording(method));
            let (code, _, err) = run(args, &svc);
            assert_eq!(code, 2, "{args:?}: {err}");
            assert!(svc.methods().is_empty(), "{args:?}");
        }
    }

    /// `kalango-cast recover` finishes a recording cut short wherever it is (the app's recovery looks only in its
    /// recordings folder) and refuses anything else.
    #[test]
    fn recover_finishes_a_cut_recording_anywhere() {
        let dir = cast_core::testing::path("kalango-cast-cli-recover");
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("fora da pasta.mp4");
        const PARAMS: &[u8] =
            &[0, 0, 0, 1, 0x67, 0x64, 0x00, 0x28, 0xac, 0xd9, 0x40, 0x78, 0x02, 0x27, 0xe5, 0x84, 0, 0, 0, 1, 0x68, 0xeb, 0xe3, 0xcb, 0x22, 0xc0];
        let video = cast_mux::VideoTrack { codec: VideoCodec::H264, width: 640, height: 360, config: cast_mux::avc::avcc(PARAMS).unwrap() };
        let config = cast_mux::Config { video: Some(video), audio: vec![], fragment_ns: 2_000_000_000, sync: false };
        let mut w = cast_mux::Writer::create(&path, &config, false).unwrap();
        for i in 0..150u64 {
            w.write_video(&[0, 0, 0, 5, if i % 60 == 0 { 0x65 } else { 0x41 }, 1, 2, 3, 4], i * 33_333_333, i % 60 == 0).unwrap();
        }
        drop(w);
        let until = Instant::now() + Duration::from_secs(10);
        while cast_mux::being_recorded(&std::fs::File::open(&path).unwrap()) && Instant::now() < until {
            std::thread::sleep(Duration::from_millis(10));
        }
        let said = recover_file(&path).unwrap();
        assert!(said.contains("fora da pasta.mp4"), "{said}");
        assert!(cast_mux::inspect::inspect_file(&path).unwrap().has_mfra, "finished");
        assert!(recover_file(&path).is_err(), "a finished one is refused");
        std::fs::write(dir.join("other.mp4"), b"\0\0\0\x08ftyp").unwrap();
        assert!(recover_file(&dir.join("other.mp4")).is_err(), "another program's file is refused");
        // one of ours with only its header (stopped before its first piece): set aside, and said where
        let empty = dir.join("vazio.mp4");
        drop(cast_mux::Writer::create(&empty, &config, false).unwrap());
        // (the writer's lock goes with it a moment later in a test process with other children: waited for)
        let until = Instant::now() + Duration::from_secs(10);
        while std::fs::File::open(&empty).is_ok_and(|f| cast_mux::being_recorded(&f)) && Instant::now() < until {
            std::thread::sleep(Duration::from_millis(10));
        }
        let said = recover_file(&empty).unwrap();
        let moved = dir.join(".recuperação").join("vazio.mp4.vazio");
        assert_eq!(
            said,
            trf(
                "Nothing was recorded in {path} (it stopped before its first piece): moved to {kept}",
                &[("path", empty.display().to_string()), ("kept", moved.display().to_string())]
            )
        );
        assert!(!empty.exists() && moved.exists(), "set aside, not deleted");
        let _ = std::fs::remove_dir_all(&dir);
    }

    fn v(a: &[&str]) -> Vec<String> {
        a.iter().map(|s| s.to_string()).collect()
    }

    /// The suggested commands put `--` before the quoted name: it is skipped, and a name after it is taken as it is;
    /// before it, an option is never a file, and one the command does not take is said.
    #[test]
    fn an_operand_comes_after_an_optional_double_dash() {
        let one = |a: &[&str]| args_of("inspect", &v(a), &[]).and_then(|a| one_operand("inspect", &a, "missing".into()));
        assert_eq!(one(&["--", "-a.mp4"]), Ok("-a.mp4".into()));
        assert_eq!(one(&["a.mp4"]), Ok("a.mp4".into()));
        assert_eq!(one(&["--"]), Err("missing".into()));
        assert_eq!(one(&[]), Err("missing".into()));
        assert_eq!(one(&["-x.mp4"]), Err(trf("unknown option for {cmd}: {opt}", &[("cmd", "inspect".into()), ("opt", "-x.mp4".into())])));
        assert_eq!(
            one(&["a.mp4", "b.mp4"]),
            Err(trf("too many arguments for {cmd}: {extra}", &[("cmd", "inspect".into()), ("extra", "b.mp4".into())]))
        );
        assert!(wants_help(&v(&["--help"])) && wants_help(&v(&["a.mp4", "-h"])));
        assert!(!wants_help(&v(&["--", "--help"])), "after -- it is a name");
        let a = args_of("approve", &v(&["--socket", "/s", "CODE"]), &["--socket"]).unwrap();
        assert_eq!((a.operands.clone(), a.value("--socket")), (v(&["CODE"]), Some("/s")));
        // the suggested command, with the socket after it (as scripts do)
        let a = args_of("approve", &v(&["--", "-c0de", "--socket", "/s"]), &["--socket"]).unwrap();
        assert_eq!((a.operands.clone(), a.value("--socket")), (v(&["-c0de"]), Some("/s")));
        assert_eq!(args_of("approve", &v(&["CODE", "--socket"]), &["--socket"]), Err(trf("{opt} needs a value", &[("opt", "--socket".into())])));
    }

    /// A wrong `record` line says what is wrong: the option, the value and what it takes; a right one is read.
    #[test]
    fn a_wrong_record_line_says_what_is_wrong() {
        let err = |a: &[&str]| RecordArgs::parse(&v(a)).err().expect("refused");
        assert_eq!(err(&["--fps"]), trf("{opt} needs a value", &[("opt", "--fps".into())]));
        assert_eq!(err(&["--fps", "abc"]), trf("{opt} takes a whole number, not '{value}'", &[("opt", "--fps".into()), ("value", "abc".into())]));
        assert_eq!(err(&["--seconds", "x"]), trf("{opt} takes a number, not '{value}'", &[("opt", "--seconds".into()), ("value", "x".into())]));
        assert_eq!(err(&["--codec", "av1"]), trf("--codec takes h264 or hevc, not '{value}'", &[("value", "av1".into())]));
        assert_eq!(err(&["--encoder", "x264"]), trf("--encoder takes nvenc, vaapi or openh264, not '{value}'", &[("value", "x264".into())]));
        assert!(err(&["--area", "DP-1"]).starts_with("--area"));
        assert_eq!(err(&["--bogus"]), trf("unknown option for {cmd}: {opt}", &[("cmd", "record".into()), ("opt", "--bogus".into())]));
        assert_eq!(err(&["a.mp4"]), trf("record takes no '{value}' (the file goes after --out)", &[("value", "a.mp4".into())]));
        // a control character typed is shown, never sent to the terminal as it is
        assert!(!err(&["--fps", "1\u{1b}[2J"]).contains('\u{1b}'));
        let a = RecordArgs::parse(&v(&["--window", "7", "--fps", "30", "--seconds", "2.5", "--no-mic", "--json"])).expect("a right line");
        assert_eq!((a.fps, a.seconds, a.json), (30, 2.5, true));
        assert!(matches!(a.source, Some(Source::Window { id: 7 })));
    }

    /// The help lists every command, and each command's help every option it reads.
    #[test]
    fn the_help_lists_every_command_and_option() {
        let commands = ["record", "approve", "rpc", "sources", "caps", "inspect", "recover", "openh264"];
        for c in commands {
            assert!(help().contains(&format!("  {c} ")), "{c} missing from the help");
            assert!(help_of(c).is_some_and(|h| h.contains(&format!("kalango-cast {c}"))), "{c} has its own help");
        }
        assert!(help_of("bogus").is_none());
        // every option `record` reads is in its help (the options are the match arms of its parser)
        let source = include_str!("kalango-cast.rs");
        let parser = &source[source.find("fn parse(args: &[String])").unwrap()..source.find("fn start_params").unwrap()];
        let read: Vec<&str> = parser.split('"').filter(|s| s.starts_with("--") && s.len() > 2 && !s.contains(' ')).collect();
        assert!(read.len() >= 17, "{read:?}");
        for o in read {
            assert!(help_of("record").unwrap().contains(o), "{o} missing from record's help");
        }
        for (c, o) in [("approve", "--socket"), ("rpc", "--socket"), ("sources", "--bus")] {
            assert!(help_of(c).unwrap().contains(o), "{o} missing from {c}'s help");
        }
    }

    /// `inspect` of anything but an MP4 is an error (a folder, an empty file, a text file, nothing there); of a
    /// recording, its tracks.
    #[test]
    fn inspect_refuses_what_is_not_an_mp4() {
        let dir = cast_core::testing::path("kalango-cast-cli-inspect");
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let text = dir.join("txt.mp4");
        std::fs::write(&text, b"hello\n").unwrap();
        let empty = dir.join("vazio.mp4");
        std::fs::write(&empty, b"").unwrap();
        let name = |p: &Path| p.display().to_string();
        assert_eq!(inspect_lines(&text), Err(trf("{path} is not an MP4 video", &[("path", name(&text))])));
        assert_eq!(inspect_lines(&dir), Err(trf("{path} is a folder, not a video file", &[("path", name(&dir))])));
        assert_eq!(inspect_lines(&empty), Err(trf("{path} is empty", &[("path", name(&empty))])));
        assert!(inspect_lines(&dir.join("nada.mp4")).is_err());
        // a file with an MP4's start is one (even torn)
        let mp4 = dir.join("a.mp4");
        std::fs::write(&mp4, [&[0, 0, 0, 16][..], b"ftypisom", &[0, 0, 2, 0]].concat()).unwrap();
        assert!(inspect_lines(&mp4).is_ok_and(|l| l.last().is_some_and(|t| t.contains("mfra"))));
        let _ = std::fs::remove_dir_all(&dir);
    }
}
