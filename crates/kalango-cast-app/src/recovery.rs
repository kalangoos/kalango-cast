//! "Gravação · recuperação após falha" (page "34 · Kalango Cast"): the Recording page. When a recording was cut short
//! (the computer, the session or the engine stopped mid way), its file is a Kalango Cast fragmented MP4 without the
//! final index: it is finished here with `cast_mux::recover` (the torn last piece is kept in `.recuperação` for 7 days,
//! nothing is re-encoded) and listed. Never while the engine records.

use std::cell::RefCell;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::time::Duration;

use cast_core::{tr, trf};
use cast_mux::recover::{self, Recovered};
use gtk::glib;
use gtk::prelude::*;
use serde_json::json;

use crate::ui::widgets::{hbox, icon, label, line_height, vbox};

/// The folder, inside the recordings' folder, that keeps the torn pieces.
pub const KEEP_DIR: &str = ".recuperação";
/// How long a kept piece stays.
pub const KEEP_FOR: Duration = Duration::from_secs(7 * 24 * 3600);
/// A file changed this recently may still be written by someone: it is left alone.
pub const QUIET_FOR: Duration = Duration::from_secs(10);

/// A scan of the Recording page (`true`: bring the person there when it finished something).
type Scan = Rc<dyn Fn(bool)>;
type WeakScan = std::rc::Weak<dyn Fn(bool)>;

thread_local! {
    /// The Recording page's scan, for the window to ask for one (after its service went away mid-recording).
    static SCAN: RefCell<Option<Scan>> = const { RefCell::new(None) };
}

/// Scans the recordings' folder again now (bringing the person to the Recording page when it finished something), once
/// the page exists. On the GTK thread.
pub fn rescan() {
    if let Some(scan) = SCAN.with(|s| s.borrow().clone()) {
        scan(true);
    }
}

/// One scan at a time: asked while one runs, it is not started; one more runs after it (bringing the person to the page
/// when any of those asks did), never a pile of them. It also says whether the card is looking ([`OneAtATime::busy`]):
/// the scans' own state, never a flag of its own (round 36: one was cleared after the queued scan had started, and for
/// 16 s the card said nothing was interrupted while that scan was finding the recording a crash had just torn).
#[derive(Default)]
struct OneAtATime {
    running: std::cell::Cell<bool>,
    again: std::cell::Cell<Option<bool>>,
    /// The look again the last scan asked for (a number each): only that one runs. Round 39: every scan set its own
    /// timer and none was ever dropped, so two asks at the start (the page shown twice) kept two chains of scans going,
    /// one right after the other, forever.
    armed: std::cell::Cell<u64>,
}

impl OneAtATime {
    /// Whether a scan starts now (`bring`: it brings the person to the page); if one runs, this ask waits for it.
    fn start(&self, bring: bool) -> bool {
        if self.running.replace(true) {
            self.again.set(Some(self.again.get().unwrap_or(false) || bring));
            return false;
        }
        true
    }

    /// The scan ended: whether one more is due (and whether it brings the person to the page).
    fn done(&self) -> Option<bool> {
        self.running.set(false);
        self.again.take()
    }

    /// The scan ended: the one due after it starts (`restart`, told whether it brings the person to the page).
    fn ended(&self, restart: impl FnOnce(bool)) {
        if let Some(bring) = self.done() {
            restart(bring);
        }
    }

    /// A scan asks to look again later: its number, which replaces any asked before.
    fn arm(&self) -> u64 {
        self.armed.set(self.armed.get() + 1);
        self.armed.get()
    }

    /// Whether the look again numbered `armed` is still the one asked for (no scan asked for another since).
    fn still_armed(&self, armed: u64) -> bool {
        self.armed.get() == armed
    }

    /// A scan runs, or one is due after it: the card says it is looking. One is due only while one runs (an ask is
    /// queued only then, and the one due starts in [`OneAtATime::ended`] before anything is drawn), so "running" says
    /// both.
    fn busy(&self) -> bool {
        self.running.get()
    }
}

/// Looks again in `wait` (runs `scan` then, on the GTK thread), in place of any look again asked before; with no
/// `wait`, none, and the one asked before is dropped too (round 39: every scan set a timer of its own and none was ever
/// dropped, and the chains of scans piled up).
fn look_again_in(one: &Rc<OneAtATime>, wait: Option<Duration>, scan: impl FnOnce() + 'static) {
    let armed = one.arm();
    if let Some(wait) = wait {
        let one = one.clone();
        // (on this thread's main context: the GTK one, or a test's own)
        glib::MainContext::ref_thread_default().spawn_local(async move {
            glib::timeout_future(wait).await;
            if one.still_armed(armed) {
                scan();
            }
        });
    }
}

/// How soon a scan that could not look (the service was writing a file) looks again.
const NOT_YET_AGAIN: Duration = Duration::from_secs(3);

/// How soon a scan that could not read the folder tries again.
const FOLDER_AGAIN: Duration = Duration::from_secs(10);

/// What a scan did, for its card to say.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Outcome {
    /// Nothing found.
    Clean,
    /// At least one recording finished.
    Finished,
    /// Nothing was recorded in any of them (set aside, or empty and left there).
    NothingRecorded,
    /// Nothing finished, and some file held something: every file says why.
    NothingRecovered,
    /// Only files that could not be read: whose they are is not known, nothing is said of a recording (round 34: "the
    /// recording stopped mid way" was said above a file the row said nobody knows whose it is).
    OnlyUnreadable,
}

impl Outcome {
    /// What the scan did with the recordings it knows are ours (the files it could not read are said apart).
    fn of(found: &[Found]) -> Outcome {
        let found: Vec<&Found> = found.iter().filter(|f| !f.unreadable()).collect();
        Self::of_ours(&found)
    }

    fn of_ours(found: &[&Found]) -> Outcome {
        if found.is_empty() {
            Outcome::Clean
        } else if found.iter().any(|f| f.finished()) {
            Outcome::Finished
        } else if found.iter().all(|f| matches!(f.nothing, Some(Nothing::SetAside(_) | Nothing::Empty))) {
            Outcome::NothingRecorded
        } else {
            Outcome::NothingRecovered
        }
    }

    /// Of everything found: [`Outcome::of`], or [`Outcome::OnlyUnreadable`] when only unreadable files were.
    fn of_all(found: &[Found]) -> Outcome {
        match Self::of(found) {
            Outcome::Clean if !found.is_empty() => Outcome::OnlyUnreadable,
            o => o,
        }
    }
}

/// How long from `into_second` (microseconds into the current second of the clock) until the first whole second at or
/// after `wait` from now: never sooner than `wait`, less than a second later.
fn up_to_second(into_second: u32, wait: Duration) -> Duration {
    let at = u128::from(into_second) + wait.as_micros();
    Duration::from_micros((at.div_ceil(1_000_000) * 1_000_000 - u128::from(into_second)).min(u128::from(u64::MAX)) as u64)
}

/// When a card looks again, `wait` from now at the soonest: that wait taken up to the next whole second of the clock, and
/// that second as a time of day (what the card says: a time stays true while the card stays, a count of seconds would
/// not). The look runs at the very second it says, never before (round 40: the time said was `now + wait` rounded up a
/// second, the look ran at `now + wait`, up to a second before it).
fn on_the_second(wait: Duration) -> (Duration, String) {
    let Ok(now) = glib::DateTime::now_local() else { return (wait, String::new()) };
    let wait = up_to_second(now.microsecond().clamp(0, 999_999) as u32, wait);
    let at = now
        .add(glib::TimeSpan::from_microseconds(wait.as_micros().min(i64::MAX as u128) as i64))
        .ok()
        .and_then(|t| t.format("%H:%M:%S").ok())
        .map(|t| t.to_string())
        .unwrap_or_default();
    (wait, at)
}

/// What the card says of something a scan did not judge yet, and when it looks again (`at`: the time of day).
fn unjudged_line(u: &Unjudged, dir: &str, at: &str) -> String {
    let at = at.to_string();
    match u {
        Unjudged::Busy(_) => trf("{dir} is looked at as soon as it can be: again at {at}.", &[("dir", dir.to_string()), ("at", at)]),
        Unjudged::Folder(why) => {
            trf("{dir} could not be read ({why}): it is tried again at {at}.", &[("dir", dir.to_string()), ("why", why.clone()), ("at", at)])
        }
        Unjudged::Recent { files: 1, .. } => trf(
            "A recording in {dir} changed a moment ago (it may still be being written): it is looked at at {at}, once it has been still for {q} s.",
            &[("dir", dir.to_string()), ("at", at), ("q", QUIET_FOR.as_secs().to_string())],
        ),
        Unjudged::Recent { files, .. } => trf(
            "{n} recordings in {dir} changed a moment ago (they may still be being written): they are looked at from {at} on, once each has been still for {q} s.",
            &[("n", files.to_string()), ("dir", dir.to_string()), ("at", at), ("q", QUIET_FOR.as_secs().to_string())],
        ),
        // one and many said each in its own words (never "recording(s)")
        Unjudged::Watching { files: 1, .. } => trf(
            "A recording in {dir} is dated after now (the clock may be behind): it is looked at at {at}, if it stays the same until then.",
            &[("dir", dir.to_string()), ("at", at)],
        ),
        Unjudged::Watching { files, .. } => trf(
            "{n} recordings in {dir} are dated after now (the clock may be behind): they are looked at at {at}, if they stay the same until then.",
            &[("n", files.to_string()), ("dir", dir.to_string()), ("at", at)],
        ),
        Unjudged::Changing { files: 1 } => trf(
            "A recording in {dir} dated after now changed while it was watched: it is looked at again at {at}.",
            &[("dir", dir.to_string()), ("at", at)],
        ),
        Unjudged::Changing { files } => trf(
            "{n} recordings in {dir} dated after now changed while they were watched: they are looked at again at {at}.",
            &[("n", files.to_string()), ("dir", dir.to_string()), ("at", at)],
        ),
        Unjudged::Unlooked { files: 1, why } => trf(
            "A file in {dir} could not be looked at ({why}): it is looked at again at {at}.",
            &[("dir", dir.to_string()), ("why", why.clone()), ("at", at)],
        ),
        Unjudged::Unlooked { files, why } => trf(
            "{n} files in {dir} could not be looked at ({why}): they are looked at again at {at}.",
            &[("n", files.to_string()), ("dir", dir.to_string()), ("why", why.clone()), ("at", at)],
        ),
    }
}

/// The card's title when nothing was found, for what was not judged.
fn unjudged_title(u: &Unjudged) -> &'static str {
    match u {
        Unjudged::Busy(Busy::Recording) => tr("Not looked yet: a recording is under way"),
        Unjudged::Busy(Busy::Starting) => tr("Not looked yet: a recording is starting"),
        Unjudged::Busy(Busy::Stopping) => tr("Not looked yet: a recording is being stopped"),
        Unjudged::Busy(Busy::Finishing) => tr("Not looked yet: a recording is being finished on disk"),
        Unjudged::Busy(Busy::NotAnswering) => tr("Not looked yet: the recording service did not answer"),
        Unjudged::Folder(_) => tr("The recordings folder could not be read"),
        Unjudged::Recent { .. } | Unjudged::Watching { .. } | Unjudged::Changing { .. } => tr("Looking for interrupted recordings…"),
        Unjudged::Unlooked { .. } => tr("Some files in the recordings folder could not be looked at"),
    }
}

/// The card's title and what it says under it, from what the scans did (`folder`: where they look; `scanning`: one
/// runs or is due; `unjudged`: what the last one did not judge, looked at again at `at`). "No interrupted recording"
/// only when the last scan judged every file (round 37: files changed a moment ago were skipped in silence, and it was
/// said of them).
fn heading(found: &[Found], folder: &Path, scanning: bool, unjudged: &[Unjudged], at: &str) -> (String, String) {
    let ours: Vec<&Found> = found.iter().filter(|f| !f.unreadable()).collect();
    // (newest first: the scan sorted them so)
    let latest = || ours.first().map(|f| when_text(f.when)).unwrap_or_default();
    let dir = cast_core::text::escape_unsafe(&folder.display().to_string());
    // what is still to be judged, every reason (round 38: a recent file hid a future-dated one), said after what was
    // found; and while a scan runs with something found already, that it is still looking
    let pending = if scanning {
        (!found.is_empty()).then(|| trf("Still looking at the recordings in {dir}…", &[("dir", dir.clone())]))
    } else {
        (!unjudged.is_empty()).then(|| unjudged.iter().map(|u| unjudged_line(u, &dir, at)).collect::<Vec<_>>().join(" "))
    };
    let with_pending = |sub: String| match &pending {
        Some(p) => format!("{sub} {p}"),
        None => sub,
    };
    match Outcome::of_all(found) {
        // nothing found yet, and still looking: never "no interrupted recording" before the scan ends (round 35)
        Outcome::Clean if scanning => (
            tr("Looking for interrupted recordings…").to_string(),
            trf("Kalango Cast is looking at the recordings in {dir}.", &[("dir", dir.clone())]),
        ),
        // something it did not judge: what, and when it looks again (round 36: not looked at; round 37: changed a
        // moment ago)
        // (reasons of different kinds: a title true of them all)
        Outcome::Clean if !unjudged.is_empty() => {
            let first = unjudged_title(&unjudged[0]);
            let title = if unjudged.iter().all(|u| unjudged_title(u) == first) { first } else { tr("Not every recording has been looked at yet") };
            (title.to_string(), pending.clone().unwrap_or_default())
        }
        Outcome::Clean => (
            tr("At most the last piece is lost").to_string(),
            trf(
                "Every recording is a fragmented MP4: each piece is closed about every 2 s. If the system goes down, you lose at most the last piece, and Kalango Cast finishes the file the next time it opens. No interrupted recording in {dir}.",
                &[("dir", dir.clone())],
            ),
        ),
        Outcome::OnlyUnreadable => (
            tr("Some files in the recordings folder could not be read").to_string(),
            with_pending(tr("They were left as they are: whose they are is not known, and nothing was done to them.").to_string()),
        ),
        Outcome::NothingRecovered => (
            tr("The previous session ended suddenly: nothing could be recovered").to_string(),
            with_pending(trf(
                "{when} · the recording stopped mid way (the computer, the session or the service went down). None of these files could be finished.",
                &[("when", latest())],
            )),
        ),
        Outcome::NothingRecorded => (
            tr("The previous session ended suddenly before anything was recorded").to_string(),
            with_pending(trf(
                "{when} · the recording stopped before its first piece (the computer, the session or the service went down): nothing was recorded in these files.",
                &[("when", latest())],
            )),
        ),
        Outcome::Finished => (
            if ours.iter().all(|f| f.result.is_ok()) {
                tr("The previous session ended suddenly: its recordings were finished up to their last saved piece")
            } else {
                tr("The previous session ended suddenly")
            }
            .to_string(),
            with_pending(trf(
                "{when} · the recording stopped mid way (the computer, the session or the service went down). The fragmented files were closed up to the last saved piece.",
                &[("when", latest())],
            )),
        ),
    }
}

/// The recording to show or open among `found` (newest first): the first that is a recording itself, not a file written
/// beside another one of them (`<name> · ISO microfone.mp4`, `<name> · 9x16.mp4` next to `<name>.mp4`: with the ISO track
/// on, its files came first and were opened in its place); the first one when all are.
fn recording_of(found: Vec<&Found>) -> Option<PathBuf> {
    let stem = |p: &Path| p.file_stem().map(|s| s.to_string_lossy().to_string()).unwrap_or_default();
    let beside_another = |f: &Found| {
        found.iter().any(|o| o.path != f.path && o.path.parent() == f.path.parent() && stem(&f.path).starts_with(&format!("{} · ", stem(&o.path))))
    };
    found.iter().find(|f| !beside_another(f)).or(found.first()).map(|f| f.path.clone())
}

impl Found {
    /// It could not be read: whose it is is not known (said apart).
    fn unreadable(&self) -> bool {
        matches!(self.nothing, Some(Nothing::Unreadable(_)))
    }

    fn finished(&self) -> bool {
        self.nothing.is_none() && self.result.is_ok()
    }
}

/// A recording found unfinished, and what finishing it did.
#[derive(Clone, Debug)]
pub struct Found {
    pub path: PathBuf,
    /// When it was last written (seconds since the epoch).
    pub when: i64,
    pub result: Result<Recovered, String>,
    /// Nothing was recorded in it: `SetAside` (provably only the header of one of ours: moved into the keep folder,
    /// never deleted, and where is said), or `Empty` (0 bytes: said, left there: an empty `.mp4` may be anybody's;
    /// `kalango-cast recover` sets it aside when asked).
    pub nothing: Option<Nothing>,
}

/// A recording in which nothing was recorded.
#[derive(Clone, Debug, PartialEq)]
pub enum Nothing {
    /// Moved there.
    SetAside(PathBuf),
    Empty,
    /// It could not be read (why): said apart, never as a recording of ours not recovered (it may be anybody's).
    Unreadable(String),
}

