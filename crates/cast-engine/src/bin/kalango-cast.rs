//! kalango-cast: Kalango Cast from the command line.
//!
//! ```text
//! kalango-cast record [--monitor CONECTOR | --window ID | --area CONECTOR:X,Y,LxA] [--seconds N] [--out ARQUIVO]
//!                     [--encoder nvenc|openh264] [--codec h264|hevc] [--fps N] [--bitrate KBIT]
//!                     [--no-desktop] [--no-mic] [--desktop-sink NOME] [--mic-source NOME] [--no-cursor]
//!                     [--bus ENDEREÇO] [--overwrite] [--json]
//! kalango-cast sources [--bus ENDEREÇO]
//! kalango-cast caps
//! kalango-cast inspect ARQUIVO
//! kalango-cast recover ARQUIVO
//! kalango-cast openh264 download
//! kalango-cast rpc MÉTODO [JSON] [--socket CAMINHO]
//! kalango-cast approve CÓDIGO [--socket CAMINHO]
//! ```
//! `record` runs the engine in this process (Ctrl+C stops early); `rpc` talks to kalango-castd. `rpc record.start`
//! held for the person's approval waits for it in this process and asks again by itself (the request's id never has to
//! be typed).

use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::{mpsc, Arc, Mutex};
use std::time::{Duration, Instant};

use cast_core::{tr, trf, EncoderKind, Source, VideoCodec};
use cast_engine::recorder::{AudioChoice, FailNotify, RecordOptions, Recorder, Starting};
use cast_engine::Status;
use cast_mux::inspect::Inspection;
use cast_mux::Summary;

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

/// A recording that started, as `record` drives it: published (the person's from now on) or undone (a start
/// interrupted meanwhile); then stopped (the file is finished), or undone too when a signal came before its first frame.
trait Recording: Sized {
    fn publish(&self);
    fn cancel(self);
    fn status(&self) -> Status;
    fn stop(self) -> Result<(Summary, Status), String>;
}

impl Recording for Recorder {
    fn publish(&self) {
        Recorder::publish(self)
    }
    fn cancel(self) {
        Recorder::cancel(self)
    }
    fn status(&self) -> Status {
        Recorder::status(self)
    }
    fn stop(self) -> Result<(Summary, Status), String> {
        Recorder::stop(self)
    }
}

/// A search for the first monitor (its connector), to run on a thread of its own: a compositor may never answer.
type Search = Box<dyn FnOnce() -> Result<String, String> + Send>;

/// What `record` asks of the world (the tests stand in for it): the compositor's first monitor, the start of a
/// recording, and what a finished file holds.
trait World {
    type Rec: Recording + Send + 'static;
    type Starting: Begin<Rec = Self::Rec> + Send + 'static;
    fn first_monitor(&self, bus: Option<String>) -> Search;
    /// The quick part of a start, on this thread: the checks and the file opened.
    fn prepare(&self, o: RecordOptions) -> Result<Self::Starting, String>;
    fn inspect(&self, path: &Path) -> Option<Inspection>;
}

/// A start whose file is open; its slow part (the encoder, the compositor, which may never answer) runs on a thread of
/// its own while the signals are watched.
trait Begin {
    type Rec;
    /// What undoes the start's file (a start abandoned midway: a signal came while the compositor did not answer).
    fn undoer(&self) -> Box<dyn FnOnce() + Send>;
    /// `failed` is called when the recording fails later (the disk: full, or a file too large).
    fn start(self, failed: FailNotify) -> Result<Self::Rec, String>;
}

impl Begin for Starting {
    type Rec = Recorder;
    fn undoer(&self) -> Box<dyn FnOnce() + Send> {
        Box::new(Starting::undoer(self))
    }
    fn start(self, failed: FailNotify) -> Result<Recorder, String> {
        Starting::start(self, failed).map_err(|e| e.message)
    }
}

/// The real world: the compositor on the session bus (or `--bus`) and the engine.
struct Engine;

impl World for Engine {
    type Rec = Recorder;
    type Starting = Starting;
    fn first_monitor(&self, bus: Option<String>) -> Search {
        Box::new(move || {
            let cast = cast_capture::ScreenCast::connect(bus.as_deref()).map_err(|e| e.to_string())?;
            let sources = cast.sources().map_err(|e| e.to_string())?;
            sources.monitors.into_iter().next().map(|m| m.connector).ok_or_else(|| tr("No monitor to record").to_string())
        })
    }
    fn prepare(&self, o: RecordOptions) -> Result<Starting, String> {
        Recorder::prepare(o).map_err(|e| e.message)
    }
    fn inspect(&self, path: &Path) -> Option<Inspection> {
        cast_mux::inspect::inspect_file(path).ok()
    }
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

