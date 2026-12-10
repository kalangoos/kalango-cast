//! The captions burned into a recording, written next to it as the compositor shows them ([`cast_core::burned`]): each
//! change is a line appended by a thread of its own (the compositor never waits for the disk). The file is made for the
//! recording's file (its inode) once the recording is at its name (a replacement's, when it takes the old one's place:
//! until then they wait in memory), whole under a temporary name and then put in place, never through a link; then each
//! line is appended, synced at most every [`SYNC_EVERY`] and at the end. A recording whose file is not known (no inode)
//! has none.

use std::io::Write;
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, Sender};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use cast_core::burned::Shown;

/// The most changes a recording keeps (an hour of captions is some thousands).
const MAX_LINES: usize = 1_000_000;
/// How often what was appended is synced, at most (and at the end).
const SYNC_EVERY: Duration = Duration::from_secs(1);

/// The changes, how many are on disk, and whether the recording is at its name.
#[derive(Default)]
struct Lines {
    lines: Vec<String>,
    written: usize,
    placed: bool,
    /// The end asked for everything to be synced (taken by the writer when it did).
    sync: bool,
    synced: bool,
}

pub(crate) struct BurnLog {
    path: PathBuf,
    ino: Option<u64>,
    state: Arc<(Mutex<Lines>, Condvar)>,
    wake: Mutex<Option<Sender<()>>>,
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

impl BurnLog {
    /// The log of the recording at `path`, whose file is inode `ino`, at its name already or not (`placed`).
    pub(crate) fn new(path: PathBuf, ino: Option<u64>, placed: bool) -> BurnLog {
        let log = BurnLog { path, ino, state: Arc::new((Mutex::new(Lines { placed, ..Lines::default() }), Condvar::new())), wake: Mutex::new(None) };
        // (its first line now: a recording that burns nothing says so too, a crash included)
        if placed {
            log.wake();
        }
        log
    }

    /// From then on, a format's canvas shows `shown`.
    pub(crate) fn push(&self, shown: &Shown) {
        if self.ino.is_none() {
            return;
        }
        {
            let mut l = lock(&self.state.0);
            if l.lines.len() >= MAX_LINES {
                return;
            }
            l.lines.push(cast_core::burned::line(shown));
        }
        self.wake();
    }

    /// The recording is at its name now (a replacement that took the old one's place): its file is made.
    pub(crate) fn placed(&self) {
        lock(&self.state.0).placed = true;
        self.wake();
    }

    /// The end: waits (at most `max`) until everything is on disk and synced.
    pub(crate) fn flush(&self, max: Duration) {
        if self.ino.is_none() || !lock(&self.state.0).placed {
            return;
        }
        lock(&self.state.0).sync = true;
        self.wake();
        let g = lock(&self.state.0);
        drop(self.state.1.wait_timeout_while(g, max, |l| l.written < l.lines.len() || !l.synced));
    }

    /// Everything, for a recording kept under another name (a replacement that did not take the old one's place).
    pub(crate) fn write_for(&self, kept: &Path) {
        use std::os::unix::fs::MetadataExt;
        let (Some(_), Ok(meta)) = (self.ino, std::fs::metadata(kept)) else { return };
        let body: String = std::iter::once(cast_core::burned::head_line(meta.ino())).chain(lock(&self.state.0).lines.iter().cloned()).collect();
        if let Ok(mut f) = start_file(kept) {
            let _ =
                f.0.write_all(body.as_bytes()).and_then(|()| f.0.sync_all()).and_then(|()| std::fs::rename(&f.1, cast_core::burned::sidecar(kept)));
        }
    }