/// Whether the engine may be writing a file right now.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Engine {
    /// Not running, or running and not recording: no file is being written.
    Idle,
    /// It may be writing one (why): nothing is touched.
    Busy(Busy),
}

/// Why the engine may be writing a file: said as it is (round 37: "it is recording" was said of a service that was
/// only starting again).
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Busy {
    Recording,
    Starting,
    Stopping,
    /// A recording's file is being finished on disk.
    Finishing,
    /// It did not answer in time (starting, or held): what it does is not known.
    NotAnswering,
}

/// What the engine's status says it may be writing, if anything: a recording, or one starting, being stopped or being
/// finished.
fn writing(v: &serde_json::Value) -> Option<Busy> {
    let on = |k: &str| v.get(k).is_some_and(|s| s != &json!(false));
    if on("starting") {
        Some(Busy::Starting)
    } else if on("stopping") {
        Some(Busy::Stopping)
    } else if v.get("recording") != Some(&json!(false)) {
        Some(Busy::Recording)
    } else if on("finishing") {
        Some(Busy::Finishing)
    } else {
        None
    }
}

fn engine_state(socket: Option<&Path>) -> Engine {
    let Some(socket) = socket else { return Engine::Idle };
    match std::os::unix::net::UnixStream::connect(socket) {
        Err(e) if matches!(e.kind(), std::io::ErrorKind::NotFound | std::io::ErrorKind::ConnectionRefused) => return Engine::Idle,
        Err(_) => return Engine::Busy(Busy::NotAnswering),
        Ok(_) => {}
    }
    match crate::client::call(socket, "record.status", json!({}), Duration::from_secs(2)) {
        Ok(v) => writing(&v).map_or(Engine::Idle, Engine::Busy),
        Err(_) => Engine::Busy(Busy::NotAnswering),
    }
}

/// What a scan left without judging, and so may not say "no interrupted recording" of (round 37: files changed a moment
/// ago were skipped in silence, and the card said there was none while the torn recording was in the folder).
#[derive(Clone, Debug, PartialEq)]
pub enum Unjudged {
    /// It did not look at all: the engine may be writing a file.
    Busy(Busy),
    /// The folder could not be read (why).
    Folder(String),
    /// Files changed a moment ago (maybe still being written): looked at once they have been quiet [`QUIET_FOR`], the
    /// soonest in `soonest`.
    Recent { files: usize, soonest: Duration },
    /// Files dated after now (a clock behind), watched: looked at once they have stayed the same [`QUIET_FOR`] on this
    /// machine's steady clock, the soonest in `soonest`.
    Watching { files: usize, soonest: Duration },
    /// Files dated after now (a clock behind) that changed while they were watched.
    Changing { files: usize },
    /// Files that could not even be looked at (their metadata: why), so not known to be ours or not (round 38: a folder
    /// that lists its files but does not let one look at them hid the torn recording, and nothing looked again).
    Unlooked { files: usize, why: String },
}

impl Unjudged {
    /// When to look again for it.
    fn again_in(&self, quiet: Duration) -> Duration {
        match self {
            Unjudged::Busy(_) => NOT_YET_AGAIN,
            Unjudged::Folder(_) => FOLDER_AGAIN,
            // exactly when the soonest is quiet (and a hair after: its clock and ours)
            Unjudged::Recent { soonest, .. } => *soonest + Duration::from_millis(250),
            Unjudged::Watching { soonest, .. } => *soonest + Duration::from_millis(250),
            Unjudged::Changing { .. } => quiet,
            Unjudged::Unlooked { .. } => FOLDER_AGAIN,
        }
    }
}

/// What a scan did: what it found, and what it did not judge (empty: it judged every file it could see).
#[derive(Clone, Debug, Default)]
pub struct Scanned {
    pub found: Vec<Found>,
    pub unjudged: Vec<Unjudged>,
}

impl Scanned {
    /// When to scan again (`None`: everything was judged). `quiet`: how long a file must stay unchanged.
    pub fn again_in(&self, quiet: Duration) -> Option<Duration> {
        self.unjudged.iter().map(|u| u.again_in(quiet)).min()
    }
}

/// Finishes the interrupted Kalango Cast recordings of `folder` (top level, `*.mp4`) and drops kept pieces older than
/// a week. What it found, and what it did not judge ([`Unjudged`]: nothing at all while the engine may be writing,
/// files changed a moment ago, a folder that cannot be read…), so nobody says "none" of what was not looked at. Off the
/// GTK thread. Each file within its budget (the reads
/// of `cast_mux::recover` are bounded by size: at most a million boxes walked, 1 MB of index and one sample in memory,
/// 64 MB of tail copied) and on its own: one that breaks the reading (a panic) is said for that file, and the others
/// are still looked at.
pub fn scan_and_finish(folder: &Path, engine: Engine) -> Scanned {
    scan_and_finish_with(folder, engine, QUIET_FOR)
}

/// What says a file changed: its size, its times, its inode.
fn signature(meta: &std::fs::Metadata) -> Signature {
    use std::os::unix::fs::MetadataExt;
    (meta.len(), meta.mtime(), meta.mtime_nsec(), meta.ctime(), meta.ctime_nsec(), meta.ino())
}

/// Whether a live writer holds the file's recording lock (a recorder writing it now).
fn written_now(path: &Path) -> bool {
    std::fs::File::open(path).is_ok_and(|f| cast_mux::being_recorded(&f))
}

/// Whether the file at `path` is known not to be an interrupted recording of ours (another program's, or a finished one),
/// read as the recovery reads: within its bounds (a file that is not ours is not read past its index, an index larger
/// than any of ours is not read at all) and guarded (a file that breaks the reading is not known to be anything here: it
/// is looked at like any other, and said).
fn not_interrupted(path: &Path) -> bool {
    std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        #[cfg(test)]
        breaks_the_reading(path);
        std::fs::File::open(path).and_then(|f| cast_mux::inspect::inspect_open(&f, true)).is_ok_and(|i| !i.is_unfinished())
    }))
    .unwrap_or(false)
}

/// The tests' stand-in for a reading that breaks (the other files are still looked at).
#[cfg(test)]
fn breaks_the_reading(path: &Path) {
    if path.file_name().is_some_and(|n| n == "quebra-a-leitura.mp4") {
        panic!("a reading that breaks");
    }
}

/// [`scan_and_finish`] with how long a file must stay unchanged to count as quiet (the tests make it short).
fn scan_and_finish_with(folder: &Path, engine: Engine, quiet: Duration) -> Scanned {
    let keep = folder.join(KEEP_DIR);
    recover::clean_kept(&keep, KEEP_FOR);
    if let Engine::Busy(why) = engine {
        return Scanned { found: Vec::new(), unjudged: vec![Unjudged::Busy(why)] };
    }
    let entries = match std::fs::read_dir(folder) {
        Ok(e) => e,
        Err(e) => return Scanned { found: Vec::new(), unjudged: vec![Unjudged::Folder(cast_core::text::humane(&e.to_string()))] },
    };
    // the markers a write left behind when its process ended with its disk holding the write (round 35): adopted
    cast_core::markers::adopt_leftovers_in(folder);
    let mut found = Vec::new();
    // a file that cannot even be looked at (its metadata: a folder that lists but does not let one look, round 38; or
    // its content: a file that does not let one read it, round 39): not judged, said with why, and looked at again like
    // any other (it may be the torn recording)
    let mut unlooked: Vec<String> = Vec::new();
    let look = |path: &Path, meta: &std::fs::Metadata, found: &mut Vec<Found>, unlooked: &mut Vec<String>| {
        let when = meta.modified().ok().and_then(|m| m.duration_since(std::time::UNIX_EPOCH).ok()).map(|d| d.as_secs() as i64).unwrap_or(0);
        let one = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| look_at(path, &keep, meta.len(), when)));
        match one {
            Ok(Some(f)) => {
                // (its row says it was not read; the card says when it is read again)
                if let Some(Nothing::Unreadable(why)) = &f.nothing {
                    unlooked.push(why.clone());
                }
                found.push(f)
            }
            Ok(None) => {}
            Err(_) => found.push(Found {
                path: path.to_path_buf(),
                when,
                result: Err(tr("it could not be read (left as it is)").to_string()),
                nothing: None,
            }),
        }
    };
    let not_looked = |e: std::io::Error, unlooked: &mut Vec<String>| {
        if e.kind() != std::io::ErrorKind::NotFound {
            unlooked.push(cast_core::text::humane(&e.to_string()));
        }
    };
    // files whose time is after now: the clock is behind (a machine without a real-time clock, before the network time)
    // or the file came from one ahead; their age cannot be told by the clock, so they are watched instead (round 32:
    // with the clock 30 days behind, nothing was ever recovered), from one scan to the next on this machine's steady
    // clock (round 39: each scan watched them for 10 s itself, and with one that kept changing the scans ran back to
    // back and the card never said why nor when)
    let (mut watching, mut changing, mut dated) = (Vec::new(), 0, Vec::new());
    let mut recent = Vec::new();
    for e in entries {
        let e = match e {
            Ok(e) => e,
            Err(e) => return Scanned { found, unjudged: vec![Unjudged::Folder(cast_core::text::humane(&e.to_string()))] },
        };
        let path = e.path();
        let is_mp4 = path.extension().and_then(|x| x.to_str()).is_some_and(|x| x.eq_ignore_ascii_case("mp4"));
        if !is_mp4 {
            continue;
        }
        let meta = match std::fs::symlink_metadata(&path) {
            Ok(m) => m,
            Err(e) => {
                not_looked(e, &mut unlooked);
                continue;
            }
        };
        if !meta.is_file() {
            continue;
        }
        let modified = match meta.modified() {
            Ok(m) => m,
            Err(e) => {
                not_looked(e, &mut unlooked);
                continue;
            }
        };
        // a recorder writing it now holds its lock: being recorded, not interrupted (judged so)
        if written_now(&path) {
            continue;
        }
        // (now as of this file's look: one changed while the folder is read is recent, never "after now")
        match std::time::SystemTime::now().duration_since(modified) {
            // changed a moment ago (copied in, or a recorder that just went away): not judged yet; looked at again
            // exactly when it has been quiet long enough
            Ok(age) if age < quiet => {
                // a finished one is no interrupted recording, however recent (the recovery just finished it, say)
                if !not_interrupted(&path) {
                    recent.push(quiet - age);
                }
            }
            Ok(_) => look(&path, &meta, &mut found, &mut unlooked),
            // a finished one is no interrupted recording, whatever its date: never watched (round 40: a finished
            // recording dated after now was watched for 10 s again each time the page appeared)
            Err(_) if not_interrupted(&path) => {}
            Err(_) => match watch(&path, signature(&meta), quiet) {
                Watch::Quiet => {
                    // (still watched: the same file at the next scan is judged at once, never watched again)
                    dated.push(path.clone());
                    look(&path, &meta, &mut found, &mut unlooked)
                }
                Watch::Since(left) => {
                    watching.push(left);
                    dated.push(path);
                }
                Watch::Changed => {
                    changing += 1;
                    dated.push(path);
                }
            },
        }
    }
    // (the ones no longer watched here: gone, finished, being recorded, or no longer after now)
    forget_watched_in(folder, &dated);
    found.sort_by_key(|f| std::cmp::Reverse(f.when));
    let mut unjudged = Vec::new();
    if let Some(soonest) = recent.iter().min() {
        unjudged.push(Unjudged::Recent { files: recent.len(), soonest: *soonest });
    }
    if let Some(soonest) = watching.iter().min() {
        unjudged.push(Unjudged::Watching { files: watching.len(), soonest: *soonest });
    }
    if changing > 0 {
        unjudged.push(Unjudged::Changing { files: changing });
    }
    if let Some(why) = unlooked.first() {
        unjudged.push(Unjudged::Unlooked { files: unlooked.len(), why: why.clone() });
    }
    Scanned { found, unjudged }
}

/// What the watch of a file dated after now says of it.
#[derive(Debug, PartialEq, Eq)]
enum Watch {
    /// The same for `quiet` on the steady clock: looked at now.
    Quiet,
    /// The same since it was first seen: looked at once this is over.
    Since(Duration),
    /// Different from the last look: watched again from now.
    Changed,
}

type Signature = (u64, i64, i64, i64, i64, u64);

/// The files dated after now being watched, from one scan to the next: what each was and since when (steady clock).
static WATCHED: std::sync::Mutex<Vec<(PathBuf, Signature, std::time::Instant)>> = std::sync::Mutex::new(Vec::new());

/// Watches `path` (now `sig`): quiet once it has been the same for `quiet`, and from then on at once while it stays the
/// same (kept watched: round 40, a file judged quiet was forgotten, and watched for `quiet` again at every scan).
fn watch(path: &Path, sig: Signature, quiet: Duration) -> Watch {
    let now = std::time::Instant::now();
    let mut w = WATCHED.lock().unwrap_or_else(|p| p.into_inner());
    match w.iter().position(|(p, _, _)| p == path) {
        Some(i) if w[i].1 == sig => {
            let same_for = now.duration_since(w[i].2);
            if same_for >= quiet {
                Watch::Quiet
            } else {
                Watch::Since(quiet - same_for)
            }
        }
        Some(i) => {
            w[i] = (path.to_path_buf(), sig, now);
            Watch::Changed
        }
        None => {
            w.push((path.to_path_buf(), sig, now));
            Watch::Since(quiet)
        }
    }
}

/// Stops watching the files of `folder` other than `still`.
fn forget_watched_in(folder: &Path, still: &[PathBuf]) {
    let mut w = WATCHED.lock().unwrap_or_else(|p| p.into_inner());
    w.retain(|(p, _, _)| p.parent() != Some(folder) || still.contains(p));
}

/// What the scan does with one file: set aside (nothing recorded in it), said (empty), finished, said with why it is
/// not finished (a recording of ours the recovery refuses), or nothing (not an interrupted recording of ours).
fn look_at(path: &Path, keep: &Path, len: u64, when: i64) -> Option<Found> {
    let path = path.to_path_buf();
    #[cfg(test)]
    breaks_the_reading(&path);
    {
        // a file of ours where nothing was recorded or nothing plays (provably only its header, or its first fragment
        // torn: a video or an ISO sound track stopped before its first piece) is a leftover: set aside in the keep
        // folder (checked and locked on the open file; never deleted, never "finished" to 0 s), and what and where is said
        if let Ok(Some(moved)) = recover::set_aside_if_nothing(&path, keep, false) {
            return Some(Found { path, when, result: Err(String::new()), nothing: Some(Nothing::SetAside(moved)) });
        }
        // an empty file (killed before its header): said, never "finished"
        if len == 0 {
            return Some(Found { path, when, result: Err(String::new()), nothing: Some(Nothing::Empty) });
        }
        // the same gate as `kalango-cast recover`, read-only, before anything is written; a recording of ours that it
        // would not finish is listed with why, never skipped silently (round 27)
        match recover::verdict(&path) {
            Ok(recover::Verdict::Finishable(_)) => {}
            Ok(recover::Verdict::Refused(why)) => return Some(Found { path, when, result: Err(cast_core::text::humane(&why)), nothing: None }),
            Ok(recover::Verdict::NotOne) => return None,
            Err(e) => {
                let why = cast_core::text::humane(&e.to_string());
                return Some(Found { path, when, result: Err(why.clone()), nothing: Some(Nothing::Unreadable(why)) });
            }
        }
        let result = recover::finish_interrupted(&path, keep).map_err(|e| cast_core::text::humane(&e.to_string()));
        Some(Found { path, when, result, nothing: None })
    }
}

/// What happened to a file, as the footer groups them: each group's sentence names its files, and only them.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Group {
    /// Finished (its index written again).
    Finished,
    /// Set aside: moved to the keep folder (nothing recorded in it).
    Moved,
    /// Empty (0 bytes), left where it is.
    Empty,
    /// Left as it was (not finished, or not readable): its row says why.
    Left,
}

impl Found {
    fn group(&self) -> Group {
        match (&self.nothing, &self.result) {
            (Some(Nothing::SetAside(_)), _) => Group::Moved,
            (Some(Nothing::Empty), _) => Group::Empty,
            (Some(Nothing::Unreadable(_)), _) | (None, Err(_)) => Group::Left,
            (None, Ok(_)) => Group::Finished,
        }
    }
}

/// The most file names one sentence lists (the rest are counted).
const NAMES_MAX: usize = 6;

/// The names of the files of `group`, for its sentence (None if there are none).
fn names_of(found: &[Found], group: Group) -> Option<String> {
    let names: Vec<String> = found.iter().filter(|f| f.group() == group).map(|f| file_name(&f.path)).collect();
    match names.len() {
        0 => None,
        n if n <= NAMES_MAX => Some(names.join(", ")),
        n => Some(trf("{names} and {n} more", &[("names", names[..NAMES_MAX].join(", ")), ("n", (n - NAMES_MAX).to_string())])),
    }
}