    fn answer(&mut self, v: &serde_json::Value) {
        // (what it says of a failure in plain words: never "os error N")
        let v = match v {
            serde_json::Value::Object(o) => serde_json::Value::Object(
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

    /// A start that was cancelled (a signal before it was the person's): said so, also in JSON; exit code 1.
    fn cancelled(&mut self, json: bool) -> i32 {
        if json {
            self.answer(&serde_json::json!({"cancelled": true}));
        }
        self.failed(tr("The start was cancelled"))
    }
}

/// After the start: undone when it was interrupted meanwhile (None), the person's otherwise.
fn begin<R: Recording>(rec: R, interrupted: bool) -> Option<R> {
    if interrupted {
        rec.cancel();
        return None;
    }
    rec.publish();
    Some(rec)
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

/// After the start: undone when one of the held signals came meanwhile, the person's otherwise.
fn after_start<R: Recording>(rec: R, set: &libc::sigset_t) -> Option<R> {
    begin(rec, pending(set))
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

/// How the search for the first monitor ended.
enum Found {
    Monitor(String),
    Failed(String),
    /// One of the held signals came first: nothing was started.
    Interrupted,
}

/// Starts `work` on a thread of its own (it holds the signals too: started after them); its answer comes on the channel.
fn spawn_work<T: Send + 'static>(work: impl FnOnce() -> T + Send + 'static) -> mpsc::Receiver<T> {
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || {
        let _ = tx.send(work());
    });
    rx
}

/// Starts `search` on a thread of its own.
fn spawn_search(search: Search) -> mpsc::Receiver<Result<String, String>> {
    spawn_work(search)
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
/// compositor never answers.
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

/// Waits for the search while watching the held signals.
fn wait_for_search(rx: &mpsc::Receiver<Result<String, String>>, set: &libc::sigset_t) -> Found {
    match wait_watching(rx, set) {
        Waited::Done(Ok(connector)) => Found::Monitor(connector),
        Waited::Done(Err(e)) => Found::Failed(e),
        Waited::Gone => Found::Failed(tr("No monitor to record").to_string()),
        Waited::Interrupted => Found::Interrupted,
    }
}

/// A signal this soon after the start, before its first frame, cancels it: nothing was recorded yet (the old recording
/// stays, nothing is left beside it). Later, a recording with no frame (a broken stream) is stopped and keeps what it
/// has, as any stop does.
const FIRST_FRAME_WAIT: Duration = Duration::from_secs(2);

/// The longest recording `--seconds` asks for (7 days): a larger number (or not a number: inf, NaN) is refused before
/// anything starts, never a panic in the middle of a recording.
const MAX_SECONDS: f64 = 7.0 * 24.0 * 3600.0;

/// Whether `--seconds` is a duration the recording can take.
fn seconds_ok(s: f64) -> bool {
    s.is_finite() && s > 0.0 && s <= MAX_SECONDS
}

/// How often the recording's wait looks at its failure (a full disk is said within this, not at the end).
const TICK: Duration = Duration::from_millis(100);

/// Whether a signal that came `at` after the start, with `frames` recorded, cancels the start.
fn before_first_frame(frames: u64, at: Duration) -> bool {
    frames == 0 && at < FIRST_FRAME_WAIT
}

/// `record`'s command line.
struct RecordArgs {
    source: Option<Source>,
    seconds: f64,
    out: Option<PathBuf>,
    encoder: Option<EncoderKind>,
    codec: VideoCodec,
    fps: u32,
    bitrate: u32,
    desktop: Option<AudioChoice>,
    mic: Option<AudioChoice>,
    bus: Option<String>,
    json: bool,
    cursor: bool,
    overwrite: bool,
}

impl RecordArgs {
    /// None: a wrong command line.
    fn parse(args: &[String]) -> Option<RecordArgs> {
        let mut a = RecordArgs {
            source: None,
            seconds: 10.0,
            out: None,
            encoder: None,
            codec: VideoCodec::H264,
            fps: 60,
            bitrate: 0,
            desktop: Some(AudioChoice::Default),
            mic: Some(AudioChoice::Default),
            bus: None,
            json: false,
            cursor: true,
            overwrite: false,
        };
        let mut it = args.iter();
        while let Some(arg) = it.next() {
            let mut val = || it.next().cloned();
            match arg.as_str() {
                "--monitor" => a.source = Some(Source::Monitor { connector: val()? }),
                "--window" => a.source = Some(Source::Window { id: val()?.parse().ok()? }),
                "--area" => a.source = Some(parse_area(&val()?)?),
                // any number here; its range is checked after (said in words, before anything starts)
                "--seconds" => a.seconds = val()?.parse().ok()?,
                "--out" => a.out = Some(PathBuf::from(val()?)),
                "--encoder" => a.encoder = Some(EncoderKind::parse(&val()?)?),
                "--codec" => {
                    a.codec = match val()?.as_str() {
                        "h264" => VideoCodec::H264,
                        "hevc" | "h265" => VideoCodec::Hevc,
                        _ => return None,
                    }
                }
                "--fps" => a.fps = val()?.parse().ok()?,
                "--bitrate" => a.bitrate = val()?.parse().ok()?,
                "--no-desktop" => a.desktop = Some(AudioChoice::Off),
                "--no-mic" => a.mic = Some(AudioChoice::Off),
                "--desktop-sink" => a.desktop = Some(AudioChoice::Named(val()?)),
                "--mic-source" => a.mic = Some(AudioChoice::Named(val()?)),
                "--no-cursor" => a.cursor = false,
                "--overwrite" => a.overwrite = true,
                "--bus" => a.bus = Some(val()?),
                "--json" => a.json = true,
                _ => return None,
            }
        }
        Some(a)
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
        said.push_str(&trf(" · its torn end ({bytes} bytes) kept in {kept}", &[("bytes", r.cut_bytes.to_string()), ("kept", shown(k))]));
    }
    Ok(said)
}

/// A command's one operand, after an optional `--` (the suggested commands put one before a quoted name, so a name that
/// starts with `-` is never read as an option).
fn operand(rest: &[String]) -> Option<&String> {
    match rest.first().map(String::as_str) {
        Some("--") => rest.get(1),
        // an option is never taken for a file or a code (a name starting with "-" goes after "--")
        Some(o) if o.starts_with('-') => None,
        _ => rest.first(),
    }
}

/// Whether the command was asked for its help (`--help` or `-h` before any `--`).
fn wants_help(rest: &[String]) -> bool {
    rest.iter().take_while(|a| *a != "--").any(|a| a == "--help" || a == "-h")
}

fn usage_line() -> &'static str {
    tr("usage: kalango-cast record|recover|sources|caps|inspect|openh264|rpc …  (see the source's header or the README)")
}

fn usage() -> ! {
    say!("{}", usage_line());
    std::process::exit(2)
}

fn fail(msg: impl std::fmt::Display) -> ! {
    say!("kalango-cast: {msg}");
    std::process::exit(1)
}

fn parse_area(s: &str) -> Option<Source> {
    let (connector, rect) = s.rsplit_once(':')?;
    let (xy, wh) = rect.split_once(',').and_then(|(x, rest)| rest.split_once(',').map(|(y, wh)| ((x, y), wh)))?;
    let (w, h) = wh.split_once('x')?;
    Some(Source::Area { connector: connector.into(), x: xy.0.parse().ok()?, y: xy.1.parse().ok()?, width: w.parse().ok()?, height: h.parse().ok()? })
}

/// `kalango-cast record`: its exit code (0 recorded; 1 failed, or cancelled before anything was recorded; 2 a wrong
/// command line).
fn record<W: World>(args: &[String], world: &W, con: &mut Console) -> i32 {
    // Ctrl+C, SIGTERM and SIGHUP (the terminal closing) end the recording cleanly (the file is finished, not cut). Held
    // from the very start, before any thread exists (zbus starts its own on the first look at the sources): a thread
    // that did not hold them would take one and the process would die with the file unfinished.
    let set = hold_signals();
    let Some(a) = RecordArgs::parse(args) else {
        con.say(usage_line());
        return 2;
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
    // with no source given, the first monitor: asked on a thread of its own, so a signal ends the wait at once even
    // when the compositor never answers
    let search = a.source.is_none().then(|| spawn_search(world.first_monitor(a.bus.clone())));
    let source = match (a.source, search) {
        (Some(s), _) => s,
        (None, Some(rx)) => match wait_for_search(&rx, &set) {
            Found::Monitor(connector) => Source::Monitor { connector },
            Found::Failed(e) => return con.failed(e),
            Found::Interrupted => return con.cancelled(a.json),
        },
        (None, None) => return con.failed(tr("No monitor to record")),
    };
    // a signal that came meanwhile (as the search answered): nothing is started
    if pending(&set) {
        return con.cancelled(a.json);
    }
    let out = a.out.unwrap_or_else(|| PathBuf::from(format!("kalango-cast-{}.mp4", std::process::id())));
    let out = if out.is_absolute() { out } else { std::env::current_dir().unwrap_or_default().join(out) };
    let mut o = RecordOptions::new(source, out.clone());
    o.overwrite = a.overwrite;
    o.encoder = a.encoder;
    o.codec = a.codec;
    o.fps = a.fps;
    o.bitrate_kbps = a.bitrate;
    o.desktop_audio = a.desktop;
    o.mic = a.mic;
    o.dbus_address = a.bus;
    o.cursor = a.cursor;
    // the person named the window here, on their own command line: it is held to the app that has it when it starts
    o.window_named_here = true;
    o.normalize();

    // a recording that fails (the disk is full, the file too large) says so at once: the wait below looks every tick
    let failure: Arc<Mutex<Option<String>>> = Arc::default();
    let notify: FailNotify = {
        let failure = failure.clone();
        Arc::new(move |e| {
            failure.lock().unwrap_or_else(|p| p.into_inner()).get_or_insert(e);
        })
    };
    // the file is opened here; the slow rest of the start (the encoder, the compositor, which may never answer) runs on
    // a thread of its own while the signals are watched: one cancels the start at once, its file undone
    let starting = match world.prepare(o) {
        Ok(s) => s,
        Err(e) => return con.failed(e),
    };
    let undo = starting.undoer();
    let started = spawn_work(move || starting.start(notify));
    let rec = match wait_watching(&started, &set) {
        Waited::Done(Ok(r)) => r,
        Waited::Done(Err(e)) => return con.failed(e),
        Waited::Gone => return con.failed(tr("The start failed unexpectedly")),
        Waited::Interrupted => {
            // the start may have ended just now: undone as one (its capture stopped); otherwise its file goes and the
            // process leaves the compositor's call behind
            match started.try_recv() {
                Ok(Ok(rec)) => rec.cancel(),
                _ => undo(),
            }
            return con.cancelled(a.json);
        }
    };
    // Ctrl+C, SIGTERM or the terminal closing while it was starting (the signals are held meanwhile): the start is
    // undone, never in the old recording's place; otherwise the person's, and its replacement (if any) may take the old
    // one's place
    let Some(rec) = after_start(rec, &set) else {
        return con.cancelled(a.json);
    };
    let s = rec.status();
    if !a.json {
        con.say(trf(
            "Recording {w}×{h} with {encoder} ({device}{zc}) to {path}",
            &[
                ("w", s.width.to_string()),
                ("h", s.height.to_string()),
                ("encoder", s.encoder.clone()),
                ("device", s.device.clone()),
                ("zc", if s.zero_copy { format!(", {}", tr("zero-copy")) } else { String::new() }),
                ("path", s.path.clone()),
            ],
        ));
    }
    let start = Instant::now();
    let mut interrupted = None;
    let mut failed = None;
    let mut next_line = Duration::from_secs(1);
    loop {
        let left = a.seconds - start.elapsed().as_secs_f64();
        if left <= 0.0 {
            break;
        }
        if take_signal(&set, Duration::from_secs_f64(left).min(TICK)).is_some() {
            interrupted = Some(start.elapsed());
            break;
        }
        if let Some(why) = failure.lock().unwrap_or_else(|p| p.into_inner()).take() {
            failed = Some(why);
            break;
        }
        if !a.json && start.elapsed() >= next_line {
            next_line += Duration::from_secs(1);
            let s = rec.status();
            con.say(trf(
                "{t} s · {fps} fps · {frames} frames · {dropped} dropped · encode {enc} ms · latency {lat} ms · {kbps} kbit/s · CPU {cpu} %",
                &[
                    ("t", format!("{:.0}", s.duration_s)),
                    ("fps", format!("{:.1}", s.fps)),
                    ("frames", s.frames.to_string()),
                    ("dropped", s.dropped.to_string()),
                    ("enc", format!("{:.2}", s.encode_ms_avg)),
                    ("lat", format!("{:.1}", s.latency_ms_avg)),
                    ("kbps", format!("{:.0}", s.bitrate_kbps)),
                    ("cpu", format!("{:.1}", s.cpu_percent)),
                ],
            ));
        }
    }
    // the recording failed (the disk is full, the file too large): it ends now, not when the time is up; the stop keeps
    // what was recorded and says where (a file left unfinished is finished by the recovery)
    if let Some(why) = failed {
        let said = match rec.stop() {
            Ok(_) => why,
            Err(e) => e,
        };
        if a.json {
            con.answer(&serde_json::json!({"error": said, "path": out}));
        }
        return con.failed(said);
    }
    // a signal right after the start, before its first frame: a start cancelled like one under way (exit code 1, the old
    // recording intact, nothing left beside it), not a recording with nothing in it
    if interrupted.is_some_and(|at| before_first_frame(rec.status().frames, at)) {
        rec.cancel();
        return con.cancelled(a.json);
    }
    let (summary, status) = match rec.stop() {
        Ok(x) => x,
        Err(e) => return con.failed(e),
    };
    let inspection = world.inspect(&out);
    if a.json {
        let audio: Vec<_> = inspection
            .iter()
            .flat_map(|i| i.audio())
            .map(|a| serde_json::json!({"name": a.name, "packets": a.samples, "start_s": a.start_s(), "duration_s": a.duration_s()}))
            .collect();
        let video = inspection
            .as_ref()
            .and_then(|i| i.video())
            .map(|v| serde_json::json!({"frames": v.samples, "keyframes": v.sync_samples, "start_s": v.start_s(), "duration_s": v.duration_s()}));
        con.answer(&serde_json::json!({
            "path": out,
            "duration_s": summary.duration_ns as f64 / 1e9,
            "bytes": summary.bytes,
            "fragments": summary.fragments,
            "video": video,
            "audio": audio,
            "status": status,
        }));
        return 0;
    }
    con.say(trf(
        "Done: {path} · {dur} s · {frames} frames · {dropped} dropped · {mb} MB · {frags} fragments · encode {enc} ms (max {encmax}) · latency {lat} ms (max {latmax}) · CPU {cpu} % · RSS {rss} MB",
        &[
            ("path", out.display().to_string()),
            ("dur", format!("{:.2}", summary.duration_ns as f64 / 1e9)),
            ("frames", summary.video_frames.to_string()),
            ("dropped", status.dropped.to_string()),
            ("mb", format!("{:.1}", summary.bytes as f64 / 1e6)),
            ("frags", summary.fragments.to_string()),
            ("enc", format!("{:.2}", status.encode_ms_avg)),
            ("encmax", format!("{:.2}", status.encode_ms_max)),
            ("lat", format!("{:.1}", status.latency_ms_avg)),
            ("latmax", format!("{:.1}", status.latency_ms_max)),
            ("cpu", format!("{:.1}", status.cpu_percent)),
            ("rss", format!("{:.0}", status.rss_mb)),
        ],
    ));
    if let Some(i) = inspection {
        for a in i.audio() {
            con.say(format_args!("  {} · {} × 20 ms · {:.2}–{:.2} s", a.name, a.samples, a.start_s(), a.end_s()));
        }
    }
    0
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
    let args: Vec<String> = std::env::args().skip(1).collect();
    let Some(cmd) = args.first() else { usage() };
    let rest = &args[1..];
    if cmd == "--help" || cmd == "-h" || wants_help(rest) {
        put!("{}", usage_line());
        std::process::exit(0);
    }
    match cmd.as_str() {
        "record" => {
            let code = record(rest, &Engine, &mut Console { out: &mut std::io::stdout(), err: &mut std::io::stderr() });
            std::process::exit(code)
        }
        "sources" => {
            let bus = rest.iter().position(|a| a == "--bus").and_then(|i| rest.get(i + 1)).cloned();
            let cast = cast_capture::ScreenCast::connect(bus.as_deref()).unwrap_or_else(|e| fail(e));
            let s = cast.sources().unwrap_or_else(|e| fail(e));
            put!("{}", serde_json::to_string_pretty(&s).unwrap_or_default());
        }
        "caps" => put!("{}", serde_json::to_string_pretty(&cast_encode::probe()).unwrap_or_default()),
        "recover" => {
            let path = operand(rest).unwrap_or_else(|| usage());
            match recover_file(std::path::Path::new(path)) {
                Ok(said) => say!("{said}"),
                Err(e) => fail(e),
            }
        }
        "inspect" => {
            let path = rest.first().unwrap_or_else(|| usage());
            let i = cast_mux::inspect::inspect_file(std::path::Path::new(path)).unwrap_or_else(|e| fail(e));
            for t in &i.tracks {
                put!("{} {} {} · {} · {:.3}–{:.3} s", t.id, t.handler, t.codec, t.samples, t.start_s(), t.end_s());
            }
            put!("{} {} · mfra {} · tail {}", i.fragments, tr("fragments"), i.has_mfra, i.tail_bytes);
        }
        "openh264" if rest.first().map(String::as_str) == Some("download") => {
            let dir = cast_encode::openh264::download::cache_dir().unwrap_or_else(|| fail("HOME"));
            say!("{}", tr("Downloading OpenH264 from Cisco (openh264.org); Cisco licenses the H.264 patents for its binary."));
            match cast_encode::openh264::download::fetch(&dir) {
                Ok(p) => say!("{}: {}", tr("Verified and installed"), p.display()),
                Err(e) => fail(e),
            }
        }
        "approve" => {
            let token = operand(rest).unwrap_or_else(|| usage());
            let socket = rest
                .iter()
                .position(|a| a == "--socket")
                .and_then(|i| rest.get(i + 1))
                .map(PathBuf::from)
                .or_else(cast_engine::rpc::default_socket)
                .unwrap_or_else(|| fail(tr("XDG_RUNTIME_DIR is not set: pass --socket")));
            match cast_engine::rpc::request(&socket, "consent.approve", serde_json::json!({"token": token})) {
                Ok(v) if v.get("error").is_none() => {
                    say!("{}", tr("Approved: the program that asked can start the held recording now (a waiting kalango-cast rpc record.start does it by itself)"))
                }
                Ok(v) => fail(v["error"]["message"].as_str().unwrap_or("error")),
                Err(e) => fail(format!("{}: {e}", socket.display())),
            }
        }
        "rpc" => {
            let method = rest.first().unwrap_or_else(|| usage());
            let params = rest
                .get(1)
                .filter(|a| !a.starts_with("--"))
                .map(|p| serde_json::from_str(p).unwrap_or_else(|e| fail(e)))
                .unwrap_or(serde_json::json!({}));
            let socket = rest
                .iter()
                .position(|a| a == "--socket")
                .and_then(|i| rest.get(i + 1))
                .map(PathBuf::from)
                .or_else(cast_engine::rpc::default_socket)
                .unwrap_or_else(|| fail(tr("XDG_RUNTIME_DIR is not set: pass --socket")));
            match cast_engine::rpc::request(&socket, method, params.clone()) {
                Ok(v) => {
                    let v = if method == "record.start" { wait_for_approval(&socket, params, v) } else { v };
                    put!("{}", serde_json::to_string_pretty(&v).unwrap_or_default());
                    // a start the person did not allow: said in words (each case its own), and not a success
                    if let Some(why) = (method == "record.start").then(|| not_allowed(&v)).flatten() {
                        fail(why);
                    }
                }
                Err(e) => fail(format!("{}: {e}", socket.display())),
            }
        }
        _ => usage(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::{Arc, Mutex, MutexGuard};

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

    /// Raises `sig` at this very thread (held: it waits; ignored: it is dropped).
    fn raise(sig: libc::c_int) {
        // SAFETY: a signal at the calling thread, alive; every caller holds it or has it ignored
        unsafe { libc::pthread_kill(libc::pthread_self(), sig) };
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

    /// Whether this thread holds every ending signal.
    fn holds_them() -> bool {
        ALL.iter().all(|&s| held_here(s))
    }

    type Log = Arc<Mutex<Vec<&'static str>>>;

    /// A recording that is not real: says what was done to it; a signal can be raised at its thread when it is published.
    struct FakeRec {
        log: Log,
        frames: u64,
        on_publish: Option<libc::c_int>,
        /// What its stop says after the recording failed (where what was recorded is).
        stop_error: Option<String>,
    }

    impl Recording for FakeRec {
        fn publish(&self) {
            self.log.lock().unwrap().push("publish");
            if let Some(sig) = self.on_publish {
                raise(sig);
            }
        }
        fn cancel(self) {
            self.log.lock().unwrap().push("cancel");
        }
        fn status(&self) -> Status {
            Status { recording: true, frames: self.frames, path: "/x/a.mp4".into(), ..Status::default() }
        }
        fn stop(self) -> Result<(Summary, Status), String> {
            self.log.lock().unwrap().push("stop");
            match self.stop_error {
                Some(e) => Err(e),
                None => Ok((Summary { video_frames: self.frames, ..Summary::default() }, Status::default())),
            }
        }
    }

    /// The search a test gives, with the recording's thread (to raise a signal at it while it waits).
    type FakeSearch = Box<dyn FnOnce(libc::pthread_t) -> Result<String, String> + Send>;

    /// A world that is not real: no compositor, no engine; signals can be raised during the start or right after it.
    #[derive(Default)]
    struct FakeWorld {
        log: Log,
        frames: u64,
        on_start: Option<libc::c_int>,
        on_publish: Option<libc::c_int>,
        search: Mutex<Option<FakeSearch>>,
        /// The recording fails this long after its start (the disk), as the engine tells it: from another thread.
        fails_after: Option<Duration>,
        /// The start never ends (the compositor never answers CreateSession).
        hang: bool,
    }

    /// A start under way in the fake world: its slow part on the start's thread, as the engine's.
    struct FakeStarting {
        log: Log,
        frames: u64,
        /// Raised at the recording's thread (as a terminal's signal reaches the process) during the slow part.
        on_start: Option<libc::c_int>,
        on_publish: Option<libc::c_int>,
        fails_after: Option<Duration>,
        hang: bool,
        caller: libc::pthread_t,
    }

    impl Begin for FakeStarting {
        type Rec = FakeRec;
        fn undoer(&self) -> Box<dyn FnOnce() + Send> {
            let log = self.log.clone();
            Box::new(move || log.lock().unwrap().push("undo"))
        }
        fn start(self, failed: FailNotify) -> Result<FakeRec, String> {
            self.log.lock().unwrap().push("start");
            if let Some(sig) = self.on_start {
                // SAFETY: the recording's thread is alive: it waits for this start
                unsafe { libc::pthread_kill(self.caller, sig) };
            }
            if self.hang {
                // the compositor never answers
                loop {
                    std::thread::park();
                }
            }
            if let Some(after) = self.fails_after {
                std::thread::spawn(move || {
                    std::thread::sleep(after);
                    failed("File too large (os error 27)".into());
                });
            }
            let stop_error = self.fails_after.map(|_| "File too large (os error 27): what was recorded is in /x/a.mp4, unfinished".to_string());
            Ok(FakeRec { log: self.log.clone(), frames: self.frames, on_publish: self.on_publish, stop_error })
        }
    }

    impl World for FakeWorld {
        type Rec = FakeRec;
        type Starting = FakeStarting;
        fn first_monitor(&self, _bus: Option<String>) -> Search {
            self.log.lock().unwrap().push("search");
            // SAFETY: the calling thread's id (the recording's), alive while it waits for the search
            let caller = unsafe { libc::pthread_self() };
            let search = self.search.lock().unwrap().take();
            Box::new(move || search.map_or_else(|| Ok("FAKE-1".to_string()), |f| f(caller)))
        }
        fn prepare(&self, _o: RecordOptions) -> Result<FakeStarting, String> {
            Ok(FakeStarting {
                log: self.log.clone(),
                frames: self.frames,
                on_start: self.on_start,
                on_publish: self.on_publish,
                fails_after: self.fails_after,
                hang: self.hang,
                // SAFETY: the calling thread's id (the recording's), alive while it waits for the start
                caller: unsafe { libc::pthread_self() },
            })
        }
        fn inspect(&self, _path: &Path) -> Option<Inspection> {
            None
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

    /// Runs `record` on a thread of its own (the signals it holds are its own), with a watchdog: its exit code.
    fn run_with(args: &[&str], world: FakeWorld, out: Sink, err: Sink) -> i32 {
        let args: Vec<String> = args.iter().map(|a| a.to_string()).collect();
        let (tx, rx) = mpsc::channel();
        std::thread::spawn(move || {
            let (mut out, mut err) = (out, err);
            let _ = tx.send(record(&args, &world, &mut Console { out: &mut out, err: &mut err }));
        });
        match rx.recv_timeout(Duration::from_secs(30)) {
            Ok(code) => code,
            Err(mpsc::RecvTimeoutError::Timeout) => panic!("record did not end in 30 s (a held signal ends it at once)"),
            Err(mpsc::RecvTimeoutError::Disconnected) => panic!("record panicked"),
        }
    }

    /// The same, with what it said on stdout and stderr.
    fn run(args: &[&str], world: FakeWorld) -> (i32, String, String) {
        let (out, err) = (Sink::default(), Sink::default());
        let code = run_with(args, world, out.clone(), err.clone());
        (code, out.text(), err.text())
    }

    const CANCELLED_JSON: &str = r#"{"cancelled":true}"#;

    /// A start interrupted while it was under way is undone (never published, so never in the old one's place); one
    /// that was not is published.
    #[test]
    fn an_interrupted_start_is_undone() {
        let log = Log::default();
        let rec = || FakeRec { log: log.clone(), frames: 0, on_publish: None, stop_error: None };
        assert!(begin(rec(), true).is_none());
        assert_eq!(*log.lock().unwrap(), ["cancel"]);
        log.lock().unwrap().clear();
        assert!(begin(rec(), false).is_some());
        assert_eq!(*log.lock().unwrap(), ["publish"]);
    }

    /// Each held signal (Ctrl+C, SIGTERM, the terminal closing) that came during the start undoes it; a thread started
    /// after the signals were held holds them too.
    #[test]
    fn a_signal_during_the_start_undoes_it() {
        let _one = one_at_a_time();
        let _default = Dispositions::fresh();
        std::thread::spawn(|| {
            let set = hold_signals();
            let log = Log::default();
            for sig in ALL {
                assert!(held_here(sig), "signal {sig} is held");
                log.lock().unwrap().clear();
                raise(sig);
                assert!(after_start(FakeRec { log: log.clone(), frames: 0, on_publish: None, stop_error: None }, &set).is_none(), "signal {sig}");
                assert_eq!(*log.lock().unwrap(), ["cancel"]);
                assert_eq!(take_signal(&set, Duration::ZERO), Some(sig), "it was held, and is taken now");
            }
            log.lock().unwrap().clear();
            assert!(after_start(FakeRec { log: log.clone(), frames: 0, on_publish: None, stop_error: None }, &set).is_some(), "no signal: published");
            assert!(std::thread::spawn(holds_them).join().unwrap(), "later threads hold the signals");
        })
        .join()
        .unwrap();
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

    /// A signal that whoever started us ignores (nohup's SIGHUP; the SIGINT of a job a script put in the background) is
    /// not held: it stays ignored, and a recording that gets it right after the start (no frame yet: held, it would
    /// cancel it) goes on to its end.
    #[test]
    fn a_signal_the_parent_ignores_stays_ignored() {
        let _one = one_at_a_time();
        for ignored in [libc::SIGHUP, libc::SIGINT, libc::SIGTERM] {
            let _nohup = Dispositions::set(|sig| if sig == ignored { libc::SIG_IGN } else { libc::SIG_DFL });
            std::thread::spawn(move || {
                let set = hold_signals();
                for sig in ALL {
                    // SAFETY: reads the initialized set
                    let held = unsafe { libc::sigismember(&set, sig) } == 1;
                    assert_eq!(held, sig != ignored, "signal {sig} with {ignored} ignored");
                }
            })
            .join()
            .unwrap();
            let world = FakeWorld { on_publish: Some(ignored), ..FakeWorld::default() };
            let log = world.log.clone();
            let (code, out, err) = run(&["--monitor", "FAKE-1", "--seconds", "0.3", "--out", "/x/a.mp4", "--json"], world);
            assert_eq!(code, 0, "signal {ignored} ignored: {err}");
            assert!(out.contains(r#""duration_s""#), "the recording's summary: {out}");
            assert_eq!(*log.lock().unwrap(), ["start", "publish", "stop"], "signal {ignored} ignored");
        }
    }

    /// Each signal during the start undoes it and says so, in JSON too ({"cancelled": true}): exit code 1.
    #[test]
    fn a_start_interrupted_by_each_signal_says_it_was_cancelled() {
        let _one = one_at_a_time();
        let _default = Dispositions::fresh();
        for sig in ALL {
            let world = FakeWorld { on_start: Some(sig), frames: 5, ..FakeWorld::default() };
            let log = world.log.clone();
            let (code, out, err) = run(&["--monitor", "FAKE-1", "--seconds", "600", "--out", "/x/a.mp4", "--json"], world);
            assert_eq!(code, 1, "signal {sig}: {err}");
            assert_eq!(out.trim(), CANCELLED_JSON, "signal {sig}");
            assert!(err.contains(tr("The start was cancelled")), "{err}");
            // undone as a start (its capture stopped), or, when the signal is taken in the instant the start ends, its
            // file undone
            let log = log.lock().unwrap().clone();
            assert!(log == ["start", "cancel"] || log == ["start", "undo"], "signal {sig}: {log:?}");
        }
    }

    /// Each signal ends a recording under way at once: the file is finished (stopped), exit code 0.
    #[test]
    fn each_signal_ends_the_recording() {
        let _one = one_at_a_time();
        let _default = Dispositions::fresh();
        for sig in ALL {
            let world = FakeWorld { on_publish: Some(sig), frames: 5, ..FakeWorld::default() };
            let log = world.log.clone();
            let (code, _, err) = run(&["--monitor", "FAKE-1", "--seconds", "600", "--out", "/x/a.mp4"], world);
            assert_eq!(code, 0, "signal {sig}: {err}");
            assert!(err.contains("/x/a.mp4"), "the start's and the end's lines: {err}");
            assert_eq!(*log.lock().unwrap(), ["start", "publish", "stop"], "signal {sig}");
        }
    }

    /// A signal right after the start, before its first frame, cancels it as one during the start does: exit code 1,
    /// said so, undone (nothing recorded is kept: the old recording stays, nothing is left beside it).
    #[test]
    fn a_signal_before_the_first_frame_cancels_the_start() {
        let _one = one_at_a_time();
        let _default = Dispositions::fresh();
        let world = FakeWorld { on_publish: Some(libc::SIGINT), frames: 0, ..FakeWorld::default() };
        let log = world.log.clone();
        let (code, out, err) = run(&["--monitor", "FAKE-1", "--seconds", "600", "--out", "/x/a.mp4", "--json"], world);
        assert_eq!(code, 1, "{err}");
        assert_eq!(out.trim(), CANCELLED_JSON);
        assert_eq!(*log.lock().unwrap(), ["start", "publish", "cancel"]);
        assert!(before_first_frame(0, Duration::from_millis(1900)));
        assert!(!before_first_frame(1, Duration::ZERO), "a frame came: stopped, kept");
        assert!(!before_first_frame(0, FIRST_FRAME_WAIT), "a broken stream later: stopped, what it has is kept");
    }

    /// With no source given, the search for the first monitor runs on a thread that holds the signals too, and each
    /// signal ends it at once, even when the compositor never answers: nothing is started.
    #[test]
    fn a_signal_ends_a_search_that_never_answers() {
        let _one = one_at_a_time();
        let _default = Dispositions::fresh();
        for sig in ALL {
            let world = FakeWorld::default();
            let log = world.log.clone();
            *world.search.lock().unwrap() = Some(Box::new(move |caller| {
                if !holds_them() {
                    return Err("the search's thread does not hold the signals".into());
                }
                // SAFETY: the recording's thread is alive: it waits for this search
                unsafe { libc::pthread_kill(caller, sig) };
                // the compositor never answers
                loop {
                    std::thread::park();
                }
            }));
            let (code, out, err) = run(&["--seconds", "600", "--out", "/x/a.mp4", "--json"], world);
            assert_eq!(code, 1, "signal {sig}: {err}");
            assert_eq!(out.trim(), CANCELLED_JSON, "signal {sig}: {err}");
            assert_eq!(*log.lock().unwrap(), ["search"], "nothing started");
        }
    }

    /// A start stuck on the compositor (CreateSession never answers) ends at the first signal, at once: said cancelled,
    /// its file undone, nothing waits for the compositor.
    #[test]
    fn a_signal_ends_a_start_stuck_on_the_compositor() {
        let _one = one_at_a_time();
        let _default = Dispositions::fresh();
        for sig in ALL {
            let world = FakeWorld { on_start: Some(sig), hang: true, ..FakeWorld::default() };
            let log = world.log.clone();
            let began = Instant::now();
            let (code, out, err) = run(&["--monitor", "FAKE-1", "--seconds", "600", "--out", "/x/a.mp4", "--json"], world);
            assert!(began.elapsed() < Duration::from_secs(5), "at once: {:?}", began.elapsed());
            assert_eq!(code, 1, "signal {sig}: {err}");
            assert_eq!(out.trim(), CANCELLED_JSON, "signal {sig}");
            assert!(err.contains(tr("The start was cancelled")), "{err}");
            assert_eq!(*log.lock().unwrap(), ["start", "undo"], "signal {sig}: its file undone");
        }
    }

    /// A signal that came as the search answered: nothing is started either (no session, no encoder to undo).
    #[test]
    fn a_signal_during_the_search_starts_nothing() {
        let _one = one_at_a_time();
        let _default = Dispositions::fresh();
        let world = FakeWorld::default();
        let log = world.log.clone();
        *world.search.lock().unwrap() = Some(Box::new(|caller| {
            // SAFETY: the recording's thread is alive: it waits for this search
            unsafe { libc::pthread_kill(caller, libc::SIGINT) };
            Ok("FAKE-1".into())
        }));
        let (code, out, err) = run(&["--seconds", "600", "--out", "/x/a.mp4", "--json"], world);
        assert_eq!(code, 1, "{err}");
        assert_eq!(out.trim(), CANCELLED_JSON);
        assert_eq!(*log.lock().unwrap(), ["search"], "nothing started");
        // and with no signal, the monitor found is recorded
        let world = FakeWorld { frames: 5, ..FakeWorld::default() };
        let log = world.log.clone();
        let (code, _, err) = run(&["--seconds", "0.1", "--out", "/x/a.mp4", "--json"], world);
        assert_eq!(code, 0, "{err}");
        assert_eq!(*log.lock().unwrap(), ["search", "start", "publish", "stop"]);
    }

    /// A terminal that can no longer take what is said (it closed under a job that got no SIGHUP: EIO) does not end the
    /// recording: the lines are dropped and it is finished as asked.
    #[test]
    fn a_closed_terminal_does_not_end_the_recording() {
        let _one = one_at_a_time();
        let _default = Dispositions::fresh();
        for json in [false, true] {
            let closed = Sink { closed: true, ..Sink::default() };
            let world = FakeWorld { frames: 5, ..FakeWorld::default() };
            let log = world.log.clone();
            let mut args = vec!["--monitor", "FAKE-1", "--seconds", "1.05", "--out", "/x/a.mp4"];
            if json {
                args.push("--json");
            }
            let code = run_with(&args, world, closed.clone(), closed.clone());
            assert_eq!(code, 0, "json {json}");
            assert_eq!(*log.lock().unwrap(), ["start", "publish", "stop"], "json {json}");
            // the start's line, a status line at 1 s and the end's line (or the JSON summary) were tried
            assert!(closed.tries.load(Ordering::SeqCst) >= if json { 1 } else { 3 }, "json {json}");
        }
    }

    /// A recording that fails under way (the disk is full, the file too large) ends at once, not when its time is up: the
    /// stop keeps what was recorded and says where; exit code 1, the reason said (and in JSON with --json).
    #[test]
    fn a_recording_that_fails_ends_at_once_and_says_why() {
        let _one = one_at_a_time();
        let _default = Dispositions::fresh();
        for json in [false, true] {
            let world = FakeWorld { frames: 5, fails_after: Some(Duration::from_millis(300)), ..FakeWorld::default() };
            let log = world.log.clone();
            let mut args = vec!["--monitor", "FAKE-1", "--seconds", "600", "--out", "/x/a.mp4"];
            if json {
                args.push("--json");
            }
            let began = Instant::now();
            let (code, out, err) = run(&args, world);
            assert!(began.elapsed() < Duration::from_secs(5), "ended at the failure, not at 600 s: {:?}", began.elapsed());
            assert_eq!(code, 1, "{err}");
            let plain = cast_core::text::os_error(libc::EFBIG);
            assert!(err.contains(&plain) && err.contains("/x/a.mp4"), "the reason and where: {err}");
            assert!(!err.contains("os error"), "in plain words: {err}");
            assert_eq!(*log.lock().unwrap(), ["start", "publish", "stop"]);
            if json {
                let v: serde_json::Value = serde_json::from_str(out.trim()).unwrap();
                assert!(v["error"].as_str().is_some_and(|e| e.contains(&plain) && !e.contains("os error")), "{out}");
            }
        }
    }

    /// A duration out of range (zero, negative, 1e20, inf, NaN) is refused in words before anything starts: exit code 2,
    /// no start (it used to panic after "Gravando…", with a file left of 0 fragments).
    #[test]
    fn a_duration_out_of_range_is_refused_before_anything_starts() {
        let _one = one_at_a_time();
        let _default = Dispositions::fresh();
        for s in ["1e20", "inf", "NaN", "-3", "0", "604801"] {
            let world = FakeWorld::default();
            let log = world.log.clone();
            let (code, _, err) = run(&["--monitor", "FAKE-1", "--seconds", s, "--out", "/x/a.mp4"], world);
            assert_eq!(code, 2, "{s}: {err}");
            assert!(err.contains("604800"), "the range is said: {err}");
            assert!(log.lock().unwrap().is_empty(), "{s}: nothing started");
        }
        assert!(seconds_ok(MAX_SECONDS) && seconds_ok(0.5));
    }

    /// An area too small to show anything (1×1, 0×0, 15 px wide) or past any screen is refused with its reason before
    /// anything starts (never recorded as the whole monitor).
    #[test]
    fn a_tiny_or_off_screen_area_is_refused_before_anything_starts() {
        let _one = one_at_a_time();
        let _default = Dispositions::fresh();
        for area in ["FAKE-1:0,0,1x1", "FAKE-1:0,0,0x0", "FAKE-1:0,0,15x300", "FAKE-1:70000,0,640x360"] {
            let world = FakeWorld::default();
            let log = world.log.clone();
            let (code, _, err) = run(&["--area", area, "--seconds", "1", "--out", "/x/a.mp4"], world);
            assert_eq!(code, 2, "{area}: {err}");
            assert!(err.contains("16×16") || err.contains(tr("The area is not on the screen")), "{area}: the reason is said: {err}");
            assert!(log.lock().unwrap().is_empty(), "{area}: nothing started");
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

    /// The suggested commands put `--` before the quoted name: it is skipped, and a name after it is taken as it is.
    #[test]
    fn an_operand_comes_after_an_optional_double_dash() {
        let v = |a: &[&str]| a.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        assert_eq!(operand(&v(&["--", "-a.mp4"])).map(String::as_str), Some("-a.mp4"));
        assert_eq!(operand(&v(&["a.mp4"])).map(String::as_str), Some("a.mp4"));
        assert_eq!(operand(&v(&["--"])), None);
        assert_eq!(operand(&v(&["--help"])), None, "an option is no file");
        assert_eq!(operand(&v(&["-x.mp4"])), None);
        assert!(wants_help(&v(&["--help"])) && wants_help(&v(&["a.mp4", "-h"])));
        assert!(!wants_help(&v(&["--", "--help"])), "after -- it is a name");
        assert_eq!(operand(&v(&[])), None);
    }

    /// A wrong command line is said (exit code 2) and starts nothing.
    #[test]
    fn a_wrong_command_line_starts_nothing() {
        let _one = one_at_a_time();
        let _default = Dispositions::fresh();
        for args in [&["--seconds", "x"][..], &["--monitor"], &["--fps", "x"], &["--codec", "vp9"], &["--what"]] {
            let world = FakeWorld::default();
            let log = world.log.clone();
            let (code, _, err) = run(args, world);
            assert_eq!(code, 2, "{args:?}: {err}");
            assert!(log.lock().unwrap().is_empty(), "{args:?}");
        }
    }
}