    fn wake(&self) {
        let Some(ino) = self.ino else { return };
        let mut w = lock(&self.wake);
        if w.is_none() {
            let (tx, rx) = mpsc::channel::<()>();
            let (path, state) = (self.path.clone(), self.state.clone());
            if std::thread::Builder::new().name("cast-burned".into()).spawn(move || writer(&path, ino, &state, &rx)).is_err() {
                return;
            }
            *w = Some(tx);
        }
        if let Some(tx) = w.as_ref() {
            let _ = tx.send(());
        }
    }
}

/// A new private file beside where `recording`'s log goes, and its name (put in place once whole).
fn start_file(recording: &Path) -> std::io::Result<(std::fs::File, PathBuf)> {
    let target = cast_core::burned::sidecar(recording);
    let mut name = std::ffi::OsString::from(".");
    name.push(target.file_name().unwrap_or_default());
    name.push(format!(".{}.tmp", std::process::id()));
    let tmp = target.with_file_name(name);
    let _ = std::fs::remove_file(&tmp);
    let f = std::fs::OpenOptions::new().write(true).create_new(true).mode(0o600).custom_flags(libc::O_NOFOLLOW).open(&tmp)?;
    Ok((f, tmp))
}

/// The writer's thread: at each wake-up, what came since goes to the file (made the first time), while the log is
/// there; it ends with it.
fn writer(path: &Path, ino: u64, state: &(Mutex<Lines>, Condvar), rx: &mpsc::Receiver<()>) {
    let mut file: Option<std::fs::File> = None;
    let mut synced_at: Option<Instant> = None;
    let mut broken = false;
    while rx.recv().is_ok() {
        while rx.try_recv().is_ok() {}
        let (placed, upto, new, sync) = {
            let l = lock(&state.0);
            (l.placed, l.lines.len(), l.lines[l.written..].concat(), l.sync)
        };
        if !placed {
            continue;
        }
        if !broken {
            let r = (|| -> std::io::Result<()> {
                match file.as_mut() {
                    Some(f) => f.write_all(new.as_bytes())?,
                    None => {
                        // the first time: whole under a temporary name, then in place (an older recording's goes)
                        let (mut f, tmp) = start_file(path)?;
                        f.write_all(cast_core::burned::head_line(ino).as_bytes())?;
                        f.write_all(new.as_bytes())?;
                        f.sync_all()?;
                        std::fs::rename(&tmp, cast_core::burned::sidecar(path))?;
                        synced_at = Some(Instant::now());
                        file = Some(f);
                    }
                }
                if let Some(f) = file.as_ref().filter(|_| sync || synced_at.is_none_or(|t| t.elapsed() >= SYNC_EVERY)) {
                    f.sync_data()?;
                    synced_at = Some(Instant::now());
                }
                Ok(())
            })();
            if let Err(e) = r {
                eprintln!("{}: {e}", cast_core::tr("The captions burned into the video could not be noted"));
                broken = true;
            }
        }
        let mut l = lock(&state.0);
        // (what came while this was written waits for the next wake-up; a log that cannot be written is given up)
        l.written = if broken { l.lines.len() } else { upto };
        if sync {
            l.synced = l.written == l.lines.len();
        }
        state.1.notify_all();
    }
    if let Some(f) = file {
        let _ = f.sync_data();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use cast_core::Format;
    use std::os::unix::fs::MetadataExt;

    fn shown(t: f64) -> Shown {
        Shown { t, format: Format::Landscape, canvas: (1920, 1080), boxes: vec![[10, 20, 30, 40]] }
    }

    /// A recording at its name has its log at once (nothing burned yet: its first line), each change appended; one that
    /// is a replacement only once it takes the old one's place (an older recording's log goes then); one kept under
    /// another name gets it there.
    #[test]
    fn the_log_follows_the_recording() {
        let d = cast_core::testing::path("cast-burned-log");
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        let rec = d.join("a.mp4");
        std::fs::write(&rec, "x").unwrap();
        let ino = std::fs::metadata(&rec).unwrap().ino();
        let log = BurnLog::new(rec.clone(), Some(ino), true);
        log.flush(Duration::from_secs(5));
        assert_eq!(cast_core::burned::read(&rec), Some(cast_core::burned::Log::default()), "nothing burned, and said");
        log.push(&shown(1.0));
        log.push(&shown(2.0));
        log.flush(Duration::from_secs(5));
        assert_eq!(cast_core::burned::read(&rec).unwrap().shown, [shown(1.0), shown(2.0)]);
        drop(log);
        // a replacement: nothing until it is in place, then the old log is replaced
        let log = BurnLog::new(rec.clone(), Some(ino), false);
        log.push(&shown(3.0));
        log.flush(Duration::from_secs(1));
        assert_eq!(cast_core::burned::read(&rec).unwrap().shown.len(), 2, "the old one's, until it is in place");
        log.placed();
        log.flush(Duration::from_secs(5));
        assert_eq!(cast_core::burned::read(&rec).unwrap().shown, [shown(3.0)]);
        // kept beside: its own there
        let kept = d.join("a · kept.mp4");
        std::fs::hard_link(&rec, &kept).unwrap();
        log.write_for(&kept);
        assert_eq!(cast_core::burned::read(&kept).unwrap().shown, [shown(3.0)]);
        // nothing left behind
        let names: Vec<String> = std::fs::read_dir(&d).unwrap().flatten().map(|e| e.file_name().to_string_lossy().to_string()).collect();
        assert!(names.iter().all(|n| !n.ends_with(".tmp")), "{names:?}");
        // a recording whose file is not known has none
        let other = d.join("b.mp4");
        let log = BurnLog::new(other.clone(), None, true);
        log.push(&shown(1.0));
        log.flush(Duration::from_secs(1));
        assert!(!cast_core::burned::sidecar(&other).exists());
        let _ = std::fs::remove_dir_all(&d);
    }
}