/// The footer of a card: one sentence per group of files there is, naming exactly the files it is true of (round 33:
/// "the ones in which nothing was recorded were moved" also said of an empty file left where it was), and how long
/// what went to the keep folder stays there, only when something went there.
fn footer(found: &[Found], kept_for: recover::KeptFor) -> String {
    let dir = || ("dir", KEEP_DIR.to_string());
    let mut parts = Vec::new();
    if let Some(names) = names_of(found, Group::Finished) {
        parts.push(trf("Finished (the index was written again, nothing re-encoded): {names}.", &[("names", names)]));
    }
    if let Some(names) = names_of(found, Group::Moved) {
        parts.push(trf("Moved to “{dir}” (nothing was recorded in them): {names}.", &[dir(), ("names", names)]));
    }
    if let Some(names) = names_of(found, Group::Empty) {
        parts.push(trf("Left where they are, empty (0 bytes; kalango-cast recover sets them aside): {names}.", &[("names", names)]));
    }
    if let Some(names) = names_of(found, Group::Left) {
        parts.push(trf("Left as they were (each one says why): {names}.", &[("names", names)]));
    }
    // what went to the keep folder: files set aside, the torn tails of the files finished
    let kept = found.iter().any(|f| f.group() == Group::Moved || f.result.as_ref().is_ok_and(|r| r.kept.is_some()));
    if kept {
        // as long as it does stay: a disk whose ages cannot be told, a clock not set yet (round 32: "7 days" said there)
        parts.push(match kept_for {
            recover::KeptFor::Week => trf("What went to “{dir}” stays there for 7 days.", &[dir()]),
            recover::KeptFor::OnceTheClockIsSet => {
                trf("What went to “{dir}” stays there for 7 days counted from when this computer's clock is set and agrees with the disk's (it does not now).", &[dir()])
            }
            recover::KeptFor::ByHand => {
                trf("What went to “{dir}” stays there until it is deleted by hand (on this disk its age cannot be told).", &[dir()])
            }
        });
    }
    parts.join(" ")
}

/// "01:58:12".
pub fn clock(seconds: f64) -> String {
    // (whole seconds that play: 42.59 s is 00:00:42, never more than there is)
    let s = seconds.max(0.0).floor() as u64;
    format!("{:02}:{:02}:{:02}", s / 3600, s / 60 % 60, s % 60)
}

/// "Hoje, 22:41" / "Ontem, 22:41" / "26/11, 22:41".
fn when_text(secs: i64) -> String {
    let (Ok(then), Ok(now)) = (glib::DateTime::from_unix_local(secs), glib::DateTime::now_local()) else { return String::new() };
    let hm = then.format("%H:%M").map(|s| s.to_string()).unwrap_or_default();
    let day = |d: &glib::DateTime| (d.year(), d.day_of_year());
    if day(&then) == day(&now) {
        trf("Today, {time}", &[("time", hm)])
    } else if now.add_days(-1).is_ok_and(|y| day(&y) == day(&then)) {
        trf("Yesterday, {time}", &[("time", hm)])
    } else {
        format!("{}, {hm}", then.format("%d/%m").map(|s| s.to_string()).unwrap_or_default())
    }
}

fn file_name(p: &Path) -> String {
    cast_core::text::escape_unsafe(&p.file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_default())
}

fn wrap(text: &str, classes: &[&str]) -> gtk::Label {
    let l = label(text, classes);
    l.set_wrap(true);
    l.set_max_width_chars(1);
    l.set_hexpand(true);
    l
}

/// What a file's row says of it, and whether it went well.
fn row_text(f: &Found) -> (String, bool) {
    let (sub, ok) = match (&f.nothing, &f.result) {
        (Some(Nothing::SetAside(moved)), _) => (
            trf(
                "Nothing was recorded in it (it stopped before its first piece): moved to {path}",
                &[("path", cast_core::text::escape_unsafe(&moved.display().to_string()))],
            ),
            true,
        ),
        (Some(Nothing::Empty), _) => (tr("Empty: nothing was recorded in it (left there; kalango-cast recover sets it aside)").to_string(), false),
        (Some(Nothing::Unreadable(why)), _) => {
            (trf("Could not be read ({why}): left as it is; whose it is is not known", &[("why", cast_core::text::escape_unsafe(why))]), false)
        }
        (None, r) => match r {
            Ok(r) if r.cut_bytes > 0 => (
                trf(
                    "{time} recovered · the incomplete last piece ({size}) was kept",
                    &[("time", clock(r.duration_s)), ("size", crate::after_recording::human_size(r.cut_bytes))],
                ),
                true,
            ),
            Ok(r) => (
                trf(
                    "{time} recovered, up to the last piece saved (what came after it, at most about 3 s unless the disk stalled, was not on the disk)",
                    &[("time", clock(r.duration_s))],
                ),
                true,
            ),
            Err(e) => (trf("Could not be finished: {why}", &[("why", cast_core::text::escape_unsafe(e))]), false),
        },
    };
    // (a video recording in which no picture reached the disk plays only its sound: said)
    let sub = if f.result.as_ref().is_ok_and(|r| r.sound_only) { format!("{sub}{}", tr(" · sound only: no picture reached the disk")) } else { sub };
    (sub, ok)
}

fn row(f: &Found) -> gtk::Box {
    let r = hbox(12);
    r.add_css_class("recover-row");
    let tile = hbox(0);
    tile.set_size_request(24, 24);
    tile.set_valign(gtk::Align::Center);
    tile.append(&icon("video", 24, &["accent-fg"]));
    r.append(&tile);
    let col = vbox(2);
    col.set_valign(gtk::Align::Center);
    col.set_hexpand(true);
    let name = label(&file_name(&f.path), &["t12", "medium"]);
    name.set_ellipsize(gtk::pango::EllipsizeMode::Middle);
    name.set_max_width_chars(1);
    name.set_hexpand(true);
    col.append(&name);
    let (sub, ok) = row_text(f);
    col.append(&label(&sub, &["t11", "muted"]));
    r.append(&col);
    let badge = hbox(6);
    badge.set_valign(gtk::Align::Center);
    let dot = hbox(0);
    dot.add_css_class(if ok { "recover-dot" } else { "recover-dot-bad" });
    dot.set_size_request(6, 6);
    dot.set_valign(gtk::Align::Center);
    badge.append(&dot);
    let word = match (&f.nothing, ok) {
        (Some(Nothing::SetAside(_)), _) => tr("Set aside"),
        (Some(Nothing::Empty), _) => tr("Empty"),
        (Some(Nothing::Unreadable(_)), _) => tr("Not read"),
        (None, true) => tr("Recovered"),
        (None, false) => tr("Not recovered"),
    };
    badge.append(&label(word, &["t11", "medium", if ok { "teal-fg" } else { "coral-fg" }]));
    r.append(&badge);
    r
}

/// The page. `folder` is the recordings' folder; `open_after` goes to "After recording"; `on_found` is called when a
/// scan finished something (to bring the person here).
/// While the engine records, the page shows the live view instead ([`crate::iso`]); `stop`, `desktop` and `mic` are the
/// Studio's Record/Stop button and sound switches.
#[allow(clippy::too_many_arguments)]
pub fn page(
    window: &gtk::ApplicationWindow,
    folder: Rc<RefCell<PathBuf>>,
    open_after: impl Fn() + 'static,
    on_found: impl Fn() + 'static,
    stop: gtk::Button,
    desktop: gtk::Switch,
    mic: gtk::Switch,
    pause: gtk::Button,
    replay: crate::iso::ReplayControls,
) -> gtk::Box {
    let (root, scan) = idle(window.upcast_ref(), folder.clone(), open_after, on_found, scanner());
    SCAN.with(|s| *s.borrow_mut() = Some(scan));
    // idle (this) or live (the recording's view), read each second while the page is open
    let (live, update) = crate::iso::view(stop, pause, desktop, mic, folder.clone(), replay);
    let stack = gtk::Stack::builder().transition_type(gtk::StackTransitionType::Crossfade).vexpand(true).build();
    stack.add_named(&root, Some("idle"));
    stack.add_named(&live, Some("live"));
    let outer = vbox(0);
    outer.append(&stack);
    let running: Rc<RefCell<Option<std::sync::Arc<std::sync::atomic::AtomicBool>>>> = Rc::new(RefCell::new(None));
    {
        let running = running.clone();
        outer.connect_unmap(move |_| {
            if let Some(flag) = running.borrow_mut().take() {
                flag.store(true, std::sync::atomic::Ordering::Release);
            }
        });
    }
    outer.connect_map(move |_| {
        if running.borrow().is_some() {
            return;
        }
        let flag = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        *running.borrow_mut() = Some(flag.clone());
        let dir = folder.borrow().clone();
        let (tx, rx) = async_channel::bounded::<crate::iso::Reading>(2);
        std::thread::spawn(move || {
            while !flag.load(std::sync::atomic::Ordering::Acquire) {
                if tx.send_blocking(crate::iso::read(&dir)).is_err() {
                    break;
                }
                std::thread::sleep(Duration::from_secs(1));
            }
        });
        let (stack, update) = (stack.clone(), update.clone());
        glib::spawn_future_local(async move {
            while let Ok(r) = rx.recv().await {
                let live = r.status.is_some();
                stack.set_visible_child_name(if live { "live" } else { "idle" });
                if live {
                    update(&r);
                }
            }
        });
    });
    outer
}

/// What a scan does off the GTK thread with the recordings' folder: what it found and did not judge, and how long what
/// goes to the keep folder stays there.
type Scanner = std::sync::Arc<dyn Fn(&Path) -> (Scanned, recover::KeptFor) + Send + Sync>;

/// The page's scan: asks the engine whether it may be writing, then reads and finishes.
fn scanner() -> Scanner {
    std::sync::Arc::new(|dir: &Path| {
        let socket = crate::client::default_socket();
        let new = scan_and_finish(dir, engine_state(socket.as_deref()));
        // (after the scan: what it moved there, it moved into the folder this asks about)
        (new, recover::kept_for(&dir.join(KEEP_DIR)))
    })
}

/// The page while nothing records: the card of what the scans did, and the scan (`scanner`, off the GTK thread), run
/// once now, again each time the page is shown, and again when the last one says when.
fn idle(
    win: &gtk::Window,
    folder: Rc<RefCell<PathBuf>>,
    open_after: impl Fn() + 'static,
    on_found: impl Fn() + 'static,
    scanner: Scanner,
) -> (gtk::Box, Scan) {
    let root = vbox(0);
    root.add_css_class("after-page");
    let head = hbox(8);
    head.add_css_class("after-head");
    let titles = vbox(3);
    titles.set_valign(gtk::Align::Center);
    let title = label(tr("Recording session"), &["t16", "semibold"]);
    line_height(&title, 19);
    titles.append(&title);
    titles.append(&crate::ui::widgets::subtitle(tr("No recording running")));
    head.append(&titles);
    root.append(&head);
    let line = hbox(0);
    line.add_css_class("hline");
    root.append(&line);

    let holder = vbox(0);
    holder.set_halign(gtk::Align::Center);
    holder.set_valign(gtk::Align::Start);
    holder.set_margin_top(54);
    let scroll = gtk::ScrolledWindow::builder().hscrollbar_policy(gtk::PolicyType::Never).vexpand(true).child(&holder).build();
    root.append(&scroll);

    let found: Rc<RefCell<Vec<Found>>> = Rc::new(RefCell::new(Vec::new()));
    // how long what goes to the keep folder stays there: told by the scan, off the GTK thread (it opens the folder, sets
    // its times and asks its filesystem: a slow network folder must never freeze the window, round 34)
    let kept_for: Rc<std::cell::Cell<recover::KeptFor>> = Rc::new(std::cell::Cell::new(recover::KeptFor::ByHand));
    // one scan at a time: asked again while one runs (the page shown again and again), one more runs after it, never a
    // pile of them; while one runs or is due, the card says it is looking
    let one = Rc::new(OneAtATime::default());
    // what the last scan did not judge (the service writing a file, files changed a moment ago…): said, never "none",
    // and looked at again when it can be
    let unjudged: Rc<RefCell<Vec<Unjudged>>> = Rc::new(RefCell::new(Vec::new()));
    // when it looks again (said as a time of day)
    let again_at: Rc<RefCell<String>> = Rc::new(RefCell::new(String::new()));
    let win: gtk::Window = win.clone();
    let open_after: Rc<dyn Fn()> = Rc::new(open_after);
    let render: Rc<dyn Fn()> = {
        let (holder, found, kept_for, win, open_after) = (holder.clone(), found.clone(), kept_for.clone(), win.clone(), open_after.clone());
        let (one, unjudged, again_at) = (one.clone(), unjudged.clone(), again_at.clone());
        let folder = folder.clone();
        Rc::new(move || {
            while let Some(c) = holder.first_child() {
                holder.remove(&c);
            }
            let card = vbox(0);
            card.add_css_class("recover-card");
            card.set_size_request(720, -1);
            let body = vbox(0);
            body.add_css_class("recover-body");
            let found = found.borrow();
            // what the scan did, said as it is: the shield only when something was finished
            let outcome = Outcome::of(&found);
            let top = hbox(12);
            let unjudged = unjudged.borrow();
            top.append(&match Outcome::of_all(&found) {
                Outcome::NothingRecovered | Outcome::OnlyUnreadable => icon("alert", 16, &["coral-fg"]),
                // (not judged yet: no shield, nothing is said safe)
                Outcome::NothingRecorded => icon("folder", 16, &["text2"]),
                Outcome::Clean if one.busy() || !unjudged.is_empty() => icon("folder", 16, &["text2"]),
                _ => icon("shield", 16, &["teal-fg"]),
            });
            let col = vbox(8);
            col.set_hexpand(true);
            // what it says is of our recordings only: the files it could not read are said apart, below them
            let (t, s) = heading(&found, &folder.borrow(), one.busy(), &unjudged, &again_at.borrow());
            let tl = wrap(&t, &["t17", "semibold"]);
            line_height(&tl, 21);
            col.append(&tl);
            col.append(&wrap(&s, &["t12", "text2"]));
            top.append(&col);
            body.append(&top);
            if !found.is_empty() {
                let list = vbox(6);
                list.set_margin_top(18);
                for f in found.iter().filter(|f| !f.unreadable()) {
                    list.append(&row(f));
                }
                // the files it could not read, apart (whose they are is not known); under their own heading when
                // there are recordings of ours above
                let unreadable: Vec<&Found> = found.iter().filter(|f| f.unreadable()).collect();
                if !unreadable.is_empty() && outcome != Outcome::Clean {
                    let h = wrap(tr("Could not be read (whose they are is not known):"), &["t12", "text2"]);
                    h.set_margin_top(10);
                    list.append(&h);
                }
                for f in unreadable {
                    list.append(&row(f));
                }
                body.append(&list);
            }
            card.append(&body);
            if !found.is_empty() {
                let foot = vbox(12);
                foot.add_css_class("recover-foot");
                // what happened to each kind of file, said as it was, whatever the mix (rounds 31 and 32)
                foot.append(&wrap(&footer(found.as_slice(), kept_for.get()), &["t11", "muted"]));
                let actions = hbox(8);
                actions.set_halign(gtk::Align::End);
                let btn = |text: &str, ic: &'static str, primary: bool| {
                    let r = hbox(6);
                    r.append(&icon(ic, 14, &[if primary { "on-accent" } else { "text2" }]));
                    r.append(&label(text, &["t12", "medium"]));
                    let b = gtk::Button::builder().child(&r).css_classes(["after-btn"]).build();
                    if primary {
                        b.add_css_class("primary");
                    }
                    b
                };
                let show = btn(tr("Show in folder"), "folder", false);
                let ask = btn(tr("Ask the Director for a summary"), "spark", false);
                ask.set_widget_name("recovery-summary");
                let open = btn(tr("Open in After recording"), "timeline", true);
                open.set_widget_name("recovery-open");
                {
                    let (win, first) = (win.clone(), recording_of(found.iter().collect()));
                    show.connect_clicked(move |_| {
                        if let Some(p) = &first {
                            crate::dialogs::reveal(&win, crate::dialogs::Reveal::FileIn(p.clone()));
                        }
                    });
                }
                // both go to the After recording page with the recording finished here (the first one, itself: not one of
                // its ISO files finished with it): shown there, never the folder's newest in its place
                let recovered = recording_of(found.iter().filter(|f| f.finished()).collect());
                {
                    let (open_after, first) = (open_after.clone(), recovered.clone());
                    open.connect_clicked(move |_| {
                        if let Some(p) = &first {
                            crate::after_recording::want_open(p);
                        }
                        open_after();
                    });
                }
                {
                    // where the summary is made and shown
                    let (open_after, first) = (open_after.clone(), recovered);
                    ask.connect_clicked(move |_| {
                        if let Some(p) = &first {
                            crate::after_director::want_summary(p);
                            crate::after_recording::want_open(p);
                        }
                        open_after();
                    });
                }
                actions.append(&show);
                // (nothing to summarize or to open when nothing was recovered)
                if outcome == Outcome::Finished {
                    actions.append(&ask);
                    actions.append(&open);
                }
                foot.append(&actions);
                card.append(&foot);
            }
            holder.append(&card);
        })
    };
    // a scan: asks the engine, then reads and finishes off the GTK thread
    // (the scan, for itself to run once more: weak, so it does not keep itself alive)
    let scan_slot: Rc<RefCell<WeakScan>> = Rc::new(RefCell::new(std::rc::Weak::<Box<dyn Fn(bool)>>::new()));
    let scan: Rc<dyn Fn(bool)> = {
        let (found, folder, render, kept_for) = (found.clone(), folder.clone(), render.clone(), kept_for.clone());
        let on_found: Rc<dyn Fn()> = Rc::new(on_found);
        let shown = root.downgrade();
        let (one, scan_slot) = (one.clone(), scan_slot.clone());
        Rc::new(move |bring: bool| {
            if !one.start(bring) {
                return;
            }
            render();
            let dir = folder.borrow().clone();
            let (tx, rx) = async_channel::bounded::<(Scanned, recover::KeptFor)>(1);
            let scanner = scanner.clone();
            std::thread::spawn(move || {
                let _ = tx.send_blocking(scanner(&dir));
            });
            let (found, render, on_found, kept_for) = (found.clone(), render.clone(), on_found.clone(), kept_for.clone());
            let (one, scan_slot, unjudged, again_at) = (one.clone(), scan_slot.clone(), unjudged.clone(), again_at.clone());
            let shown = shown.clone();
            glib::spawn_future_local(async move {
                let new = rx.recv().await;
                // the one due starts now (the card keeps saying it is looking until no scan runs or is due)
                one.ended(|bring| {
                    let next = scan_slot.borrow().upgrade();
                    if let Some(next) = next {
                        next(bring);
                    }
                });
                let Ok((new, kept)) = new else {
                    render();
                    return;
                };
                kept_for.set(kept);
                // what it did not judge: said, and looked at again exactly when it can be (while the card is shown, or
                // when this scan was to bring the person here: the service came back after a crash)
                // (only the last scan's: an earlier one's look again is dropped, even when this one needs none)
                // (at the second the card says, never before it)
                let wait = new.again_in(QUIET_FOR).map(|wait| {
                    let (wait, at) = on_the_second(wait);
                    *again_at.borrow_mut() = at;
                    wait
                });
                let again = scan_slot.borrow().clone();
                // (a recording under way after the service came back: looked at when the page is shown again)
                let forced = bring && !new.unjudged.iter().any(|u| matches!(u, Unjudged::Busy(b) if *b != Busy::NotAnswering));
                look_again_in(&one, wait, move || {
                    if let (Some(scan), true) = (again.upgrade(), forced || shown.upgrade().is_some_and(|r| r.is_mapped())) {
                        scan(bring);
                    }
                });
                *unjudged.borrow_mut() = new.unjudged;
                let new = new.found;
                let any = !new.is_empty();
                {
                    let mut f = found.borrow_mut();
                    // newest first: the scan sorted them so, and each goes to the top
                    for n in new.into_iter().rev() {
                        f.retain(|o| o.path != n.path);
                        f.insert(0, n);
                    }
                }
                render();
                if any && bring {
                    on_found();
                }
            });
        })
    };
    render();
    *scan_slot.borrow_mut() = Rc::downgrade(&scan);
    scan(true);
    {
        let scan = scan.clone();
        root.connect_map(move |_| scan(false));
    }
    (root, scan)
}

/// The page's rules.
pub const CSS: &str = r#"
.recover-card { border-radius: 8px; background: @k_surface; border: 1px solid @k_border; }
.recover-body { padding: 24px 24px 20px 24px; }
.t17 { font-size: 17px; }
.recover-row { min-height: 44px; padding: 0 16px 0 12px; border-radius: 6px; background: @k_surface2; }
.recover-dot { border-radius: 3px; background: @k_teal; }
.recover-dot-bad { border-radius: 3px; background: @k_coral; }
.teal-fg { color: @k_teal; }
.coral-fg { color: @k_coral; }
.recover-foot { padding: 14px 24px 16px 24px; border-top: 1px solid @k_border; }
"#;

#[cfg(test)]
mod tests {
    /// What the card says of files not judged yet: one and many each in their own words, the count only with many
    /// (never "recording(s)", "file(s)", nor "1 recordings").
    #[test]
    fn one_file_and_many_are_said_in_their_own_words() {
        let (dir, at) = ("/v", "12:00:00");
        let z = Duration::ZERO;
        let cases = [
            (Unjudged::Recent { files: 1, soonest: z }, Unjudged::Recent { files: 3, soonest: z }),
            (Unjudged::Watching { files: 1, soonest: z }, Unjudged::Watching { files: 3, soonest: z }),
            (Unjudged::Changing { files: 1 }, Unjudged::Changing { files: 3 }),
            (Unjudged::Unlooked { files: 1, why: "EIO".into() }, Unjudged::Unlooked { files: 3, why: "EIO".into() }),
        ];
        for (one, many) in cases {
            let (o, m) = (unjudged_line(&one, dir, at), unjudged_line(&many, dir, at));
            assert!(!o.starts_with(|c: char| c.is_ascii_digit()) && !o.contains("(s)") && !o.contains("(ões)"), "{one:?}: {o}");
            assert!(m.starts_with("3 ") && !m.contains("(s)") && !m.contains("(ões)"), "{many:?}: {m}");
            assert!(o.contains(dir) && o.contains(at) && m.contains(dir) && m.contains(at));
        }
    }

    /// A recording starting, being stopped or being finished is still writing: its files are not touched.
    #[test]
    fn the_engine_is_writing_while_it_starts_stops_or_finishes() {
        assert!(writing(&json!({"recording": false})).is_none());
        for k in ["starting", "stopping", "finishing"] {
            assert!(writing(&json!({"recording": false, k: true})).is_some(), "{k}");
        }
        assert!(writing(&json!({"recording": true})).is_some());
        assert!(writing(&json!({})).is_some(), "an answer that does not say: writing");
    }
    use super::*;

    #[test]
    fn clock_reads_hours_minutes_seconds() {
        assert_eq!(clock(7092.4), "01:58:12");
        assert_eq!(clock(6.0), "00:00:06");
        assert_eq!(clock(-1.0), "00:00:00");
        // whole seconds that play, never more than there is (round 30: 42.59 s said 00:00:43)
        assert_eq!(clock(42.59), "00:00:42");
    }

    /// A fresh scratch folder for one test.
    fn folder(name: &str) -> PathBuf {
        let d = cast_core::testing::path(&format!("cast-recover-{name}"));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    /// The scan adopts the markers a write left behind when its process ended with its disk holding the write (round
    /// 35: SIGTERM with a stuck disk lost them).
    #[test]
    fn the_scan_adopts_markers_left_by_a_stuck_write() {
        use std::os::unix::fs::MetadataExt;
        let d = folder("marks-left");
        let rec = d.join("aula.mp4");
        std::fs::write(&rec, b"x").unwrap();
        let ino = std::fs::metadata(&rec).unwrap().ino();
        let mut child = std::process::Command::new("true").spawn().unwrap();
        let dead = child.id();
        child.wait().unwrap();
        let left = d.join(format!(".aula.mp4.marcadores.json.{dead}.tmp"));
        let list = serde_json::json!({"ino": ino, "marcadores": [{"at_s": 1.0, "label": "um"}, {"at_s": 2.0, "label": "dois"}]});
        std::fs::write(&left, serde_json::to_vec(&list).unwrap()).unwrap();
        let _ = scan_and_finish_with(&d, Engine::Idle, Duration::from_millis(100)).found;
        assert_eq!(cast_core::markers::read(&rec).len(), 2, "adopted");
        assert!(!left.exists());
        let _ = std::fs::remove_dir_all(&d);
    }

    /// A Kalango Cast recording of 5 s (tiny frames, a fragment every 2 s) whose writer is still open: what a live
    /// recording looks like on disk. Dropped without finishing, it is an interrupted one.
    fn recording(path: &Path) -> cast_mux::Writer {
        const PARAMS: &[u8] =
            &[0, 0, 0, 1, 0x67, 0x64, 0x00, 0x28, 0xac, 0xd9, 0x40, 0x78, 0x02, 0x27, 0xe5, 0x84, 0, 0, 0, 1, 0x68, 0xeb, 0xe3, 0xcb, 0x22, 0xc0];
        let video =
            cast_mux::VideoTrack { codec: cast_core::VideoCodec::H264, width: 640, height: 360, config: cast_mux::avc::avcc(PARAMS).unwrap() };
        let config = cast_mux::Config { video: Some(video), audio: vec![], fragment_ns: 2_000_000_000, sync: false };
        let mut w = cast_mux::Writer::create(path, &config, false).unwrap();
        for i in 0..150u64 {
            let key = i % 60 == 0;
            let nal = [0, 0, 0, 5, if key { 0x65 } else { 0x41 }, 1, 2, 3, 4];
            w.write_video(&nal, i * 33_333_333, key).unwrap();
        }
        w
    }

    /// Waits until no one holds the recording lock of `path` any more: its writer is gone, but a process another test
    /// starts at that moment holds a copy of every descriptor, and with it the lock, until it runs its program.
    fn released(path: &Path) {
        let until = std::time::Instant::now() + Duration::from_secs(120);
        while cast_mux::being_recorded(&std::fs::File::open(path).unwrap()) && std::time::Instant::now() < until {
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    /// Last written long ago (quiet: not a recording someone writes now, by its time).
    fn quiet(path: &Path) {
        let then = std::time::SystemTime::now() - Duration::from_secs(3600);
        std::fs::OpenOptions::new().write(true).open(path).unwrap().set_modified(then).unwrap();
    }

    fn finished(path: &Path) -> bool {
        cast_mux::inspect::inspect_file(path).unwrap().has_mfra
    }

    /// With the clock behind (a file's time after now: a machine whose clock is not set yet), what is being written is
    /// told by its lock and by watching it, never by the clock: an interrupted recording that stays still is finished;
    /// one a live recorder holds, or one that changes while watched, is left alone (round 32: with the clock 30 days
    /// behind, nothing was recovered, every file "being written").
    #[test]
    fn files_from_the_future_are_judged_by_their_lock_and_by_watching_them() {
        let d = folder("future");
        let ahead = std::time::SystemTime::now() + Duration::from_secs(30 * 24 * 3600);
        let set_ahead = |p: &Path| std::fs::OpenOptions::new().write(true).open(p).unwrap().set_modified(ahead).unwrap();
        // interrupted, still: finished
        let still = d.join("parada.mp4");
        drop(recording(&still));
        released(&still);
        set_ahead(&still);
        // a live recorder holds it: left alone
        let live = d.join("ao-vivo.mp4");
        let writer = recording(&live);
        set_ahead(&live);
        let live_before = std::fs::read(&live).unwrap();
        // interrupted, but something keeps writing to it (a copy coming in, without our lock): left alone
        let busy = d.join("copiando.mp4");
        drop(recording(&busy));
        released(&busy);
        set_ahead(&busy);
        let busy_before = std::fs::read(&busy).unwrap();
        let writing = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(true));
        let appender = {
            let (busy, writing) = (busy.clone(), writing.clone());
            std::thread::spawn(move || {
                let mut f = std::fs::OpenOptions::new().append(true).open(&busy).unwrap();
                while writing.load(std::sync::atomic::Ordering::Acquire) {
                    std::io::Write::write_all(&mut f, b"x").unwrap();
                    // (its time kept after now, as with the clock behind: only watching tells it changes)
                    f.set_modified(ahead).unwrap();
                    std::thread::sleep(Duration::from_millis(20));
                }
            })
        };
        // watched from one scan to the next: the first judges none (and returns at once, never waiting for them)
        let quiet = Duration::from_millis(400);
        let t = std::time::Instant::now();
        let first = scan_and_finish_with(&d, Engine::Idle, quiet);
        assert!(t.elapsed() < quiet, "the scan never waits for them: {:?}", t.elapsed());
        // (the one being written can be caught between a write and its time set again: changed a moment ago, then; either
        // way not judged)
        let pending = |s: &Scanned| -> usize {
            s.unjudged
                .iter()
                .map(|u| match u {
                    Unjudged::Watching { files, .. } | Unjudged::Changing { files } | Unjudged::Recent { files, .. } => *files,
                    _ => 99,
                })
                .sum()
        };
        assert!(first.found.is_empty(), "{first:?}");
        assert!(first.unjudged.iter().any(|u| matches!(u, Unjudged::Watching { soonest, .. } if *soonest <= quiet)), "{first:?}");
        assert_eq!(pending(&first), 2, "{first:?}");
        std::thread::sleep(quiet);
        let second = scan_and_finish_with(&d, Engine::Idle, quiet);
        writing.store(false, std::sync::atomic::Ordering::Release);
        appender.join().unwrap();
        assert_eq!(pending(&second), 1, "{second:?}");
        let found = second.found;
        assert_eq!(found.len(), 1, "{found:?}");
        assert!(found[0].path == still && found[0].result.is_ok() && finished(&still), "{found:?}");
        assert_eq!(std::fs::read(&live).unwrap(), live_before, "the live one untouched");
        assert!(std::fs::read(&busy).unwrap().starts_with(&busy_before), "the one changing untouched");
        assert!(!finished(&busy));
        // a folder where the only file from the future is one a live recorder holds: nothing to watch, no wait (its
        // lock says it is being written)
        let alone = folder("future-live");
        let other = recording(&alone.join("ao-vivo.mp4"));
        set_ahead(&alone.join("ao-vivo.mp4"));
        let t = std::time::Instant::now();
        assert!(scan_and_finish_with(&alone, Engine::Idle, Duration::from_secs(30)).found.is_empty());
        assert!(t.elapsed() < Duration::from_secs(20), "a file a live recorder writes is not watched: {:?}", t.elapsed());
        drop((writer, other));
    }

    /// A busy engine (recording, starting, not answering): nothing is touched, not even an interrupted recording; idle,
    /// that one is finished.
    #[test]
    fn nothing_is_touched_while_the_engine_may_write() {
        let d = folder("busy");
        // not a recording of ours: never touched
        std::fs::write(d.join("a.mp4"), b"\0\0\0\x08ftyp").unwrap();
        let cut = d.join("cut.mp4");
        drop(recording(&cut));
        released(&cut);
        quiet(&cut);
        let before = std::fs::read(&cut).unwrap();
        assert_eq!(scan_and_finish(&d, Engine::Busy(Busy::Recording)).unjudged, vec![Unjudged::Busy(Busy::Recording)], "it did not look");
        assert_eq!(std::fs::read(&cut).unwrap(), before, "untouched while the engine may write");
        let found = scan_and_finish(&d, Engine::Idle).found;
        assert_eq!(found.len(), 1, "{found:?}");
        assert!(found[0].path == cut && found[0].result.is_ok() && finished(&cut));
        assert_eq!(std::fs::read(d.join("a.mp4")).unwrap(), b"\0\0\0\x08ftyp");
        std::fs::remove_dir_all(&d).unwrap();
    }

    /// A recording another process is writing right now (the terminal's `kalango-cast record`, which the app's engine
    /// knows nothing of) is never touched, even quiet for long (a still screen with no sound writes nothing): its writer
    /// holds the recording lock. Once the writer is gone (a crash), it is finished.
    #[test]
    fn a_recording_being_written_elsewhere_is_left_alone() {
        let d = folder("live");
        let live = d.join("aula.mp4");
        let w = recording(&live);
        quiet(&live);
        let before = std::fs::read(&live).unwrap();
        assert!(scan_and_finish(&d, Engine::Idle).found.is_empty(), "a live recording is not an interrupted one");
        assert_eq!(std::fs::read(&live).unwrap(), before, "not a byte written into it");
        assert!(!d.join(KEEP_DIR).exists());
        drop(w);
        released(&live);
        let found = scan_and_finish(&d, Engine::Idle).found;
        assert_eq!(found.len(), 1, "its writer is gone: interrupted");
        assert!(finished(&live));
        std::fs::remove_dir_all(&d).unwrap();
    }

    /// The ISO sound tracks beside a recording (sound-only files) are finished too after a crash.
    #[test]
    fn an_interrupted_iso_track_is_finished_too() {
        let d = folder("iso");
        let iso = d.join("aula · ISO microfone.mp4");
        let config = cast_mux::Config {
            video: None,
            audio: vec![cast_mux::AudioTrack { channels: 2, pre_skip: 312, input_sample_rate: 48_000, name: "Microfone".into() }],
            fragment_ns: 2_000_000_000,
            sync: false,
        };
        let mut w = cast_mux::Writer::create(&iso, &config, false).unwrap();
        for i in 0..250u64 {
            w.write_audio(0, &[0xfc, 0xff, 0xfe, 1], i * 20_000_000, 960).unwrap();
        }
        drop(w);
        released(&iso);
        quiet(&iso);
        let found = scan_and_finish(&d, Engine::Idle).found;
        assert_eq!(found.len(), 1, "{found:?}");
        assert!(found[0].result.as_ref().is_ok_and(|r| r.duration_s > 3.9), "{found:?}");
        let i = cast_mux::inspect::inspect_file(&iso).unwrap();
        assert!(!i.is_unfinished() && i.movie_duration_ms > 0);
        std::fs::remove_dir_all(&d).unwrap();
    }

    /// A sound-only file of ours with nothing recorded (an ISO microphone track whose sound never came, left by a crash)
    /// is set aside at the scan (never deleted); the same file still being written stays, and so does another program's.
    #[test]
    fn an_empty_iso_track_left_by_a_crash_goes() {
        let d = folder("empty-iso");
        let config = cast_mux::Config {
            video: None,
            audio: vec![cast_mux::AudioTrack { channels: 2, pre_skip: 312, input_sample_rate: 48_000, name: "Microfone".into() }],
            fragment_ns: 2_000_000_000,
            sync: false,
        };
        let empty = d.join("aula · ISO microfone.mp4");
        drop(cast_mux::Writer::create(&empty, &config, false).unwrap());
        released(&empty);
        quiet(&empty);
        let live = d.join("viva · ISO microfone.mp4");
        let w = cast_mux::Writer::create(&live, &config, false).unwrap();
        quiet(&live);
        std::fs::write(d.join("outro.mp4"), b"\0\0\0\x08ftyp").unwrap();
        let found = scan_and_finish(&d, Engine::Idle).found;
        assert_eq!(found.len(), 1, "{found:?}");
        let moved = d.join(KEEP_DIR).join("aula · ISO microfone.mp4.vazio");
        assert_eq!((found[0].path.clone(), found[0].nothing.clone()), (empty.clone(), Some(Nothing::SetAside(moved.clone()))), "said where");
        assert!(!empty.exists() && moved.exists(), "the leftover was set aside, not deleted");
        assert!(live.exists(), "the one being written stays");
        assert!(d.join("outro.mp4").exists(), "another program's file stays");
        drop(w);
        std::fs::remove_dir_all(&d).unwrap();
    }

    /// A video of ours with only its header (stopped before its first piece, round 23) is set aside and said where, never
    /// "finished" to 0 s; an empty file (killed before its header) is said and left there.
    #[test]
    fn a_header_only_video_goes_and_an_empty_file_is_said() {
        let d = folder("header-only");
        let config = cast_mux::Config {
            video: Some(cast_mux::VideoTrack {
                codec: cast_core::VideoCodec::H264,
                width: 640,
                height: 360,
                config: cast_mux::avc::avcc(&[0, 0, 0, 1, 0x67, 0x64, 0x00, 0x28, 0xac, 0, 0, 0, 1, 0x68, 0xeb]).unwrap(),
            }),
            audio: vec![],
            fragment_ns: 2_000_000_000,
            sync: false,
        };
        let header = d.join("header.mp4");
        drop(cast_mux::Writer::create(&header, &config, false).unwrap());
        released(&header);
        quiet(&header);
        let zero = d.join("zero.mp4");
        std::fs::write(&zero, b"").unwrap();
        quiet(&zero);
        let mut found = scan_and_finish(&d, Engine::Idle).found;
        found.sort_by(|a, b| a.path.cmp(&b.path));
        let said: Vec<_> = found.iter().map(|f| (f.path.file_name().unwrap().to_string_lossy().to_string(), f.nothing.clone())).collect();
        let moved = d.join(KEEP_DIR).join("header.mp4.vazio");
        assert_eq!(said, vec![("header.mp4".to_string(), Some(Nothing::SetAside(moved.clone()))), ("zero.mp4".to_string(), Some(Nothing::Empty))]);
        assert!(!header.exists() && moved.exists() && zero.exists());
        std::fs::remove_dir_all(&d).unwrap();
    }

    /// One broken file never stops the scan (round 25: a file with an empty `tkhd` killed the scan's thread and only the
    /// first of six recordings was finished): each file is looked at on its own, the broken ones left as they are.
    #[test]
    fn a_broken_file_does_not_stop_the_others() {
        let d = folder("broken");
        let mut cuts = Vec::new();
        for k in 0..6 {
            let cut = d.join(format!("aula {k}.mp4"));
            drop(recording(&cut));
            released(&cut);
            quiet(&cut);
            cuts.push(cut);
        }
        // a copy of one with its tkhd made empty (8 bytes, the rest a skip box), and one whose moov claims the whole file
        let data = std::fs::read(&cuts[0]).unwrap();
        let tkhd = data.windows(4).position(|w| w == b"tkhd").unwrap() - 4;
        let size = u32::from_be_bytes(data[tkhd..tkhd + 4].try_into().unwrap());
        let mut empty_tkhd = data.clone();
        empty_tkhd[tkhd..tkhd + 4].copy_from_slice(&8u32.to_be_bytes());
        empty_tkhd[tkhd + 8..tkhd + 12].copy_from_slice(&(size - 8).to_be_bytes());
        empty_tkhd[tkhd + 12..tkhd + 16].copy_from_slice(b"skip");
        let ftyp = u32::from_be_bytes(data[0..4].try_into().unwrap()) as usize;
        let mut claims = data.clone();
        claims[ftyp..ftyp + 4].copy_from_slice(&((data.len() - ftyp) as u32).to_be_bytes());
        // and one whose reading breaks (a panic: the tests' stand-in, `look_at`), first in the folder's order
        for (name, bytes) in [("0 vazio tkhd.mp4", &empty_tkhd), ("0 moov tudo.mp4", &claims), ("quebra-a-leitura.mp4", &data)] {
            std::fs::write(d.join(name), bytes).unwrap();
            quiet(&d.join(name));
        }
        let found = scan_and_finish(&d, Engine::Idle).found;
        assert!(cuts.iter().all(|c| finished(c)), "{found:?}");
        assert_eq!(found.iter().filter(|f| f.result.is_ok()).count(), 6, "{found:?}");
        let broke = found.iter().find(|f| f.path.ends_with("quebra-a-leitura.mp4")).expect("the broken one is said");
        assert_eq!(broke.result.as_ref().unwrap_err(), tr("it could not be read (left as it is)"));
        assert_eq!(std::fs::read(d.join("0 moov tudo.mp4")).unwrap(), claims, "never deleted nor changed");
        assert_eq!(std::fs::read(d.join("0 vazio tkhd.mp4")).unwrap(), empty_tkhd);
        std::fs::remove_dir_all(&d).unwrap();
    }

    /// A recording of ours, never finished, that the recovery will not finish (its first fragment out of turn: nothing
    /// that plays) is listed with why, never skipped silently (round 27: a 28 s recording was not even listed); left as
    /// it is.
    #[test]
    fn a_recording_that_is_not_finished_is_listed_with_why() {
        let d = folder("refused");
        let cut = d.join("aula.mp4");
        drop(recording(&cut));
        released(&cut);
        let mut data = std::fs::read(&cut).unwrap();
        let moof = data.windows(4).position(|w| w == b"moof").unwrap() - 4;
        // the first fragment's sequence number: 7, out of turn
        data[moof + 20..moof + 24].copy_from_slice(&7u32.to_be_bytes());
        std::fs::write(&cut, &data).unwrap();
        quiet(&cut);
        let found = scan_and_finish(&d, Engine::Idle).found;
        assert_eq!(found.len(), 1, "{found:?}");
        assert_eq!(found[0].result.as_ref().unwrap_err(), tr("nothing that plays was recorded in it"));
        assert_eq!(std::fs::read(&cut).unwrap(), data, "left as it is");
        std::fs::remove_dir_all(&d).unwrap();
    }

    /// A file that cannot be read (another's, mode 000) is said apart, "not read", never as a recording of ours not
    /// recovered; left as it is (round 28).
    #[test]
    fn an_unreadable_file_is_said_apart() {
        use std::os::unix::fs::PermissionsExt;
        let d = folder("unreadable");
        let theirs = d.join("deles.mp4");
        std::fs::write(&theirs, b"\0\0\0\x08ftyp").unwrap();
        quiet(&theirs);
        std::fs::set_permissions(&theirs, std::fs::Permissions::from_mode(0o000)).unwrap();
        let found = scan_and_finish(&d, Engine::Idle).found;
        std::fs::set_permissions(&theirs, std::fs::Permissions::from_mode(0o600)).unwrap();
        assert_eq!(found.len(), 1, "{found:?}");
        assert!(matches!(found[0].nothing, Some(Nothing::Unreadable(_))), "{found:?}");
        assert_eq!(std::fs::read(&theirs).unwrap(), b"\0\0\0\x08ftyp");
        std::fs::remove_dir_all(&d).unwrap();
    }

    /// The card says what the scan did: finished (the shield), only set aside (nothing was finished: round 29 said "the
    /// files are already finished"), or nothing recovered.
    #[test]
    fn the_card_says_what_the_scan_did() {
        let f = |result: Result<Recovered, String>, nothing: Option<Nothing>| Found { path: PathBuf::from("a.mp4"), when: 0, result, nothing };
        let done = Recovered { duration_s: 3.0, cut_bytes: 0, kept: None, sound_only: false };
        let aside = || f(Err(String::new()), Some(Nothing::SetAside(PathBuf::from(".recuperação/a.mp4.vazio"))));
        let refused = || f(Err("no".into()), None);
        assert_eq!(Outcome::of(&[]), Outcome::Clean);
        assert_eq!(Outcome::of(&[f(Ok(done.clone()), None), aside(), refused()]), Outcome::Finished);
        assert_eq!(Outcome::of(&[aside()]), Outcome::NothingRecorded);
        assert_eq!(Outcome::of(&[aside(), f(Err(String::new()), Some(Nothing::Empty))]), Outcome::NothingRecorded);
        // something in one of them, nothing finished: not "nothing was recorded"
        assert_eq!(Outcome::of(&[aside(), refused()]), Outcome::NothingRecovered);
        assert_eq!(Outcome::of(&[refused(), f(Err("x".into()), Some(Nothing::Unreadable("x".into())))]), Outcome::NothingRecovered);
    }

    /// "Open in After recording" and "Show in folder" go to the recording itself: with the ISO track on, its ISO files
    /// (finished with it, newer or listed first) were opened in its place.
    #[test]
    fn the_recording_itself_is_opened_not_its_iso_files() {
        let d = Path::new("/v/Cast");
        let f = |name: &str| Found {
            path: d.join(name),
            when: 0,
            result: Ok(Recovered { duration_s: 3.0, cut_bytes: 0, kept: None, sound_only: false }),
            nothing: None,
        };
        let names = ["Cast 1 · ISO tela Virtual-1.mp4", "Cast 1 · ISO microfone.mp4", "Cast 1.mp4", "Cast 1 · 9x16.mp4"];
        let all: Vec<Found> = names.iter().map(|n| f(n)).collect();
        assert_eq!(recording_of(all.iter().collect()), Some(d.join("Cast 1.mp4")));
        // a name with " · " in it is still a recording; its own ISO file is not
        let dotted = [f("Aula · parte 2 · ISO microfone.mp4"), f("Aula · parte 2.mp4")];
        assert_eq!(recording_of(dotted.iter().collect()), Some(d.join("Aula · parte 2.mp4")));
        // only ISO files there (the recording was not interrupted, or is elsewhere): the first one
        let alone = [f("Cast 2 · ISO microfone.mp4")];
        assert_eq!(recording_of(alone.iter().collect()), Some(d.join("Cast 2 · ISO microfone.mp4")));
        // two recordings: the newest (the first), itself
        let two = [f("Cast 4 · ISO microfone.mp4"), f("Cast 4.mp4"), f("Cast 3.mp4")];
        assert_eq!(recording_of(two.iter().collect()), Some(d.join("Cast 4.mp4")));
        assert_eq!(recording_of(Vec::new()), None);
    }

    /// The card's heading speaks of our recordings only; files it could not read are said apart (round 34: with only an
    /// unreadable file, "the recording stopped mid way" was said above a row saying nobody knows whose it is).
    #[test]
    fn the_heading_speaks_only_of_our_recordings() {
        let f = |result: Result<Recovered, String>, nothing: Option<Nothing>| Found { path: PathBuf::from("a.mp4"), when: 0, result, nothing };
        let done = || f(Ok(Recovered { duration_s: 3.0, cut_bytes: 0, kept: None, sound_only: false }), None);
        let aside = || f(Err(String::new()), Some(Nothing::SetAside(PathBuf::from(".recuperação/a.mp4.vazio"))));
        let unreadable = || f(Err("x".into()), Some(Nothing::Unreadable("Permissão negada".into())));
        let folder = Path::new("/home/a/Videos");
        let stopped = trf(
            "{when} · the recording stopped mid way (the computer, the session or the service went down). None of these files could be finished.",
            &[("when", String::new())],
        );
        let mid_way = stopped.split(" (").next().unwrap().trim_start_matches(" · ").to_string();
        // only unreadable files: nothing said of a recording
        assert_eq!(Outcome::of_all(&[unreadable()]), Outcome::OnlyUnreadable);
        assert_eq!(Outcome::of(&[unreadable(), unreadable()]), Outcome::Clean, "none of ours");
        let (t, s) = heading(&[unreadable()], folder, false, &[], "");
        assert_eq!(t, tr("Some files in the recordings folder could not be read"));
        assert!(!s.contains(&mid_way) && !t.contains(tr("The previous session ended suddenly")), "{t} / {s}");
        // with ours, the heading is of ours: finished all well (the unreadable one does not make it "not all well")
        let (t, _) = heading(&[unreadable(), done()], folder, false, &[], "");
        assert_eq!(t, tr("The previous session ended suddenly: its recordings were finished up to their last saved piece"));
        assert_eq!(Outcome::of_all(&[unreadable(), aside()]), Outcome::NothingRecorded, "not \"nothing could be recovered\"");
        let (t, _) = heading(&[unreadable(), aside()], folder, true, &[], "");
        assert_eq!(t, tr("The previous session ended suddenly before anything was recorded"));
        assert_eq!(heading(&[], folder, false, &[], "").0, tr("At most the last piece is lost"));
        // still looking: never "no interrupted recording" before the scan ends (round 35); what it found so far is said
        assert_eq!(heading(&[], folder, true, &[], "").0, tr("Looking for interrupted recordings…"));
        assert_ne!(heading(&[], folder, true, &[], "").1, heading(&[], folder, false, &[], "").1, "never said clean while looking");
        // a folder it could not look at (the service was writing a file) is never said clean (round 36)
        let (t, sub) = heading(&[], folder, false, &[Unjudged::Busy(Busy::Recording)], "12:00:03");
        assert_eq!(t, tr("Not looked yet: a recording is under way"));
        assert!(sub.contains(&folder.display().to_string()), "{sub}");
        assert_ne!(sub, heading(&[], folder, false, &[], "").1);
        assert_eq!(heading(&[unreadable()], folder, true, &[], "").0, tr("Some files in the recordings folder could not be read"));
    }

    /// The claims of a footer: for each group sentence, the names it lists (None: no such sentence).
    fn claims(footer_text: &str) -> Vec<(Group, Vec<String>)> {
        let label = |key: &str, dir: bool| {
            let mut args = vec![("names", "\u{1}".to_string())];
            if dir {
                args.push(("dir", KEEP_DIR.to_string()));
            }
            trf(key, &args).split('\u{1}').next().unwrap().to_string()
        };
        let labels = [
            (Group::Finished, label("Finished (the index was written again, nothing re-encoded): {names}.", false)),
            (Group::Moved, label("Moved to “{dir}” (nothing was recorded in them): {names}.", true)),
            (Group::Empty, label("Left where they are, empty (0 bytes; kalango-cast recover sets them aside): {names}.", false)),
            (Group::Left, label("Left as they were (each one says why): {names}.", false)),
        ];
        let mut found: Vec<(usize, Group, usize)> =
            labels.iter().filter_map(|(g, l)| footer_text.find(l.as_str()).map(|at| (at, *g, at + l.len()))).collect();
        found.sort_by_key(|f| f.0);
        let mut out = Vec::new();
        for (k, (_, group, from)) in found.iter().enumerate() {
            // the names run until the sentence's end: the next group sentence, or the keep folder's
            let until = found.get(k + 1).map_or_else(|| footer_text[*from..].find(". ").map_or(footer_text.len(), |e| from + e), |n| n.0);
            let list = footer_text[*from..until].trim().trim_end_matches('.');
            out.push((*group, list.split(", ").map(str::to_string).collect()));
        }
        out
    }

    /// Every sentence of the footer is true of exactly the files it names, for every mix of outcomes (one, two or none
    /// of each: finished, finished with its torn tail kept, set aside, empty and left there, unreadable, refused): each
    /// file is named once, in the sentence of what happened to it, and its row says the same thing; the keep folder's
    /// sentence comes only when something went there (round 33: "the ones in which nothing was recorded were moved"
    /// with an empty file left where it was; round 32's test checked a phrase, not who it was about).
    #[test]
    fn every_footer_sentence_is_true_of_exactly_the_files_it_names() {
        let ok = |kept: bool| {
            Ok(Recovered {
                duration_s: 3.0,
                cut_bytes: if kept { 9 } else { 0 },
                kept: kept.then(|| PathBuf::from(".recuperação/x.cauda")),
                sound_only: false,
            })
        };
        let make = |kind: usize, n: usize| {
            let path = PathBuf::from(format!("k{kind}-{n}.mp4"));
            let (result, nothing) = match kind {
                0 => (ok(false), None),
                1 => (ok(true), None),
                2 => (Err(String::new()), Some(Nothing::SetAside(PathBuf::from(format!(".recuperação/k2-{n}.mp4.vazio"))))),
                3 => (Err(String::new()), Some(Nothing::Empty)),
                4 => (Err("x".into()), Some(Nothing::Unreadable("x".into()))),
                _ => (Err("nada que toque foi gravado nele".into()), None),
            };
            Found { path, when: 0, result, nothing }
        };
        let moved_prefix =
            tr("Nothing was recorded in it (it stopped before its first piece): moved to {path}").split("{path}").next().unwrap().to_string();
        let empty_row = tr("Empty: nothing was recorded in it (left there; kalango-cast recover sets it aside)").to_string();
        let refused_prefix = tr("Could not be finished: {why}").split("{why}").next().unwrap().to_string();
        let unreadable_prefix = tr("Could not be read ({why}): left as it is; whose it is is not known").split("{why}").next().unwrap().to_string();
        let mut mixes = 0;
        for code in 1..3usize.pow(6) {
            let counts: Vec<usize> = (0..6).map(|k| code / 3usize.pow(k as u32) % 3).collect();
            let found: Vec<Found> = (0..6).flat_map(|k| (0..counts[k]).map(move |n| (k, n))).map(|(k, n)| make(k, n)).collect();
            let text = footer(&found, recover::KeptFor::Week);
            let claims = claims(&text);
            // each file named once, in its own group's sentence
            for f in &found {
                let name = file_name(&f.path);
                let named: Vec<Group> = claims.iter().filter(|(_, names)| names.contains(&name)).map(|(g, _)| *g).collect();
                assert_eq!(named, [f.group()], "{name} in {counts:?}: {text}");
                // and its row says the same of it
                let (row, row_ok) = row_text(f);
                match f.group() {
                    Group::Finished => assert!(row_ok, "{row}"),
                    Group::Moved => assert!(row.starts_with(&moved_prefix) && row_ok, "{row}"),
                    Group::Empty => assert_eq!(row, empty_row),
                    Group::Left => assert!(!row_ok && (row.starts_with(&refused_prefix) || row.starts_with(&unreadable_prefix)), "{row}"),
                }
            }
            // every name a sentence lists is a file of that group (no sentence about a file it is not true of)
            for (group, names) in &claims {
                for name in names {
                    let f = found.iter().find(|f| &file_name(&f.path) == name).unwrap_or_else(|| panic!("{name} named, not found: {text}"));
                    assert_eq!(f.group(), *group, "{name} in {counts:?}: {text}");
                }
            }
            // the keep folder's sentence only when something went there
            let stays = trf("What went to “{dir}” stays there for 7 days.", &[("dir", KEEP_DIR.to_string())]);
            assert_eq!(text.contains(&stays), counts[1] > 0 || counts[2] > 0, "{counts:?}: {text}");
            mixes += 1;
        }
        assert_eq!(mixes, 728);
        // at the edge of what one sentence names, for every kind, with another kind beside it: exactly NAMES_MAX all
        // named (never "and 0 more": round 34's `<` survived); one more, NAMES_MAX named and the rest counted; and
        // far beyond, still NAMES_MAX named
        let more = |names: &[String], n: usize| trf("{names} and {n} more", &[("names", names.join(", ")), ("n", n.to_string())]);
        for kind in 0..6 {
            for size in [NAMES_MAX - 1, NAMES_MAX, NAMES_MAX + 1, NAMES_MAX + 3] {
                let mut found: Vec<Found> = (0..size).map(|n| make(kind, n)).collect();
                found.push(make((kind + 2) % 6, 0));
                let text = footer(&found, recover::KeptFor::Week);
                let names: Vec<String> = (0..size).map(|n| format!("k{kind}-{n}.mp4")).collect();
                let shown = size.min(NAMES_MAX);
                for name in &names[..shown] {
                    assert!(text.contains(name.as_str()), "{kind} × {size}: {name} not named: {text}");
                }
                for name in &names[shown..] {
                    assert!(!text.contains(name.as_str()), "{kind} × {size}: {name} named past {NAMES_MAX}: {text}");
                }
                if size > NAMES_MAX {
                    assert!(text.contains(&more(&names[..NAMES_MAX], size - NAMES_MAX)), "{kind} × {size}: {text}");
                } else {
                    assert!(text.contains(&format!("{}.", names.join(", "))), "{kind} × {size}: all named, then the sentence ends: {text}");
                    assert!(!text.contains(&more(&names[..shown], 0)), "{kind} × {size}: \"and 0 more\": {text}");
                }
            }
        }
        // how long what went there stays, as it does on that disk with that clock
        let set_aside = [make(2, 0)];
        let later =
            trf("What went to “{dir}” stays there for 7 days counted from when this computer's clock is set and agrees with the disk's (it does not now).", &[("dir", KEEP_DIR.to_string())]);
        let hand = trf(
            "What went to “{dir}” stays there until it is deleted by hand (on this disk its age cannot be told).",
            &[("dir", KEEP_DIR.to_string())],
        );
        assert!(footer(&set_aside, recover::KeptFor::OnceTheClockIsSet).contains(&later));
        assert!(footer(&set_aside, recover::KeptFor::ByHand).contains(&hand));
        assert_eq!(recover::kept_for_with(Some(recover::MSDOS_TYPE), true), recover::KeptFor::ByHand);
        assert_eq!(recover::kept_for_with(Some(recover::EXFAT_TYPE), true), recover::KeptFor::ByHand);
        assert_eq!(recover::kept_for_with(None, true), recover::KeptFor::ByHand);
        assert_eq!(recover::kept_for_with(Some(0xef53), false), recover::KeptFor::OnceTheClockIsSet);
        assert_eq!(recover::kept_for_with(Some(0xef53), true), recover::KeptFor::Week);
    }

    /// One scan at a time: asked while one runs, it waits; one more runs after it, bringing the person to the page if any
    /// of the asks did, however many asked (the page shown again and again: round 25's pile of threads).
    #[test]
    fn one_scan_at_a_time() {
        let one = OneAtATime::default();
        assert!(!one.busy());
        assert!(one.start(false), "the first starts");
        assert!(!one.start(false) && !one.start(true) && !one.start(false), "the others wait");
        assert_eq!(one.done(), Some(true), "one more, bringing the person there");
        assert!(one.start(true));
        assert_eq!(one.done(), None, "nobody asked meanwhile");
        assert!(one.start(false));
        assert!(!one.start(false));
        assert_eq!(one.done(), Some(false));
    }

    /// The card says it is looking while a scan runs or one is due after it, and only then (round 36: a flag of its own
    /// was cleared after the queued scan had started, and the card said "no interrupted recording" while that scan was
    /// finding the one a crash had just torn).
    #[test]
    fn the_card_looks_until_no_scan_runs_or_is_due() {
        let one = OneAtATime::default();
        assert!(one.start(false));
        assert!(one.busy());
        assert!(!one.start(true), "asked again meanwhile: due after it");
        assert!(one.busy());
        let mut restarted = None;
        one.ended(|bring| {
            restarted = Some(bring);
            assert!(one.start(bring), "the one due starts");
        });
        assert_eq!(restarted, Some(true));
        assert!(one.busy(), "the queued scan runs: still looking");
        assert!(!one.start(false) && !one.start(false), "two more asks: one is due");
        one.ended(|bring| assert!(one.start(bring)));
        assert!(one.busy());
        one.ended(|_| panic!("nothing more is due"));
        assert!(!one.busy(), "done: what it found is said");
    }

    /// A file dated after now is judged only once it has stayed the same for the whole watch, counted from its last
    /// change: never at the next scan when that comes sooner, never by the time it was first seen when it changed since.
    #[test]
    fn a_watch_counts_from_the_last_change() {
        let d = folder("watch-from-change");
        let ahead = d.join("ahead.mp4");
        drop(recording(&ahead));
        released(&ahead);
        let later = std::time::SystemTime::now() + Duration::from_secs(3600);
        let touch = || {
            let f = std::fs::OpenOptions::new().append(true).open(&ahead).unwrap();
            use std::io::Write as _;
            (&f).write_all(b"x").unwrap();
            f.set_modified(later).unwrap();
        };
        std::fs::OpenOptions::new().write(true).open(&ahead).unwrap().set_modified(later).unwrap();
        let watch = Duration::from_secs(1);
        let first_seen = std::time::Instant::now();
        let s = scan_and_finish_with(&d, Engine::Idle, watch);
        assert!(matches!(s.unjudged.as_slice(), [Unjudged::Watching { files: 1, .. }]), "{s:?}");
        // looked at again sooner: still watched, with less left
        let s = scan_and_finish_with(&d, Engine::Idle, watch);
        assert!(s.found.is_empty(), "judged before the watch is over: {s:?}");
        assert!(matches!(s.unjudged.as_slice(), [Unjudged::Watching { files: 1, soonest }] if *soonest < watch), "{s:?}");
        // changed past the middle of the watch, then looked at once the watch from the first look is over (not the one
        // from the change): still watched
        std::thread::sleep(watch * 6 / 10);
        touch();
        let s = scan_and_finish_with(&d, Engine::Idle, watch);
        assert_eq!(s.unjudged, vec![Unjudged::Changing { files: 1 }], "{s:?}");
        std::thread::sleep(watch * 6 / 10);
        assert!(first_seen.elapsed() >= watch);
        let s = scan_and_finish_with(&d, Engine::Idle, watch);
        assert!(s.found.is_empty(), "judged by the time it was first seen: {s:?}");
        assert!(matches!(s.unjudged.as_slice(), [Unjudged::Watching { files: 1, .. }]), "{s:?}");
        // the whole watch from the change: judged
        std::thread::sleep(s.again_in(watch).unwrap());
        let s = scan_and_finish_with(&d, Engine::Idle, watch);
        assert!(s.unjudged.is_empty() && s.found.len() == 1 && s.found[0].result.is_ok(), "{s:?}");
        let _ = std::fs::remove_dir_all(&d);
    }

    /// Only the last scan's look again runs (round 39: each scan set a timer of its own and none was dropped, so two
    /// asks at the start kept two chains of scans going, back to back, forever).
    #[test]
    fn only_the_last_look_again_runs() {
        let one = OneAtATime::default();
        let first = one.arm();
        let second = one.arm();
        assert!(!one.still_armed(first), "replaced");
        assert!(one.still_armed(second));
        assert!(one.still_armed(second), "until another is asked for");
        let third = one.arm();
        assert!(!one.still_armed(second) && one.still_armed(third));
        // on a main loop of the test's own: of three asks, only the last runs; one asking for none drops the one before
        let ctx = glib::MainContext::new();
        let _owner = ctx.acquire().unwrap();
        ctx.with_thread_default(|| {
            let one = Rc::new(OneAtATime::default());
            let ran = Rc::new(RefCell::new(Vec::new()));
            for n in 1..=3 {
                let ran = ran.clone();
                look_again_in(&one, Some(Duration::from_millis(30 + 10 * n)), move || ran.borrow_mut().push(n));
            }
            let run_for = |d: Duration| {
                let end = std::time::Instant::now() + d;
                while std::time::Instant::now() < end {
                    ctx.iteration(false);
                    std::thread::sleep(Duration::from_millis(2));
                }
            };
            run_for(Duration::from_millis(200));
            assert_eq!(*ran.borrow(), vec![3], "only the last");
            let r = ran.clone();
            look_again_in(&one, Some(Duration::from_millis(30)), move || r.borrow_mut().push(4));
            look_again_in(&one, None, || panic!("none asked"));
            run_for(Duration::from_millis(150));
            assert_eq!(*ran.borrow(), vec![3], "dropped by a scan that needs none");
            // one asked, already waiting (its wait has begun), then another: only the other runs (round 40's mutant:
            // whether it is still the one asked for, read before the wait, let the first run too)
            let r = ran.clone();
            look_again_in(&one, Some(Duration::from_millis(60)), move || r.borrow_mut().push(5));
            run_for(Duration::from_millis(20));
            let r = ran.clone();
            look_again_in(&one, Some(Duration::from_millis(60)), move || r.borrow_mut().push(6));
            run_for(Duration::from_millis(250));
            assert_eq!(*ran.borrow(), vec![3, 6], "the one asked before, already waiting, is dropped");
        })
        .unwrap();
    }

    /// Scans that each ask to look again, asked twice at the start and again while their waits run: one chain of
    /// scans, never two (round 39: two chains ran back to back forever).
    #[test]
    fn the_scans_never_pile_up_into_chains() {
        let ctx = glib::MainContext::new();
        let _owner = ctx.acquire().unwrap();
        ctx.with_thread_default(|| {
            let one = Rc::new(OneAtATime::default());
            let runs: Rc<RefCell<Vec<std::time::Instant>>> = Rc::new(RefCell::new(Vec::new()));
            // a scan: noted, then it asks to look again in 30 ms (as a scan that left something unjudged does)
            type Chain = Rc<RefCell<Option<Rc<dyn Fn()>>>>;
            let chain: Chain = Rc::new(RefCell::new(None));
            let step: Rc<dyn Fn()> = {
                let (one, runs, chain) = (one.clone(), runs.clone(), chain.clone());
                Rc::new(move || {
                    runs.borrow_mut().push(std::time::Instant::now());
                    let next = chain.borrow().clone();
                    look_again_in(&one, Some(Duration::from_millis(30)), move || {
                        if let Some(next) = next {
                            next();
                        }
                    });
                })
            };
            *chain.borrow_mut() = Some(step.clone());
            let run_for = |d: Duration| {
                let end = std::time::Instant::now() + d;
                while std::time::Instant::now() < end {
                    ctx.iteration(false);
                    std::thread::sleep(Duration::from_millis(1));
                }
            };
            step();
            run_for(Duration::from_millis(10));
            step();
            run_for(Duration::from_millis(15));
            step();
            run_for(Duration::from_millis(400));
            *chain.borrow_mut() = None;
            let runs = runs.borrow();
            // (three asked by hand, then one every 30 ms at most)
            assert!(runs.len() <= 3 + 400 / 30 + 1, "{} scans in 400 ms: chains piled up", runs.len());
            for w in runs[3..].windows(2) {
                assert!(w[1] - w[0] >= Duration::from_millis(25), "two scans back to back: {:?}", w[1] - w[0]);
            }
        })
        .unwrap();
    }

    /// A look again is taken up to the next whole second of the clock: never sooner than asked, less than a second
    /// later, and on the second exactly.
    #[test]
    fn a_look_again_lands_on_the_second_it_says() {
        assert_eq!(up_to_second(0, Duration::ZERO), Duration::ZERO);
        assert_eq!(up_to_second(0, Duration::from_secs(3)), Duration::from_secs(3));
        assert_eq!(up_to_second(100_000, Duration::from_millis(250)), Duration::from_millis(900));
        assert_eq!(up_to_second(900_000, Duration::from_millis(250)), Duration::from_millis(1100));
        assert_eq!(up_to_second(999_999, Duration::from_secs(10)), Duration::from_micros(10_000_001));
        for into in [0u32, 1, 250_000, 500_000, 999_999] {
            for ms in [0u64, 1, 250, 999, 1000, 3000, 10_250] {
                let w = up_to_second(into, Duration::from_millis(ms));
                assert!(w >= Duration::from_millis(ms) && w < Duration::from_millis(ms) + Duration::from_secs(1), "{into} {ms}: {w:?}");
                assert_eq!((u128::from(into) + w.as_micros()) % 1_000_000, 0, "{into} {ms}: {w:?}");
            }
        }
        let (w, at) = on_the_second(Duration::from_millis(1500));
        assert!(w >= Duration::from_millis(1500) && w < Duration::from_millis(2500), "{w:?}");
        assert_eq!(at.len(), 8, "{at}");
    }

    /// A recording dated after now that is finished is not watched at all, and one judged once is judged at once at the
    /// next scans while it stays the same (round 40: each time the page appeared, a finished one dated after now was
    /// watched for the whole wait again).
    #[test]
    fn a_file_dated_after_now_is_watched_once() {
        let d = folder("future-once");
        let later = std::time::SystemTime::now() + Duration::from_secs(3600);
        let set_later = |p: &Path| std::fs::OpenOptions::new().write(true).open(p).unwrap().set_modified(later).unwrap();
        let done = d.join("pronta.mp4");
        recording(&done).finish().unwrap();
        released(&done);
        set_later(&done);
        let watch = Duration::from_millis(300);
        let s = scan_and_finish_with(&d, Engine::Idle, watch);
        assert!(s.found.is_empty() && s.unjudged.is_empty(), "a finished one is not watched: {s:?}");
        // an interrupted one: watched once, then finished, and from then on never watched again (the page shown again)
        let cut = d.join("cortada.mp4");
        drop(recording(&cut));
        released(&cut);
        set_later(&cut);
        let s = scan_and_finish_with(&d, Engine::Idle, watch);
        assert!(matches!(s.unjudged.as_slice(), [Unjudged::Watching { files: 1, .. }]), "{s:?}");
        std::thread::sleep(watch);
        let s = scan_and_finish_with(&d, Engine::Idle, watch);
        assert!(s.unjudged.is_empty() && s.found.len() == 1 && finished(&cut), "judged once quiet: {s:?}");
        set_later(&cut);
        for _ in 0..3 {
            let s = scan_and_finish_with(&d, Engine::Idle, watch);
            assert!(s.unjudged.is_empty() && s.found.is_empty(), "never watched again: {s:?}");
        }
        // one judged quiet that stays the same (one the recovery leaves as it is) is quiet at once at every later look,
        // and watched again only once it changes
        let p = d.join("igual.mp4");
        let sig = (1, 2, 3, 4, 5, 6);
        assert_eq!(watch_once(&p, sig, watch), Watch::Since(watch));
        std::thread::sleep(watch);
        for _ in 0..3 {
            assert_eq!(watch_once(&p, sig, watch), Watch::Quiet);
            forget_watched_in(&d, std::slice::from_ref(&p));
        }
        assert_eq!(watch_once(&p, (9, 2, 3, 4, 5, 6), watch), Watch::Changed);
        forget_watched_in(&d, &[]);
        assert_eq!(watch_once(&p, sig, watch), Watch::Since(watch), "forgotten once no longer listed");
        forget_watched_in(&d, &[]);
        let _ = std::fs::remove_dir_all(&d);
    }

    /// (reads, bytes read) of this thread so far, as the kernel counts them.
    fn reads() -> (u64, u64) {
        let text = std::fs::read_to_string("/proc/thread-self/io").unwrap();
        let of = |k: &str| text.lines().find_map(|l| l.strip_prefix(k)).unwrap().trim().parse::<u64>().unwrap();
        (of("syscr:"), of("rchar:"))
    }

    /// The files the scan only asks whether they are finished (changed a moment ago, or dated after now) are read within
    /// the recovery's bounds: one that is not ours is left at its index, however long what follows (half a million
    /// boxes, here) or however large the index it claims; one that breaks the reading, or is only noise, stops nothing: the
    /// interrupted recording beside them is still found (round 40: they were read with no bound and outside the guard).
    #[test]
    fn a_foreign_or_corrupt_file_is_read_within_bounds() {
        use std::os::unix::fs::FileExt;
        let bx = |kind: &[u8; 4], body: &[u8]| [&(8 + body.len() as u32).to_be_bytes()[..], kind, body].concat();
        let ftyp = bx(b"ftyp", b"isom\0\0\0\0isom");
        for (which, ahead) in [("recent", false), ("ahead", true)] {
            let d = folder(&format!("bounds-{which}"));
            let when = std::time::SystemTime::now() + Duration::from_secs(3600);
            let dated = |p: &Path| {
                if ahead {
                    std::fs::OpenOptions::new().write(true).open(p).unwrap().set_modified(when).unwrap();
                }
            };
            // another program's film: its index first, then half a million boxes
            let many = d.join("muitas-caixas.mp4");
            let mvhd = bx(b"mvhd", &[0; 100]);
            std::fs::write(&many, [ftyp.clone(), bx(b"moov", &mvhd), bx(b"free", b"").repeat(500_000)].concat()).unwrap();
            dated(&many);
            // one whose index claims 40 MB (there, all of it)
            let wide = d.join("indice-enorme.mp4");
            let f = std::fs::File::create(&wide).unwrap();
            f.set_len(ftyp.len() as u64 + (40 << 20)).unwrap();
            f.write_all_at(&[ftyp.clone(), (40u32 << 20).to_be_bytes().to_vec(), b"moov".to_vec()].concat(), 0).unwrap();
            drop(f);
            dated(&wide);
            // noise, and one that breaks the reading
            let noise = d.join("ruido.mp4");
            std::fs::write(&noise, (0..200_000u32).flat_map(|n| (n.wrapping_mul(2_654_435_761) >> 7).to_le_bytes()).collect::<Vec<u8>>()).unwrap();
            dated(&noise);
            let breaks = d.join("quebra-a-leitura.mp4");
            std::fs::write(&breaks, b"x").unwrap();
            dated(&breaks);
            // an interrupted recording of ours beside them
            let cut = d.join("cortada.mp4");
            drop(recording(&cut));
            released(&cut);
            quiet(&cut);
            let (n0, b0) = reads();
            let s = scan_and_finish_with(&d, Engine::Idle, Duration::from_secs(60));
            let (n, b) = {
                let (n, b) = reads();
                (n - n0, b - b0)
            };
            assert!(n < 2_000 && b < 8 << 20, "{which}: {n} reads, {b} bytes");
            assert!(s.found.iter().any(|f| f.path == cut && f.result.is_ok()) && finished(&cut), "{which}: the recording beside them: {s:?}");
            // (the one that breaks the reading is not known to be finished: it waits its turn, never taken for judged)
            assert!(!s.unjudged.is_empty() && s.found.iter().all(|f| f.path != many && f.path != wide), "{which}: {s:?}");
            forget_watched_in(&d, &[]);
            let _ = std::fs::remove_dir_all(&d);
        }
    }

    fn watch_once(p: &Path, sig: Signature, quiet: Duration) -> Watch {
        watch(p, sig, quiet)
    }

    /// Every "HH:MM:SS" in the labels under `w`.
    fn times_in(w: &gtk::Widget) -> Vec<String> {
        let mut out = Vec::new();
        if let Some(l) = w.downcast_ref::<gtk::Label>() {
            let t = l.label();
            let b = t.as_bytes();
            for i in 0..b.len().saturating_sub(7) {
                let s = &b[i..i + 8];
                let d = |j: usize| s[j].is_ascii_digit();
                if d(0) && d(1) && s[2] == b':' && d(3) && d(4) && s[5] == b':' && d(6) && d(7) {
                    out.push(String::from_utf8_lossy(s).into_owned());
                }
            }
        }
        let mut c = w.first_child();
        while let Some(child) = c {
            out.extend(times_in(&child));
            c = child.next_sibling();
        }
        out
    }

    fn seconds_of_day(t: &str) -> i64 {
        let p: Vec<i64> = t.split(':').map(|x| x.parse().unwrap()).collect();
        p[0] * 3600 + p[1] * 60 + p[2]
    }

    /// [`the_card_opens_the_recovered_recording`] on every run of the tests, on a private display.
    #[test]
    fn the_card_opens_the_recovered_recording_on_a_private_display() {
        crate::on_private_display("recovery::tests::the_card_opens_the_recovered_recording");
    }

    /// The card's "Open in After recording" (and its summary button) shows the recording finished here on that page,
    /// never the folder's newest one in its place; a fill after it keeps showing it.
    #[test]
    #[ignore = "needs a display (headless: xvfb-run -a)"]
    fn the_card_opens_the_recovered_recording() {
        crate::on_gtk(|| {
            use std::sync::Arc;
            let dir = folder("open-after");
            let (older, newer) = (dir.join("older.mp4"), dir.join("newer.mp4"));
            std::fs::write(&older, b"recovered").unwrap();
            std::fs::write(&newer, b"newest").unwrap();
            let hour_ago = std::time::SystemTime::now() - Duration::from_secs(3600);
            std::fs::File::options().write(true).open(&older).unwrap().set_modified(hour_ago).unwrap();
            let recovered = older.clone();
            let scanner: Scanner = Arc::new(move |_dir: &Path| {
                let f = Found {
                    path: recovered.clone(),
                    when: 0,
                    result: Ok(cast_mux::recover::Recovered { duration_s: 12.0, cut_bytes: 0, kept: None, sound_only: false }),
                    nothing: None,
                };
                (Scanned { found: vec![f], unjudged: Vec::new() }, recover::KeptFor::Week)
            });
            let window = gtk::ApplicationWindow::builder().default_width(1600).default_height(960).build();
            let stack = gtk::Stack::new();
            let folder_rc = Rc::new(RefCell::new(dir.clone()));
            let after = crate::after_recording::page(&window, folder_rc.clone());
            let st = stack.clone();
            let (card, _scan) = idle(window.upcast_ref(), folder_rc, move || st.set_visible_child_name("after"), || {}, scanner);
            stack.add_named(&card, Some("card"));
            stack.add_named(&after, Some("after"));
            stack.set_visible_child_name("card");
            window.set_child(Some(&stack));
            window.present();
            let ctx = glib::MainContext::default();
            let until = |what: &str, done: &dyn Fn() -> bool| {
                let end = std::time::Instant::now() + Duration::from_secs(10);
                while !done() {
                    assert!(std::time::Instant::now() < end, "{what}");
                    ctx.iteration(false);
                    std::thread::sleep(Duration::from_millis(2));
                }
            };
            fn named(w: &gtk::Widget, name: &str) -> Option<gtk::Widget> {
                if w.widget_name() == name {
                    return Some(w.clone());
                }
                let mut c = w.first_child();
                while let Some(x) = c {
                    if let Some(f) = named(&x, name) {
                        return Some(f);
                    }
                    c = x.next_sibling();
                }
                None
            }
            let rows = named(after.upcast_ref(), "after-recordings").unwrap().downcast::<gtk::ListBox>().unwrap();
            let shown = || rows.selected_row().map(|r| r.index());
            for button in ["recovery-open", "recovery-summary"] {
                stack.set_visible_child_name("card");
                until("the card offers to open it", &|| named(card.upcast_ref(), button).is_some());
                named(card.upcast_ref(), button).unwrap().downcast::<gtk::Button>().unwrap().emit_clicked();
                assert_eq!(stack.visible_child_name().as_deref(), Some("after"));
                // the folder lists the newest first: the recovered one is the second
                until("the After recording page shows the recovered recording", &|| rows.row_at_index(1).is_some() && shown() == Some(1));
            }
            // filled again (the list updated): it stays on it
            stack.set_visible_child_name("card");
            stack.set_visible_child_name("after");
            let end = std::time::Instant::now() + Duration::from_millis(500);
            while std::time::Instant::now() < end {
                ctx.iteration(false);
                std::thread::sleep(Duration::from_millis(2));
            }
            assert_eq!(shown(), Some(1));
            window.destroy();
            let _ = std::fs::remove_dir_all(&dir);
        });
    }

    /// [`the_page_looks_again_once_at_the_time_it_says`] on every run of the tests, on a private display.
    #[test]
    fn the_page_looks_again_on_a_private_display() {
        crate::on_private_display("recovery::tests::the_page_looks_again_once_at_the_time_it_says");
    }

    /// The page's own wiring, with a scan that always leaves a file to look at again (round 40's mutants: the page
    /// setting a timer of its own after each scan, or a look again that checked it was still the one asked for before
    /// its wait): asked twice at the start (built, then shown), the scans come one at a time, never two back to back,
    /// and each runs at the time of day the card said, never before it (round 40: up to a second before).
    #[test]
    #[ignore = "needs a display (headless: xvfb-run -a)"]
    fn the_page_looks_again_once_at_the_time_it_says() {
        crate::on_gtk(|| {
            use std::sync::{Arc, Mutex};
            let starts: Arc<Mutex<Vec<(std::time::Instant, String)>>> = Arc::new(Mutex::new(Vec::new()));
            let scanner: Scanner = {
                let starts = starts.clone();
                Arc::new(move |_dir: &Path| {
                    let now = glib::DateTime::now_local().unwrap().format("%H:%M:%S").unwrap().to_string();
                    starts.lock().unwrap().push((std::time::Instant::now(), now));
                    (Scanned { found: Vec::new(), unjudged: vec![Unjudged::Recent { files: 1, soonest: Duration::ZERO }] }, recover::KeptFor::Week)
                })
            };
            let window = gtk::Window::new();
            let dir = folder("page-wiring");
            let (root, _scan) = idle(&window, Rc::new(RefCell::new(dir.clone())), || {}, || {}, scanner);
            window.set_child(Some(&root));
            window.present();
            let ctx = glib::MainContext::default();
            let end = std::time::Instant::now() + Duration::from_millis(4600);
            // the time the card said before each scan
            let mut said: Option<String> = None;
            let mut checked = 0;
            let mut seen = 0;
            while std::time::Instant::now() < end {
                ctx.iteration(false);
                let starts = starts.lock().unwrap().clone();
                while seen < starts.len() {
                    // (the first two are the asks at the start)
                    if seen >= 2 {
                        let at = said.clone().expect("the card said when");
                        let ran = &starts[seen].1;
                        let late = seconds_of_day(ran) - seconds_of_day(&at);
                        assert!((0..=1).contains(&late), "the card said {at}, the scan ran at {ran}");
                        checked += 1;
                    }
                    seen += 1;
                }
                if let Some(t) = times_in(root.upcast_ref()).into_iter().next() {
                    said = Some(t);
                }
                std::thread::sleep(Duration::from_millis(2));
            }
            let starts = starts.lock().unwrap().clone();
            assert!(checked >= 3, "it looked again by itself: {starts:?}");
            for w in starts[2..].windows(2) {
                assert!(w[1].0 - w[0].0 >= Duration::from_millis(500), "two scans back to back (two chains): {starts:?}");
            }
            window.destroy();
            let _ = std::fs::remove_dir_all(&dir);
        });
    }

    /// A file written a moment ago is left alone (someone may still be writing it, without the lock: an older engine).
    #[test]
    fn a_file_written_a_moment_ago_is_left_alone() {
        let d = folder("recent");
        let cut = d.join("cut.mp4");
        drop(recording(&cut));
        released(&cut);
        let before = std::fs::read(&cut).unwrap();
        let scanned = scan_and_finish(&d, Engine::Idle);
        assert!(scanned.found.is_empty());
        assert_eq!(std::fs::read(&cut).unwrap(), before);
        // not judged, and said so: looked at again exactly when it has been still long enough (round 37)
        match scanned.unjudged.as_slice() {
            [Unjudged::Recent { files: 1, soonest }] => {
                assert!(*soonest <= QUIET_FOR && *soonest > QUIET_FOR - Duration::from_secs(5), "{soonest:?}")
            }
            other => panic!("{other:?}"),
        }
        let again = scanned.again_in(QUIET_FOR).unwrap();
        assert!(again > Duration::from_secs(5) && again <= QUIET_FOR + Duration::from_secs(1), "{again:?}");
        std::fs::remove_dir_all(&d).unwrap();
    }

    /// Every reason a scan leaves something unjudged is said, with when it looks again (round 37): the service busy
    /// (each why), a folder that cannot be read, files changed a moment ago (looked at exactly when they have been still
    /// long enough), files dated after now that changed while watched; and a recording another program writes now is
    /// judged (being recorded: not interrupted), and a scan that judged every file leaves nothing.
    #[test]
    fn a_scan_says_what_it_did_not_judge() {
        for why in [Busy::Recording, Busy::Starting, Busy::Stopping, Busy::Finishing, Busy::NotAnswering] {
            let d = folder("unjudged-busy");
            let s = scan_and_finish(&d, Engine::Busy(why));
            assert_eq!((s.found.len(), s.unjudged.clone()), (0, vec![Unjudged::Busy(why)]));
            assert_eq!(s.again_in(QUIET_FOR), Some(NOT_YET_AGAIN));
        }
        // the folder cannot be read
        let gone = folder("unjudged-gone").join("not-there");
        let s = scan_and_finish(&gone, Engine::Idle);
        assert!(matches!(s.unjudged.as_slice(), [Unjudged::Folder(why)] if !why.contains("os error")), "{s:?}");
        assert_eq!(s.again_in(QUIET_FOR), Some(FOLDER_AGAIN));
        // two recent ones, written 0.8 s apart: it looks again exactly when the older has been still long enough (not
        // a whole quiet time later), finds it, and leaves the newer for its own time
        let d = folder("unjudged-recent");
        for (k, name) in ["a.mp4", "b.mp4"].into_iter().enumerate() {
            if k == 1 {
                std::thread::sleep(Duration::from_millis(800));
            }
            drop(recording(&d.join(name)));
            released(&d.join(name));
        }
        let still = Duration::from_millis(1500);
        let s = scan_and_finish_with(&d, Engine::Idle, still);
        assert!(matches!(s.unjudged.as_slice(), [Unjudged::Recent { files: 2, soonest }] if *soonest <= still), "{s:?}");
        let wait = s.again_in(still).unwrap();
        assert!(wait < still, "when the older one is still, not a whole quiet time later: {wait:?}");
        std::thread::sleep(wait);
        let s = scan_and_finish_with(&d, Engine::Idle, still);
        assert!(matches!(s.unjudged.as_slice(), [Unjudged::Recent { files: 1, .. }]) && s.found.len() == 1, "the older one judged: {s:?}");
        std::thread::sleep(s.again_in(still).unwrap());
        let s = scan_and_finish_with(&d, Engine::Idle, still);
        assert!(s.unjudged.is_empty() && s.found.len() == 1, "then the newer: {s:?}");
        // dated after now and changed while watched
        let d = folder("unjudged-changing");
        let ahead = d.join("ahead.mp4");
        drop(recording(&ahead));
        released(&ahead);
        let later = std::time::SystemTime::now() + Duration::from_secs(3600);
        std::fs::OpenOptions::new().write(true).open(&ahead).unwrap().set_modified(later).unwrap();
        let touch = || {
            let f = std::fs::OpenOptions::new().append(true).open(&ahead).unwrap();
            use std::io::Write as _;
            (&f).write_all(b"x").unwrap();
            f.set_modified(later).unwrap();
        };
        // changing from the start, every scan: each returns at once with the reason and when it looks again (round
        // 39: the scans watched it themselves, ran back to back, and the card stayed on "Looking…" for 46 s)
        let watch = Duration::from_millis(400);
        let s = scan_and_finish_with(&d, Engine::Idle, watch);
        assert!(matches!(s.unjudged.as_slice(), [Unjudged::Watching { files: 1, .. }]), "{s:?}");
        for _ in 0..3 {
            touch();
            let t = std::time::Instant::now();
            let s = scan_and_finish_with(&d, Engine::Idle, watch);
            assert!(t.elapsed() < watch, "{:?}", t.elapsed());
            assert_eq!(s.unjudged, vec![Unjudged::Changing { files: 1 }], "{s:?}");
            assert_eq!(s.again_in(watch), Some(watch));
            let (_, sub) = heading(&[], &d, false, &s.unjudged, "12:00:05");
            assert!(sub.contains("12:00:05"), "said with when: {sub}");
        }
        // left alone: judged once it has stayed the same that long
        std::thread::sleep(watch);
        let s = scan_and_finish_with(&d, Engine::Idle, watch);
        assert!(s.unjudged.is_empty() && s.found.len() == 1 && s.found[0].result.is_ok(), "{s:?}");
        // a finished recording, however recent (the recovery just finished it, say): judged, nothing pending
        let d = folder("unjudged-finished");
        recording(&d.join("done.mp4")).finish().unwrap();
        released(&d.join("done.mp4"));
        let s = scan_and_finish(&d, Engine::Idle);
        assert!(s.found.is_empty() && s.unjudged.is_empty(), "{s:?}");
        // a folder that lists its files but does not let one look at them (chmod 600): not judged, said, looked at again;
        // once it lets one look, the torn recording is found (round 38)
        {
            use std::os::unix::fs::PermissionsExt;
            let d = folder("unjudged-unlooked");
            let cut = d.join("cut.mp4");
            drop(recording(&cut));
            released(&cut);
            quiet(&cut);
            std::fs::set_permissions(&d, std::fs::Permissions::from_mode(0o600)).unwrap();
            let s = scan_and_finish(&d, Engine::Idle);
            std::fs::set_permissions(&d, std::fs::Permissions::from_mode(0o700)).unwrap();
            assert!(s.found.is_empty(), "{s:?}");
            assert!(matches!(s.unjudged.as_slice(), [Unjudged::Unlooked { files: 1, why }] if !why.contains("os error")), "{s:?}");
            assert_eq!(s.again_in(QUIET_FOR), Some(FOLDER_AGAIN));
            let s = scan_and_finish(&d, Engine::Idle);
            assert!(s.unjudged.is_empty() && s.found.len() == 1 && s.found[0].result.is_ok(), "found and finished once it can look: {s:?}");
            let _ = std::fs::remove_dir_all(&d);
        }
        // a file whose content cannot be read (chmod 000; its metadata can): its row says so, and it is pending, looked at
        // again like the others; once it can be read, the torn recording is finished (round 39: it stayed torn 40 s with
        // the card shown, never looked at again)
        {
            use std::os::unix::fs::PermissionsExt;
            let d = folder("unjudged-unread");
            let cut = d.join("cut.mp4");
            drop(recording(&cut));
            released(&cut);
            quiet(&cut);
            std::fs::set_permissions(&cut, std::fs::Permissions::from_mode(0o000)).unwrap();
            let s = scan_and_finish(&d, Engine::Idle);
            std::fs::set_permissions(&cut, std::fs::Permissions::from_mode(0o600)).unwrap();
            assert!(matches!(s.found.as_slice(), [f] if f.unreadable()), "{s:?}");
            assert!(matches!(s.unjudged.as_slice(), [Unjudged::Unlooked { files: 1, why }] if !why.contains("os error")), "{s:?}");
            assert_eq!(s.again_in(QUIET_FOR), Some(FOLDER_AGAIN));
            let (_, sub) = heading(&s.found, &d, false, &s.unjudged, "12:00:05");
            assert!(sub.contains("12:00:05"), "said with when: {sub}");
            let s = scan_and_finish(&d, Engine::Idle);
            assert!(s.unjudged.is_empty() && s.found.len() == 1 && s.found[0].result.is_ok() && finished(&cut), "{s:?}");
            let _ = std::fs::remove_dir_all(&d);
        }
        // dated after now, watched, and at the next look it cannot be looked at (the folder no longer lets one look):
        // said, never taken for gone nor judged; once it can be, watched again from then, and judged (round 39)
        {
            use std::os::unix::fs::PermissionsExt;
            let d = folder("unjudged-dated-unlooked");
            let ahead = d.join("ahead.mp4");
            drop(recording(&ahead));
            released(&ahead);
            let later = std::time::SystemTime::now() + Duration::from_secs(3600);
            std::fs::OpenOptions::new().write(true).open(&ahead).unwrap().set_modified(later).unwrap();
            let watch = Duration::from_millis(300);
            let s = scan_and_finish_with(&d, Engine::Idle, watch);
            assert!(matches!(s.unjudged.as_slice(), [Unjudged::Watching { files: 1, .. }]), "{s:?}");
            std::thread::sleep(watch);
            std::fs::set_permissions(&d, std::fs::Permissions::from_mode(0o600)).unwrap();
            let s = scan_and_finish_with(&d, Engine::Idle, watch);
            std::fs::set_permissions(&d, std::fs::Permissions::from_mode(0o700)).unwrap();
            assert!(s.found.is_empty(), "{s:?}");
            assert!(matches!(s.unjudged.as_slice(), [Unjudged::Unlooked { files: 1, .. }]), "{s:?}");
            let s = scan_and_finish_with(&d, Engine::Idle, watch);
            assert!(matches!(s.unjudged.as_slice(), [Unjudged::Watching { files: 1, .. }]), "watched again: {s:?}");
            std::thread::sleep(watch);
            let s = scan_and_finish_with(&d, Engine::Idle, watch);
            assert!(s.unjudged.is_empty() && s.found.len() == 1 && s.found[0].result.is_ok(), "{s:?}");
            let _ = std::fs::remove_dir_all(&d);
        }
        // a recording another program writes now: judged (not interrupted), nothing left unjudged
        let d = folder("unjudged-live");
        let live = recording(&d.join("live.mp4"));
        quiet(&d.join("live.mp4"));
        let s = scan_and_finish(&d, Engine::Idle);
        assert!(s.found.is_empty() && s.unjudged.is_empty(), "{s:?}");
        drop(live);
        for n in ["unjudged-busy", "unjudged-gone", "unjudged-recent", "unjudged-changing", "unjudged-live", "unjudged-finished"] {
            let _ = std::fs::remove_dir_all(folder(n));
        }
    }

    /// What the engine's status says it is doing, as the card says it (round 37: a service only starting again was
    /// said to be recording).
    #[test]
    fn the_engine_says_why_it_may_be_writing() {
        assert_eq!(writing(&json!({"recording": false})), None);
        assert_eq!(writing(&json!({"recording": true})), Some(Busy::Recording));
        assert_eq!(writing(&json!({"recording": false, "starting": true})), Some(Busy::Starting));
        assert_eq!(writing(&json!({"recording": false, "stopping": true})), Some(Busy::Stopping));
        assert_eq!(writing(&json!({"recording": false, "finishing": [{"path": "/v/a.mp4"}]})), Some(Busy::Finishing));
        assert_eq!(writing(&json!({})), Some(Busy::Recording), "a status that says nothing is not taken as idle");
    }

    /// The card says "no interrupted recording" only when the last scan judged every file and none is looking (round 37):
    /// over every reason something is not judged, whether a scan runs, and what was found; what is not judged is said,
    /// with when it is looked at again, whatever was found.
    #[test]
    fn the_card_says_none_only_when_every_file_was_judged() {
        let folder = Path::new("/home/a/Videos");
        let f = |result: Result<Recovered, String>, nothing: Option<Nothing>| Found {
            path: PathBuf::from("/home/a/Videos/a.mp4"),
            when: 0,
            result,
            nothing,
        };
        let done = f(Ok(Recovered { duration_s: 3.0, cut_bytes: 0, kept: None, sound_only: false }), None);
        let unreadable = f(Err("x".into()), Some(Nothing::Unreadable("Permissão negada".into())));
        let aside = f(Err(String::new()), Some(Nothing::SetAside(PathBuf::from(".recuperação/a.mp4.vazio"))));
        let none = trf(
            "Every recording is a fragmented MP4: each piece is closed about every 2 s. If the system goes down, you lose at most the last piece, and Kalango Cast finishes the file the next time it opens. No interrupted recording in {dir}.",
            &[("dir", folder.display().to_string())],
        );
        let reasons = [
            vec![],
            vec![Unjudged::Busy(Busy::Recording)],
            vec![Unjudged::Busy(Busy::Starting)],
            vec![Unjudged::Busy(Busy::Stopping)],
            vec![Unjudged::Busy(Busy::Finishing)],
            vec![Unjudged::Busy(Busy::NotAnswering)],
            vec![Unjudged::Folder("o arquivo ou a pasta não existe".into())],
            vec![Unjudged::Recent { files: 1, soonest: Duration::from_secs(7) }],
            vec![Unjudged::Recent { files: 3, soonest: Duration::from_secs(2) }],
            vec![Unjudged::Changing { files: 1 }],
            vec![Unjudged::Watching { files: 2, soonest: Duration::from_secs(6) }],
            vec![Unjudged::Unlooked { files: 2, why: "você não tem permissão para isso".into() }],
            vec![Unjudged::Recent { files: 1, soonest: Duration::from_secs(4) }, Unjudged::Changing { files: 2 }],
            vec![
                Unjudged::Recent { files: 1, soonest: Duration::from_secs(4) },
                Unjudged::Watching { files: 1, soonest: Duration::from_secs(9) },
                Unjudged::Changing { files: 1 },
                Unjudged::Unlooked { files: 1, why: "você não tem permissão para isso".into() },
            ],
        ];
        for unjudged in &reasons {
            for scanning in [false, true] {
                for found in [vec![], vec![unreadable.clone()], vec![done.clone()], vec![aside.clone()]] {
                    let (t, sub) = heading(&found, folder, scanning, unjudged, "12:00:05");
                    let clean = found.is_empty() && unjudged.is_empty() && !scanning;
                    assert_eq!(sub == none, clean, "{unjudged:?} scanning {scanning} found {} → {t} / {sub}", found.len());
                    assert_eq!(t == tr("At most the last piece is lost"), clean, "{t}");
                    // every reason, with when (round 38: only the first was said)
                    if !scanning {
                        for u in unjudged {
                            assert!(sub.contains(&unjudged_line(u, &folder.display().to_string(), "12:00:05")), "said {u:?}: {sub}");
                        }
                    }
                    // a title true of every reason (one kind: its own; several: none of one alone)
                    if found.is_empty() && !scanning && !unjudged.is_empty() {
                        let kinds: std::collections::BTreeSet<_> = unjudged.iter().map(unjudged_title).collect();
                        let title = if kinds.len() == 1 { unjudged_title(&unjudged[0]) } else { tr("Not every recording has been looked at yet") };
                        assert_eq!(t, title, "{unjudged:?}");
                    }
                    // a scan under way with something found already: said to be still looking (round 38)
                    let still = trf("Still looking at the recordings in {dir}…", &[("dir", folder.display().to_string())]);
                    assert_eq!(sub.contains(&still), scanning && !found.is_empty(), "{sub}");
                }
            }
        }
    }

    /// A finished recording is not one to finish: not listed, not touched.
    #[test]
    fn a_finished_recording_is_not_listed() {
        let d = folder("done");
        let done = d.join("done.mp4");
        recording(&done).finish().unwrap();
        quiet(&done);
        let before = std::fs::read(&done).unwrap();
        let found = scan_and_finish(&d, Engine::Idle).found;
        assert!(found.is_empty(), "{found:?}");
        assert_eq!(std::fs::read(&done).unwrap(), before);
        std::fs::remove_dir_all(&d).unwrap();
    }

    /// Kept pieces are aged by when they were put there, never by the recording's own time: a torn recording of weeks
    /// ago, set aside by a scan, is still there at the next one (round 29: it was deleted within seconds).
    #[test]
    fn a_piece_set_aside_now_stays_however_old_the_recording() {
        let d = folder("kept");
        let torn = d.join("antiga.mp4");
        drop(
            cast_mux::Writer::create(
                &torn,
                &cast_mux::Config {
                    video: None,
                    audio: vec![cast_mux::AudioTrack { channels: 2, pre_skip: 312, input_sample_rate: 48_000, name: "Som".into() }],
                    fragment_ns: 2_000_000_000,
                    sync: false,
                },
                false,
            )
            .unwrap(),
        );
        released(&torn);
        let weeks_ago = std::time::SystemTime::now() - KEEP_FOR - Duration::from_secs(14 * 24 * 3600);
        std::fs::OpenOptions::new().write(true).open(&torn).unwrap().set_modified(weeks_ago).unwrap();
        let found = scan_and_finish(&d, Engine::Idle).found;
        let Some(Nothing::SetAside(moved)) = found.first().and_then(|f| f.nothing.clone()) else { panic!("{found:?}") };
        assert!(moved.exists());
        let _ = scan_and_finish(&d, Engine::Busy(Busy::Recording));
        assert!(moved.exists(), "still there at the next scan");
        std::fs::remove_dir_all(&d).unwrap();
    }

    #[test]
    fn an_engine_that_is_not_there_writes_nothing() {
        let missing = cast_core::testing::path("cast-no-engine-.sock");
        assert_eq!(engine_state(Some(&missing)), Engine::Idle);
        assert_eq!(engine_state(None), Engine::Idle);
    }

    /// A service that is only (re)starting is said as what it is (round 37: the card said "the service is recording"):
    /// one that took its socket and does not answer yet "did not answer"; a socket left by one that died is nobody
    /// (the folder is looked at); one that answers says what it does.
    #[test]
    fn a_service_starting_again_is_said_as_it_is() {
        let dir = folder("engine-restarting");
        // took its socket, answers nothing yet
        let quiet = dir.join("quiet.sock");
        let _listening = std::os::unix::net::UnixListener::bind(&quiet).unwrap();
        assert_eq!(engine_state(Some(&quiet)), Engine::Busy(Busy::NotAnswering));
        let (t, sub) = heading(&[], &dir, false, &[Unjudged::Busy(Busy::NotAnswering)], "12:00:03");
        assert_eq!(t, tr("Not looked yet: the recording service did not answer"));
        assert!(!t.contains(tr("Not looked yet: a recording is under way")) && sub.contains("12:00:03"), "{t} / {sub}");
        // the socket of one that died
        let dead = dir.join("dead.sock");
        drop(std::os::unix::net::UnixListener::bind(&dead).unwrap());
        assert_eq!(engine_state(Some(&dead)), Engine::Idle);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
