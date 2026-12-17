//! The fragmented MP4 writer.

use std::ffi::CString;
use std::fs::File;
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{FileExt, MetadataExt};
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{mpsc, Arc, Mutex};

use cast_core::clock::ns_to_ticks;
use cast_core::VideoCodec;

use crate::boxes::{self, close, open, open_full};

/// Video track timescale (ticks per second): the MPEG 90 kHz clock, fine enough for variable frame rates.
pub const VIDEO_TIMESCALE: u32 = 90_000;
/// Audio track timescale: Opus always runs at 48 kHz.
pub const AUDIO_TIMESCALE: u32 = 48_000;
/// The movie (mvhd) timescale.
pub(crate) const MOVIE_TIMESCALE: u32 = 1000;

/// Who wrote the file, in its `udta/©too` (players show it as the encoder): how a recovery knows a file is ours, also a
/// sound-only one (an ISO track) that has no video track to say it.
pub const TOOL: &str = "Kalango Cast";

/// Sample flags (ISO/IEC 14496-12 8.8.3.1): a sync sample depends on nothing; others depend on earlier ones and are
/// not sync samples.
const FLAGS_SYNC: u32 = 0x0200_0000;
const FLAGS_NON_SYNC: u32 = 0x0101_0000;

/// A fragment is flushed early past this much pending data (a long GOP at a high bitrate).
const MAX_PENDING_BYTES: usize = 48 << 20;
/// Fragments written that may wait to be published at once (the writer waits beyond: a crash never leaves more
/// unpublished fragments than the recovery takes, 4).
const PUBLISH_QUEUE: usize = 2;

/// The publisher's job that only syncs the header (no fragment is at the file's end).
const HEADER: u64 = u64::MAX;

/// For the tests: each fdatasync of the publisher takes this much longer (a slow disk).
#[doc(hidden)]
pub static SYNC_DELAY_MS: AtomicU64 = AtomicU64::new(0);

/// For the tests: while set, every sync of every writer of the process waits (a disk that does not finish anything,
/// from before a writer exists: its header's sync too).
#[doc(hidden)]
pub static SYNC_HELD: AtomicBool = AtomicBool::new(false);

/// Every publisher alive (weakly). [`waiting_on`] counts, when it is asked, those of a disk (`st_dev`) held in a sync by
/// it that nobody records into any more: given up (the writer dropped after a failure) or released (the recording
/// stopped and its file is being finished: [`Writer::released_by`]). They end on their own, never waited for. Past
/// [`MAX_WAITING`] of them on a disk (one that does not finish anything), no new file is begun on it, so the threads never
/// pile up; other disks go on (round 33: the count was the process's, and one stuck disk stopped recordings on any other
/// until a restart). One that is not in a sync does not count: it is not held by its disk (round 33: every one given up
/// counted until it ended). Counted when asked, from each one's own state, never kept: giving up as it ends never leaves
/// one counted (round 33's M6, a race between the two), and a recording released while its publisher is already held in
/// a sync counts at once (round 34: stopped recordings on a stuck disk were not counted at all).
static LIVES: Mutex<Vec<std::sync::Weak<Lifeline>>> = Mutex::new(Vec::new());
const MAX_WAITING: usize = 16;

/// Publishers held in a sync of disk `dev` that nobody records into any more.
fn waiting_on(dev: u64) -> usize {
    let Ok(mut lives) = LIVES.lock() else { return 0 };
    lives.retain(|l| l.strong_count() > 0);
    lives.iter().filter_map(std::sync::Weak::upgrade).filter(|l| l.dev == dev && l.waits()).count()
}

/// For the tests: publishers held in a sync of the disk `path` is on, that nobody records into any more.
#[doc(hidden)]
pub fn publishers_waiting_on(path: &Path) -> usize {
    std::fs::metadata(path).map_or(0, |m| waiting_on(m.dev()))
}

/// Refuses to begin a file on disk `dev` when [`MAX_WAITING`] publishers nobody records into are held by it.
fn disk_free(dev: u64) -> io::Result<()> {
    if waiting_on(dev) >= MAX_WAITING {
        return Err(io::Error::other(cast_core::tr("the disk has not finished what earlier recordings wrote")));
    }
    Ok(())
}

/// A publisher's life, each part its own flag (read when counted, never kept in a count): given up (its writer dropped
/// without waiting for it), released (its recording stopped: [`Writer::released_by`]), inside a sync, ended.
struct Lifeline {
    dev: u64,
    given_up: AtomicBool,
    released: std::sync::OnceLock<Arc<AtomicBool>>,
    syncing: AtomicBool,
    ended: AtomicBool,
}

impl Lifeline {
    fn new(dev: u64) -> Arc<Lifeline> {
        let l = Arc::new(Lifeline {
            dev,
            given_up: AtomicBool::new(false),
            released: std::sync::OnceLock::new(),
            syncing: AtomicBool::new(false),
            ended: AtomicBool::new(false),
        });
        if let Ok(mut lives) = LIVES.lock() {
            lives.retain(|l| l.strong_count() > 0);
            lives.push(Arc::downgrade(&l));
        }
        l
    }

    /// Held in a sync by its disk with nobody recording into it.
    fn waits(&self) -> bool {
        self.syncing.load(Ordering::SeqCst) && (self.given_up.load(Ordering::SeqCst) || self.released.get().is_some_and(|r| r.load(Ordering::SeqCst)))
    }

    /// Runs `f` (a sync) as held by the disk.
    fn syncing<R>(&self, f: impl FnOnce() -> R) -> R {
        self.syncing.store(true, Ordering::SeqCst);
        let r = f();
        self.syncing.store(false, Ordering::SeqCst);
        r
    }
}

/// `file.sync_data()`, [`SYNC_DELAY_MS`] longer, and waiting while `stuck` (the tests' disk that does not finish): every
/// sync of the writer goes through it, so a test sees any that holds the writer back.
fn sync_data(file: &File, stuck: &AtomicBool) -> io::Result<()> {
    while stuck.load(Ordering::Acquire) || SYNC_HELD.load(Ordering::Acquire) {
        std::thread::sleep(std::time::Duration::from_millis(2));
    }
    let delay = SYNC_DELAY_MS.load(Ordering::Relaxed);
    if delay > 0 {
        std::thread::sleep(std::time::Duration::from_millis(delay));
    }
    file.sync_data()
}

/// `file.sync_all()`, as [`sync_data`] (the tests' slow or stuck disk): the last sync of `finish`.
fn sync_all(file: &File, stuck: &AtomicBool) -> io::Result<()> {
    while stuck.load(Ordering::Acquire) || SYNC_HELD.load(Ordering::Acquire) {
        std::thread::sleep(std::time::Duration::from_millis(2));
    }
    let delay = SYNC_DELAY_MS.load(Ordering::Relaxed);
    if delay > 0 {
        std::thread::sleep(std::time::Duration::from_millis(delay));
    }
    file.sync_all()
}

/// What the publisher did: fragments published (on disk, synced), those with video, and its failure.
#[derive(Default)]
struct Published {
    fragments: AtomicU32,
    video_fragments: AtomicU32,
    error: Mutex<Option<(io::ErrorKind, String)>>,
}

impl Published {
    fn count(&self, video: bool) {
        self.fragments.fetch_add(1, Ordering::AcqRel);
        if video {
            self.video_fragments.fetch_add(1, Ordering::AcqRel);
        }
    }

    fn failed(&self) -> Option<io::Error> {
        self.error.lock().ok()?.as_ref().map(|(kind, text)| io::Error::new(*kind, text.clone()))
    }
}

/// Publishes the fragments the writer wrote, in order, on a thread of its own: each one's data synced, then its index
/// made `moof` (docs/GRAVADOR-TEMPO.md; that goes to disk with the next fragment's sync, or the end's: until then a
/// crash leaves it `free` over data on disk, which the recovery publishes). A slow disk never holds the writer back
/// (round 31: a mux with two ISO files waited six fdatasyncs a fragment and dropped half the frames); at most
/// [`PUBLISH_QUEUE`] wait. Dropped without [`Publisher::drain`] (the writer given up after a failure), it is never
/// waited for: it publishes what it was given and ends on its own, holding the file's recording lock until then.
struct Publisher {
    jobs: Option<mpsc::SyncSender<(u64, bool)>>,
    thread: Option<std::thread::JoinHandle<()>>,
    life: Arc<Lifeline>,
}

impl Publisher {
    fn start(file: &File, state: Arc<Published>, stuck: Arc<AtomicBool>, life: Arc<Lifeline>) -> io::Result<Publisher> {
        let file = file.try_clone()?;
        let (tx, rx) = mpsc::sync_channel::<(u64, bool)>(PUBLISH_QUEUE);
        let lives = life.clone();
        let thread = std::thread::Builder::new().name("kalango-cast-publish".into()).spawn(move || {
            for (at, video) in rx {
                if state.error.lock().map_or(true, |e| e.is_some()) {
                    continue;
                }
                // its data on disk, then its index made the box players read (the header: on disk, nothing to publish)
                let publish = |()| if at == HEADER { Ok(()) } else { file.write_all_at(b"moof", at + 4) };
                let synced = lives.syncing(|| sync_data(&file, &stuck));
                match synced.and_then(publish) {
                    Ok(()) if at != HEADER => state.count(video),
                    Ok(()) => {}
                    Err(e) => {
                        if let Ok(mut slot) = state.error.lock() {
                            *slot = Some((e.kind(), e.to_string()));
                        }
                    }
                }
            }
            lives.ended.store(true, Ordering::SeqCst);
        })?;
        Ok(Publisher { jobs: Some(tx), thread: Some(thread), life })
    }

    /// Waits until everything sent is published (the end of a recording: its seek index and durations come after).
    fn drain(&mut self) {
        drop(self.jobs.take());
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

impl Drop for Publisher {
    /// Never waits (round 32: a writer dropped after a failure waited for its disk's pending syncs before the person was
    /// told, 4 s with a slow disk, forever with a stuck one): what it was given goes on alone.
    fn drop(&mut self) {
        drop(self.jobs.take());
        if self.thread.take().is_some() {
            self.life.given_up.store(true, Ordering::SeqCst);
        }
    }
}

/// For the tests: whether a writer's publisher has been given up (its writer dropped while it still had work).
#[doc(hidden)]
pub struct PublisherWatch(Arc<Lifeline>);

impl PublisherWatch {
    pub fn given_up(&self) -> bool {
        self.0.given_up.load(Ordering::SeqCst) && !self.0.ended.load(Ordering::SeqCst)
    }

    /// Whether its thread has ended.
    pub fn ended(&self) -> bool {
        self.0.ended.load(Ordering::SeqCst)
    }

    /// Whether it is held in a sync by its disk with nobody recording into it (what counts in the disk's limit).
    pub fn waits(&self) -> bool {
        self.0.waits()
    }
}
/// At most this many samples in one fragment (all tracks): its index (12 bytes a sample) stays under what the recovery
/// reads of one (`recover::MAX_INDEX`, 1 MiB), whatever the input (round 29: 30 min of padding in one fragment).
pub(crate) const MAX_FRAGMENT_SAMPLES: usize = 60_000;

#[derive(Clone, Debug)]
pub struct VideoTrack {
    pub codec: VideoCodec,
    pub width: u32,
    pub height: u32,
    /// The `avcC` / `hvcC` payload ([`crate::avc::codec_config`]).
    pub config: Vec<u8>,
}

/// An Opus track.
#[derive(Clone, Debug)]
pub struct AudioTrack {
    pub channels: u8,
    /// Samples (at 48 kHz) the decoder drops at the start (the encoder's lookahead).
    pub pre_skip: u16,
    pub input_sample_rate: u32,
    /// The track's name (handler name), for people: "Mix", "Desktop", "Microphone". The first sound track of a file is
    /// the one played (a recording's mix: `cast_engine::mixdown`).
    pub name: String,
}

#[derive(Clone, Debug)]
pub struct Config {
    pub video: Option<VideoTrack>,
    pub audio: Vec<AudioTrack>,
    /// Target fragment length (a video fragment ends on the first keyframe after it).
    pub fragment_ns: u64,
    /// fdatasync each fragment before publishing it (crash safety; on by default).
    pub sync: bool,
}

#[derive(Clone, Copy, Debug)]
struct SampleMeta {
    duration: u32,
    size: u32,
    flags: u32,
}

struct TrackState {
    id: u32,
    timescale: u32,
    video: bool,
    /// Decode time (ticks) of the first pending sample.
    base_ticks: Option<u64>,
    /// Decode time (ticks) after the last pending sample.
    end_ticks: u64,
    samples: Vec<SampleMeta>,
    data: Vec<u8>,
    /// Video: the last sample, waiting for the next one's timestamp to know its duration.
    held: Option<(u64, bool)>,
    held_data: Vec<u8>,
    /// The held frame went to disk early (a still screen): the next frame starts the timeline again at its own time.
    reopen: bool,
    /// The held frame went early and no frame came since: the next one is never dropped as "back in time" (a keyframe
    /// that took long to encode can be stamped a little before where the early frame was made to end).
    early: bool,
    last_duration: u32,
    count: u64,
    /// Sound: what its packets' times are moved by (ticks, at most half of Opus's 2.5 ms either way), so that it starts
    /// on the grid of Opus's packet lengths and silence of those lengths fills it from the recording's start exactly.
    shift: i64,
}

impl TrackState {
    fn pending_ticks(&self) -> u64 {
        self.base_ticks.map_or(0, |b| self.end_ticks - b)
    }

    fn push(&mut self, at_ticks: u64, duration: u32, flags: u32, data: &[u8]) {
        if self.base_ticks.is_none() {
            self.base_ticks = Some(at_ticks);
            self.end_ticks = at_ticks;
        }
        self.end_ticks += duration as u64;
        self.samples.push(SampleMeta { duration, size: data.len() as u32, flags });
        self.data.extend_from_slice(data);
        self.count += 1;
    }
}

/// What a finished recording holds.
#[derive(Clone, Debug, Default)]
pub struct Summary {
    pub duration_ns: u64,
    pub video_frames: u64,
    pub audio_packets: u64,
    pub fragments: u32,
    pub bytes: u64,
}

/// Marks `f` as a recording being written: an exclusive lock on the open file (`flock`), held while any descriptor of it
/// is open in this process, and dropped by the system when the process ends however it ends (a crash too). A recovery
/// in any process ([`crate::recover`]) leaves a locked file alone, and another recorder cannot take it over. Fails
/// (`WouldBlock`) when another process holds it.
pub fn lock_recording(f: &File) -> io::Result<()> {
    for attempt in 0..LOCK_TRIES {
        // SAFETY: flock on a descriptor we own; no memory is passed
        if unsafe { libc::flock(f.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } == 0 {
            return Ok(());
        }
        let e = io::Error::last_os_error();
        if e.kind() != io::ErrorKind::WouldBlock {
            return Err(e);
        }
        if attempt + 1 < LOCK_TRIES {
            std::thread::sleep(LOCK_WAIT);
        }
    }
    Err(io::Error::new(io::ErrorKind::WouldBlock, cast_core::tr("the file is being recorded by another program")))
}

/// A lock seen held is looked at again this many times, this far apart: a recorder holds it all along, while a child
/// another thread forks holds a copy of any descriptor open at that moment (and with it its lock: a probe's, a writer's
/// just closed) only until it runs its program, a moment later. Seen held once is not being recorded.
const LOCK_TRIES: u32 = 10;
const LOCK_WAIT: std::time::Duration = std::time::Duration::from_millis(25);

/// Whether another open file holds the recording lock on `f`'s file ([`lock_recording`]) all along [`LOCK_TRIES`]
/// looks: someone is writing it now.
pub fn being_recorded(f: &File) -> bool {
    for attempt in 0..LOCK_TRIES {
        // SAFETY: flock on a descriptor we own; a shared lock taken here is dropped right away
        unsafe {
            if libc::flock(f.as_raw_fd(), libc::LOCK_SH | libc::LOCK_NB) == 0 {
                libc::flock(f.as_raw_fd(), libc::LOCK_UN);
                return false;
            }
        }
        if io::Error::last_os_error().kind() != io::ErrorKind::WouldBlock {
            return false;
        }
        if attempt + 1 < LOCK_TRIES {
            std::thread::sleep(LOCK_WAIT);
        }
    }
    true
}

/// The folder a recording is written in, opened by the one rule that the file's opening ([`open_output`],
/// [`open_replacement`]) and the check made before the person is asked anything (the engine's `check_output_path`)
/// both apply, so the two never disagree: a directory that is not itself a symbolic link (links on the way to it are
/// followed, as in any path) and that belongs to this user. Its error is a sentence that names the folder and says why.
pub fn open_recording_folder(dir: &Path) -> io::Result<File> {
    let shown = |p: &Path| cast_core::text::escape_unsafe(&p.display().to_string());
    let c = CString::new(dir.as_os_str().as_bytes())
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, cast_core::tr("NUL in the folder name").to_string()))?;
    // SAFETY: c is a NUL-terminated path; the returned fd (if any) is owned below.
    let raw = unsafe { libc::open(c.as_ptr(), libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC) };
    if raw < 0 {
        let e = io::Error::last_os_error();
        let path = [("path", shown(dir))];
        let why = match (e.raw_os_error(), std::fs::symlink_metadata(dir)) {
            // (Linux says ENOTDIR, not ELOOP, for a link opened with O_DIRECTORY | O_NOFOLLOW: "the folder is not a folder")
            (Some(libc::ELOOP | libc::ENOTDIR), Ok(m)) if m.file_type().is_symlink() => match std::fs::canonicalize(dir) {
                Ok(real) if real.is_dir() => cast_core::trf(
                    "The folder {path} is a symbolic link: record into the folder it points to, {real}",
                    &[("path", shown(dir)), ("real", shown(&real))],
                ),
                _ => cast_core::trf("The folder {path} is a symbolic link that leads to no folder: record into a real folder", &path),
            },
            (Some(libc::ENOTDIR), Ok(_)) => cast_core::trf("{path} is not a folder", &path),
            (Some(libc::ENOENT), _) => cast_core::trf("The folder {path} does not exist", &path),
            (Some(libc::EACCES | libc::EPERM), _) => cast_core::trf("You may not open the folder {path}", &path),
            _ => cast_core::text::humane(&format!("{}: {e}", shown(dir))),
        };
        return Err(io::Error::new(e.kind(), why));
    }
    // SAFETY: raw is a fresh, valid fd that nothing else owns.
    let folder = File::from(unsafe { OwnedFd::from_raw_fd(raw) });
    // SAFETY: geteuid has no preconditions.
    if folder.metadata()?.uid() != unsafe { libc::geteuid() } {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            cast_core::trf("The folder {path} is not yours: record into a folder you own (for example ~/Videos)", &[("path", shown(dir))]),
        ));
    }
    Ok(folder)
}

/// Opens the output file safely: the folder must be a real directory (not a link) owned by this user
/// ([`open_recording_folder`]); a new file is created exclusively (never through a link, mode 0600); an existing one is
/// replaced only with `overwrite`, only if it is a regular file of this user with a single name that is empty or
/// already an MP4 (`ftyp`), and it is checked on the open file (no check-then-open race), so `.bashrc` or a planted
/// symlink are never truncated.
pub fn open_output(path: &Path, overwrite: bool) -> io::Result<File> {
    let (dir, cname) = our_folder(path)?;
    // SAFETY: geteuid has no preconditions.
    let me = unsafe { libc::geteuid() };
    let openat = |flags: libc::c_int| -> io::Result<File> {
        // SAFETY: dir is an open directory fd, cname a NUL-terminated name; the fd returned is owned right away.
        let fd = unsafe { libc::openat(dir.as_raw_fd(), cname.as_ptr(), flags | libc::O_NOFOLLOW | libc::O_CLOEXEC, 0o600 as libc::c_uint) };
        if fd < 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: fd is a fresh, valid fd that nothing else owns.
        Ok(File::from(unsafe { OwnedFd::from_raw_fd(fd) }))
    };
    match openat(libc::O_WRONLY | libc::O_CREAT | libc::O_EXCL) {
        Ok(f) => {
            lock_recording(&f)?;
            return Ok(f);
        }
        Err(e) if e.kind() == io::ErrorKind::AlreadyExists && overwrite => {}
        Err(e) => return Err(e),
    }
    let mut f = openat(libc::O_RDWR)?;
    let meta = f.metadata()?;
    if !meta.is_file() || meta.uid() != me || meta.nlink() != 1 {
        return Err(io::Error::new(io::ErrorKind::PermissionDenied, cast_core::tr("not a regular file of yours with a single name")));
    }
    // a recording another process is writing (or a recovery is finishing) is never taken over: locked before any change
    lock_recording(&f)?;
    let mut head = [0u8; 8];
    let n = f.read(&mut head)?;
    if n != 0 && !(n == 8 && &head[4..8] == b"ftyp") {
        return Err(io::Error::new(io::ErrorKind::PermissionDenied, cast_core::tr("the existing file is not an MP4 recording")));
    }
    f.set_len(0)?;
    // the read above moved the offset: the new recording starts at byte 0, with no hole
    f.seek(SeekFrom::Start(0))?;
    Ok(f)
}

/// The folder of `path` ([`open_recording_folder`]) and the file's name in it.
fn our_folder(path: &Path) -> io::Result<(File, CString)> {
    let bad = |m: &str| io::Error::new(io::ErrorKind::InvalidInput, m.to_string());
    let parent = path.parent().filter(|p| !p.as_os_str().is_empty()).ok_or_else(|| bad(cast_core::tr("the path has no folder")))?;
    let name = path.file_name().ok_or_else(|| bad(cast_core::tr("the path has no file name")))?;
    let cname = CString::new(name.as_bytes()).map_err(|_| bad(cast_core::tr("NUL in the file name")))?;
    Ok((open_recording_folder(parent)?, cname))
}

/// `name` in the open folder `dir`, never through a link.
fn open_in(dir: &File, name: &CString, flags: libc::c_int) -> io::Result<File> {
    // SAFETY: dir is an open directory fd, name a NUL-terminated name; the fd returned is owned right away.
    let fd = unsafe { libc::openat(dir.as_raw_fd(), name.as_ptr(), flags | libc::O_NOFOLLOW | libc::O_CLOEXEC, 0o600 as libc::c_uint) };
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: fd is a fresh, valid fd that nothing else owns.
    Ok(File::from(unsafe { OwnedFd::from_raw_fd(fd) }))
}

/// Whether the open file is a recording of ours that may be replaced: a regular file of this user with a single name,
/// empty or an MP4 (`ftyp`), that nobody is recording now. Read by position: the file is not changed.
fn replaceable(f: &File) -> io::Result<()> {
    let meta = f.metadata()?;
    // SAFETY: geteuid has no preconditions.
    if !meta.is_file() || meta.uid() != unsafe { libc::geteuid() } || meta.nlink() != 1 {
        return Err(io::Error::new(io::ErrorKind::PermissionDenied, cast_core::tr("not a regular file of yours with a single name")));
    }
    if being_recorded(f) {
        return Err(io::Error::new(io::ErrorKind::WouldBlock, cast_core::tr("the file is being recorded by another program")));
    }
    let mut head = [0u8; 8];
    let n = f.read_at(&mut head, 0)?;
    if n != 0 && !(n == 8 && &head[4..8] == b"ftyp") {
        return Err(io::Error::new(io::ErrorKind::PermissionDenied, cast_core::tr("the existing file is not an MP4 recording")));
    }
    Ok(())
}

/// Replacing a recording without losing it if the new one never starts: checks that `path` is a recording of ours (on
/// the open file), then creates a new private file next to it (`.<name>.nova-<pid>.mp4`, exclusive, never through a
/// link). The old file is not touched; [`commit_replacement`] puts the new one in its place once it has frames.
pub fn open_replacement(path: &Path) -> io::Result<(File, std::path::PathBuf)> {
    let (dir, cname) = our_folder(path)?;
    replaceable(&open_in(&dir, &cname, libc::O_RDONLY)?)?;
    let tmp_name = format!(".{}.nova-{}.mp4", path.file_name().unwrap_or_default().to_string_lossy(), std::process::id());
    let ctmp = CString::new(tmp_name.as_bytes()).map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, cast_core::tr("NUL in the file name")))?;
    let f = open_in(&dir, &ctmp, libc::O_WRONLY | libc::O_CREAT | libc::O_EXCL)?;
    lock_recording(&f)?;
    Ok((f, path.with_file_name(tmp_name)))
}

/// Puts the replacement `tmp` in the place of `path` (one rename in the same folder), only if `path` is still a
/// recording of ours (or is gone): a file that became something else is never replaced.
pub fn commit_replacement(tmp: &Path, path: &Path) -> io::Result<()> {
    let (dir, cname) = our_folder(path)?;
    match open_in(&dir, &cname, libc::O_RDONLY) {
        Ok(f) => replaceable(&f)?,
        Err(e) if e.kind() == io::ErrorKind::NotFound => {}
        Err(e) => return Err(e),
    }
    std::fs::rename(tmp, path)
}

/// Removes `path` if it is still the file `ours` (same device and inode, not a link) and it holds nothing recorded: empty,
/// or only our header (a start that recorded nothing). Never a file with a frame or a sound in it, nor one with a torn
/// fragment (a tail a recovery can read), nor a file someone else put at that name meanwhile, nor a link. Returns whether
/// it was removed.
pub fn remove_if_ours_and_unrecorded(ours: &File, path: &Path) -> bool {
    let (Ok(mine), Ok(there)) = (ours.metadata(), std::fs::symlink_metadata(path)) else { return false };
    if !there.is_file() || there.dev() != mine.dev() || there.ino() != mine.ino() {
        return false;
    }
    let empty = there.len() == 0 || crate::inspect::inspect_file(path).is_ok_and(|i| i.tracks.iter().all(|t| t.samples == 0) && i.tail_bytes == 0);
    empty && std::fs::remove_file(path).is_ok()
}

/// Removes `path` if it is still the file `ours` (same device and inode, not a link), whatever it holds: what a cancelled
/// start created. A file someone else put at that name meanwhile, or a link, is not touched.
pub fn remove_if_ours(ours: &File, path: &Path) -> bool {
    let (Ok(mine), Ok(there)) = (ours.metadata(), std::fs::symlink_metadata(path)) else { return false };
    there.is_file() && there.dev() == mine.dev() && there.ino() == mine.ino() && std::fs::remove_file(path).is_ok()
}

/// Removes `path` if it is still the file `ours` (same device and inode, not a link) and it is empty (0 bytes). A file
/// someone else put at that name meanwhile, or a link, is not touched. Returns whether it was removed.
pub fn remove_if_ours_and_empty(ours: &File, path: &Path) -> bool {
    let (Ok(mine), Ok(there)) = (ours.metadata(), std::fs::symlink_metadata(path)) else { return false };
    if !there.is_file() || there.dev() != mine.dev() || there.ino() != mine.ino() || there.len() != 0 || mine.len() != 0 {
        return false;
    }
    std::fs::remove_file(path).is_ok()
}

pub struct Writer {
    file: File,
    end: u64,
    /// When the recording was stopped (media ns), once known.
    stop_ns: Option<u64>,
    tracks: Vec<TrackState>,
    seq: u32,
    fragment_ns: u64,
    sync: bool,
    moof: Vec<u8>,
    mvhd_duration_at: u64,
    mehd_duration_at: u64,
    /// Video fragments' (decode time, moof offset), for the `mfra` seek index.
    keyframes: Vec<(u64, u64)>,
    /// What is published (on disk): a recording with a video fragment there has a picture.
    published: Arc<Published>,
    /// Publishes the fragments off this thread (with `sync`).
    publisher: Option<Publisher>,
    /// This writer's life (its publisher's, and its last sync's: [`Writer::released_by`]).
    life: Arc<Lifeline>,
    /// For the tests: while set, this writer's syncs wait (a disk that does not finish).
    stuck: Arc<AtomicBool>,
    /// For the tests: while set, the last sync of `finish` fails (EIO: a disk that comes back with an error).
    last_sync_fails: Arc<AtomicBool>,
    /// Where on disk the last video sample's duration is, and when that sample starts (ticks): a still picture's length
    /// grows there while nothing comes ([`Writer::tick`]).
    last_video_duration: Option<(u64, u64)>,
    /// How far the sound has come (media ns, the furthest of its tracks).
    sound_ns: u64,
    /// When the picture on screen came, in the sound's time and in its own (ticks): how long it has been there is how
    /// far the sound went since, whatever the sound's lag behind the pictures.
    picture_came: Option<(u64, u64)>,
}

impl Writer {
    /// Creates the file ([`open_output`]) and writes `ftyp` + `moov` (synced: an empty recording is already a valid
    /// file).
    pub fn create(path: &Path, config: &Config, overwrite: bool) -> io::Result<Writer> {
        // (nothing is made on a disk that has not finished what earlier writers wrote: not even an empty file)
        let parent = path.parent().filter(|p| !p.as_os_str().is_empty()).unwrap_or(Path::new("."));
        if let Ok(m) = std::fs::metadata(parent) {
            disk_free(m.dev())?;
        }
        Self::from_file(open_output(path, overwrite)?, config)
    }

    /// Writes `ftyp` + `moov` to a file already opened for writing at its start (`create` for callers that opened
    /// the file themselves, and for tests that need a failing disk).
    pub fn from_file(file: File, config: &Config) -> io::Result<Writer> {
        // (a disk that has not finished what earlier writers wrote: nothing is begun on it, nothing piles up; a clip
        // written at once, without syncs on the way, too: round 34, they were not counted)
        let dev = file.metadata()?.dev();
        disk_free(dev)?;
        let mut tracks = Vec::new();
        let mut id = 1;
        if config.video.is_some() {
            tracks.push(TrackState::new(id, VIDEO_TIMESCALE, true));
            id += 1;
        }
        for _ in &config.audio {
            tracks.push(TrackState::new(id, AUDIO_TIMESCALE, false));
            id += 1;
        }
        let mut head = Vec::with_capacity(4096);
        ftyp(&mut head, config);
        let (mvhd_at, mehd_at) = moov(&mut head, config, now_mp4(), Tracks::Default);
        let mut w = Writer {
            file,
            end: 0,
            stop_ns: None,
            tracks,
            seq: 0,
            fragment_ns: config.fragment_ns.max(100_000_000),
            sync: config.sync,
            moof: Vec::with_capacity(64 << 10),
            mvhd_duration_at: mvhd_at as u64,
            mehd_duration_at: mehd_at as u64,
            keyframes: Vec::new(),
            published: Arc::new(Published::default()),
            publisher: None,
            life: Lifeline::new(dev),
            stuck: Arc::new(AtomicBool::new(false)),
            last_sync_fails: Arc::new(AtomicBool::new(false)),
            last_video_duration: None,
            sound_ns: 0,
            picture_came: None,
        };
        w.file.write_all(&head)?;
        w.end = head.len() as u64;
        if w.sync {
            // the header synced off this thread too (an empty recording is a valid file once it is on disk): three of
            // them at a recording's start (its ISO files) held the mux back for seconds on a slow disk (round 31)
            let p = Publisher::start(&w.file, w.published.clone(), w.stuck.clone(), w.life.clone())?;
            if let Some(jobs) = &p.jobs {
                let _ = jobs.send((HEADER, false));
            }
            w.publisher = Some(p);
        }
        Ok(w)
    }

    fn video_index(&self) -> Option<usize> {
        self.tracks.iter().position(|t| t.video)
    }

    /// Adds a video sample (MP4 form, [`crate::avc::annexb_to_sample`]) presented at `pts_ns` (media time). Samples
    /// must come in presentation order without reordering (the encoders here make no B-frames).
    pub fn write_video(&mut self, data: &[u8], pts_ns: u64, keyframe: bool) -> io::Result<()> {
        let Some(vi) = self.video_index() else { return Ok(()) };
        let ticks = ns_to_ticks(pts_ns, VIDEO_TIMESCALE);
        // the picture on disk ([`Writer::tick`], or left early for the sound) lasts until this frame: its length there,
        // which was only how long it had been on screen so far (or a guess of "now" that this frame may come before: the
        // mux behind a slow disk, round 31), becomes exactly that, so this frame keeps its own time, no gap, no frames
        // squeezed after a guess
        self.end_picture_on_disk(vi, ticks)?;
        let t = &mut self.tracks[vi];
        if let Some((prev, prev_key)) = t.held.take() {
            // a timestamp that does not advance still gets one tick (players reject zero durations)
            let duration = ticks.saturating_sub(prev).max(1) as u32;
            let at = if t.base_ticks.is_none() { prev } else { t.end_ticks };
            let held = std::mem::take(&mut t.held_data);
            t.push(at, duration, if prev_key { FLAGS_SYNC } else { FLAGS_NON_SYNC }, &held);
            t.held_data = held;
            t.last_duration = duration;
        } else if t.count > 0 && ticks < t.end_ticks && !t.early {
            // never go back in time
            return Ok(());
        }
        // a frame right after the early one: kept, at the end of what is written if it is stamped before it
        let ticks = if std::mem::take(&mut self.tracks[vi].early) { ticks.max(self.tracks[vi].end_ticks) } else { ticks };
        let fragment_ticks = ns_to_ticks(self.fragment_ns, VIDEO_TIMESCALE);
        let pending = self.tracks[vi].pending_ticks();
        let pending_bytes: usize = self.tracks.iter().map(|t| t.data.len()).sum();
        let samples: usize = self.tracks.iter().map(|t| t.samples.len()).sum();
        // a fragment at the keyframe every fragment (keyframes come every 2 s of media); after a cut elsewhere (the
        // picture to disk when the time went on), at the next keyframe half a fragment on, so the cuts are back at
        // keyframes; and never more than a fragment and a quarter waiting, keyframe or not (docs/GRAVADOR-TEMPO.md: the
        // bound on what a crash loses)
        let cut = if keyframe { pending >= fragment_ticks / 2 } else { pending >= fragment_ticks + fragment_ticks / 4 };
        if cut || pending_bytes > MAX_PENDING_BYTES || samples >= MAX_FRAGMENT_SAMPLES {
            self.flush()?;
        }
        let t = &mut self.tracks[vi];
        // the first picture is on screen from the recording's start (a still screen sends its first frame late: its
        // track would start seconds in, and players would add that to its length: round 27)
        let first = t.count == 0 && t.base_ticks.is_none();
        let held_at = if first { 0 } else { ticks.max(t.end_ticks) };
        t.held = Some((held_at, keyframe));
        self.picture_came = Some((self.sound_ns, ticks.max(held_at)));
        let t = &mut self.tracks[vi];
        t.held_data.clear();
        t.held_data.extend_from_slice(data);
        Ok(())
    }

    /// Adds an audio packet of audio track `index` (0-based among the audio tracks) starting at `pts_ns` and lasting
    /// `duration` samples at 48 kHz. Each packet goes at its own time (with other tracks, all of the track's moved by
    /// the same at most 1.25 ms: see below); later ones follow it.
    pub fn write_audio(&mut self, index: usize, data: &[u8], pts_ns: u64, duration: u32) -> io::Result<()> {
        let first_audio = self.tracks.iter().position(|t| !t.video).unwrap_or(self.tracks.len());
        let others = self.tracks.len() > 1;
        let Some(t) = self.tracks.get_mut(first_audio + index) else { return Ok(()) };
        let own = ns_to_ticks(pts_ns, AUDIO_TIMESCALE);
        // with other tracks (the picture, another sound), the sound starts at the recording's start as the picture
        // does (a file of one sound, an ISO track, starts where it starts: players read it right): sound that starts later (the
        // desktop's came 9 s in; anyone's first packet comes some ms in) is preceded by silence from 0. Players read a
        // track that starts late as that much longer, whether it starts 9 s in (37.47 s read as 46.56: round 28) or 19
        // ms (22.339 s of sound and picture read as 22.358: round 33), unless they never see where it starts (a still
        // screen: then they read 22.339): only a recording whose tracks all start at 0 reads the same in all of them.
        // Opus's packets last 2.5, 5, 10 or 20 ms (an empty CELT frame of that length, its TOC byte only, stereo as the
        // sound, is silence): silence fills 0 to the nearest multiple of 2.5 ms to the sound's first packet, and all
        // of the sound is moved by that, at most 1.25 ms (well under a frame), the same for all of it.
        // (in fragments of at most MAX_FRAGMENT_SAMPLES: an hour of it is many fragments, each one the recovery reads)
        if t.count == 0 && others {
            const GRID: u64 = 120;
            let start = (own + GRID / 2) / GRID * GRID;
            t.shift = start as i64 - own as i64;
            let stereo = data.first().map_or(0, |toc| toc & 0x04);
            let mut from = 0;
            // the part under 20 ms first (10, 5, 2.5 ms: its multiple of 2.5 ms in binary), then 20 ms packets
            let under = start % 960 / GRID;
            for (bit, len, config) in [(4, 480u32, 30u8), (2, 240, 29), (1, 120, 28)] {
                if under & bit != 0 {
                    self.tracks[first_audio + index].push(from, len, FLAGS_SYNC, &[config << 3 | stereo]);
                    from += u64::from(len);
                }
            }
            while from < start {
                self.tracks[first_audio + index].push(from, 960, FLAGS_SYNC, &[0xf8 | stereo]);
                from += 960;
                self.flush_if_full()?;
            }
        }
        let shift = self.tracks[first_audio + index].shift;
        // each packet at its own time (the capture's sample count, gaps and drift corrected there): packets that never
        // reached the writer (its queue full, a stuck disk) are silence in their place, so what comes after stays with
        // the picture (round 32: 10 s of sound lost and the rest played ahead of it); one whose time is already covered
        // is left out for the same reason
        let pts = own.saturating_add_signed(shift);
        let t = &self.tracks[first_audio + index];
        if t.count > 0 {
            if pts.saturating_add(u64::from(duration)) <= t.end_ticks {
                return Ok(());
            }
            if duration == 960 && pts >= t.end_ticks + 960 {
                let silence = [0xf8 | data.first().map_or(0, |toc| toc & 0x04)];
                while self.tracks[first_audio + index].end_ticks + 960 <= pts {
                    let from = self.tracks[first_audio + index].end_ticks;
                    self.tracks[first_audio + index].push(from, 960, FLAGS_SYNC, &silence);
                    self.flush_if_full()?;
                }
            }
        }
        let at = if self.tracks[first_audio + index].count == 0 { pts } else { self.tracks[first_audio + index].end_ticks };
        self.tracks[first_audio + index].push(at, duration, FLAGS_SYNC, data);
        self.flush_if_full()?;
        if self.video_index().is_none() {
            // no video to cut fragments on keyframes: cut on time
            if self.tracks[first_audio + index].pending_ticks() >= ns_to_ticks(self.fragment_ns, AUDIO_TIMESCALE) {
                self.flush()?;
            }
        } else {
            // the time goes on as far as the sound went since the picture on screen came (its own progress, never the
            // mux's clock, and whatever its lag behind the pictures): that picture goes to disk, or its length there
            // follows, as when nothing comes ([`Writer::tick`])
            let sound_end_ns = cast_core::clock::ticks_to_ns(self.tracks[first_audio + index].end_ticks, AUDIO_TIMESCALE);
            self.sound_ns = self.sound_ns.max(sound_end_ns);
            // (the picture's "now", in nanoseconds: where the frame on screen ends if it goes to disk with the sound)
            let mut picture_now_ns = sound_end_ns;
            if let Some((sound_then, picture_then)) = self.picture_came {
                let now = picture_then.saturating_add(ns_to_ticks(self.sound_ns.saturating_sub(sound_then), VIDEO_TIMESCALE));
                picture_now_ns = cast_core::clock::ticks_to_ns(now, VIDEO_TIMESCALE);
                self.time_goes_on(now)?;
            }
            let pending_bytes: usize = self.tracks.iter().map(|t| t.data.len()).sum();
            // frames cut a fragment at a keyframe every 2 s; when they stop (a still screen, an encoder that lost them)
            // the sound goes to disk on time anyway, with the frames it waited with: it never waits in memory for frames
            // that may not come (a crash would lose it). With the picture already on disk (no frame waiting: a still
            // screen, or no frame at all), each fragment's length of it; with frames waiting, a fragment and a quarter
            // (they cut at their keyframe every fragment, before this): a crash loses at most that of any track (round
            // 31: up to 6 s of sound lost with the picture on disk)
            let vi = self.video_index().unwrap_or(0);
            let still = self.tracks[vi].held.is_none() && self.tracks[vi].samples.is_empty();
            let fragment = ns_to_ticks(self.fragment_ns, AUDIO_TIMESCALE);
            let waits = if still { fragment } else { fragment + fragment / 4 };
            let sound_waiting = self.tracks[first_audio + index].pending_ticks() >= waits;
            if sound_waiting {
                // the frame on screen (held until the next one gives its duration) goes too: a crash during a still
                // screen does not lose the picture (lasting until the picture's now, for now: the next frame sets it)
                self.push_held_video(picture_now_ns.saturating_add(200_000_000));
            }
            if pending_bytes > MAX_PENDING_BYTES || sound_waiting {
                self.flush()?;
            }
        }
        Ok(())
    }

    /// Writes the pending samples as a fragment when they are [`MAX_FRAGMENT_SAMPLES`].
    fn flush_if_full(&mut self) -> io::Result<()> {
        if self.tracks.iter().map(|t| t.samples.len()).sum::<usize>() >= MAX_FRAGMENT_SAMPLES {
            self.flush()?;
        }
        Ok(())
    }

    /// Puts the held frame (the one on screen) in the pending samples now, lasting until a little before `until_ns` (the
    /// sound's end: frames that come right after it are not "back in time"); the next frame starts the timeline again
    /// at its own time.
    fn push_held_video(&mut self, until_ns: u64) {
        let Some(vi) = self.video_index() else { return };
        let t = &mut self.tracks[vi];
        let Some((prev, key)) = t.held.take() else { return };
        let at = if t.base_ticks.is_none() { prev } else { t.end_ticks };
        let until = ns_to_ticks(until_ns.saturating_sub(200_000_000), VIDEO_TIMESCALE);
        let duration = until.saturating_sub(at).clamp(1, u64::from(u32::MAX)) as u32;
        let held = std::mem::take(&mut t.held_data);
        t.push(at, duration, if key { FLAGS_SYNC } else { FLAGS_NON_SYNC }, &held);
        t.held_data = held;
        // (the still period is not a frame's usual duration: the last frame of the file keeps the one it had)
        t.reopen = true;
        t.early = true;
    }

    /// Time goes on with nothing coming (`now_ns`, media time): a still screen sends no frames, and without sound
    /// nothing else would close a fragment, so a crash would lose all the still time (round 30: 31.7 s of 40). The
    /// picture on screen goes to disk once it has been there half a fragment's length, lasting until now; and then, while
    /// nothing comes, its length on disk grows to now (its duration rewritten in place, every half fragment). A crash
    /// then loses at most about a fragment. Call it every fraction of a second when nothing else comes.
    pub fn tick(&mut self, now_ns: u64) -> io::Result<()> {
        self.time_goes_on(ns_to_ticks(now_ns, VIDEO_TIMESCALE))
    }

    /// The recording is paused at `now_ns` (media time, which stands still until it resumes): what it wrote so far goes
    /// to disk now as a fragment, the picture on screen lasting until the pause. A pause may last long, and nothing else
    /// closes a fragment meanwhile: a crash during it lost what came after the last one (F21: 1.3 s of before the
    /// pause). The first frame after the pause sets that picture's length for good ([`Writer::write_video`]). Called
    /// again at the same pause, it writes nothing.
    pub fn close_fragment(&mut self, now_ns: u64) -> io::Result<()> {
        // (push_held_video ends the picture 200 ms before what it is given)
        self.push_held_video(now_ns.saturating_add(200_000_000));
        self.flush()
    }

    /// [`Writer::tick`] with "now" in the picture's ticks.
    fn time_goes_on(&mut self, now: u64) -> io::Result<()> {
        let Some(vi) = self.video_index() else { return Ok(()) };
        let fragment = ns_to_ticks(self.fragment_ns, VIDEO_TIMESCALE);
        let t = &self.tracks[vi];
        if let Some((held, _)) = t.held {
            // the picture on screen half a fragment, or what is waiting a fragment and a quarter (a slow source whose
            // keyframes do not come every fragment: 2 frames a second never reached the disk in 3.4 s, round 31; frames
            // that come do cut at their keyframe every fragment, before this): to disk, the picture lasting until now
            if now >= held.saturating_add(fragment / 2) || t.base_ticks.is_some_and(|b| now >= b.saturating_add(fragment + fragment / 4)) {
                // (push_held_video ends the picture 200 ms before what it is given: it is given now + 200 ms)
                self.push_held_video(cast_core::clock::ticks_to_ns(now, VIDEO_TIMESCALE).saturating_add(200_000_000));
                self.flush()?;
            }
            return Ok(());
        }
        // the picture already on disk, the last thing of its track there, and nothing since: it lasts until now, for
        // now (the next frame sets its length for good, [`Writer::write_video`])
        if t.early && t.samples.is_empty() && now >= t.end_ticks.saturating_add(fragment / 2) {
            self.set_picture_on_disk(vi, now)?;
        }
        Ok(())
    }

    /// The picture on disk with nothing after it (no frame since it went: [`Writer::tick`], or left early for the
    /// sound) ends at `ticks`, the next frame's time: its duration rewritten in place (never under a tick).
    fn end_picture_on_disk(&mut self, vi: usize, ticks: u64) -> io::Result<()> {
        let t = &self.tracks[vi];
        if t.held.is_none() && t.early && t.samples.is_empty() && t.end_ticks != ticks {
            self.set_picture_on_disk(vi, ticks)?;
        }
        Ok(())
    }

    /// Rewrites the duration of the last video sample on disk so it ends at `until` (in place: 4 bytes of its index).
    fn set_picture_on_disk(&mut self, vi: usize, until: u64) -> io::Result<()> {
        let Some((at, start)) = self.last_video_duration else { return Ok(()) };
        let duration = until.saturating_sub(start).clamp(1, u64::from(u32::MAX)) as u32;
        // (no sync of its own: the next fragment's, before it is published, takes this with it, so a shorter length is on
        // disk before the frame after it; a longer one lost in a power cut is only a shorter still picture)
        self.file.write_all_at(&duration.to_be_bytes(), at)?;
        self.tracks[vi].end_ticks = start + u64::from(duration);
        Ok(())
    }

    /// The recording was stopped at `ns` (media time): the picture on screen then lasts until it (a still screen at the
    /// end is not cut short to one frame).
    pub fn end_at(&mut self, ns: u64) {
        self.stop_ns = Some(ns);
    }

    /// Writes the pending samples as one fragment: the index goes out as `free`, then the data, then (after a sync)
    /// the index is published as `moof`.
    fn flush(&mut self) -> io::Result<()> {
        if self.tracks.iter().all(|t| t.samples.is_empty()) {
            return Ok(());
        }
        self.seq += 1;
        let moof_at = self.end;
        let m = &mut self.moof;
        m.clear();
        let moof = open(m, b"moof");
        let mfhd = open_full(m, b"mfhd", 0, 0);
        boxes::u32(m, self.seq);
        close(m, mfhd);
        let mut data_offsets = Vec::with_capacity(self.tracks.len());
        // (the last video sample's duration: where in the index, and when that sample starts)
        let mut last_video: Option<(usize, u64)> = None;
        for t in self.tracks.iter().filter(|t| !t.samples.is_empty()) {
            let traf = open(m, b"traf");
            // default-base-is-moof: data offsets count from the moof's first byte
            let tfhd = open_full(m, b"tfhd", 0, 0x02_0000);
            boxes::u32(m, t.id);
            close(m, tfhd);
            let tfdt = open_full(m, b"tfdt", 1, 0);
            boxes::u64(m, t.base_ticks.unwrap_or(0));
            close(m, tfdt);
            // data offset, and per sample: duration, size, flags
            let trun = open_full(m, b"trun", 0, 0x0001 | 0x0100 | 0x0200 | 0x0400);
            boxes::u32(m, t.samples.len() as u32);
            data_offsets.push(m.len());
            boxes::u32(m, 0);
            for (k, s) in t.samples.iter().enumerate() {
                if t.video && k + 1 == t.samples.len() {
                    last_video = Some((m.len(), t.end_ticks - u64::from(s.duration)));
                }
                boxes::u32(m, s.duration);
                boxes::u32(m, s.size);
                boxes::u32(m, s.flags);
            }
            close(m, trun);
            close(m, traf);
        }
        close(m, moof);
        let moof_len = m.len();
        let data_len: usize = self.tracks.iter().map(|t| t.data.len()).sum();
        let mut offset = moof_len + 8;
        for (i, t) in self.tracks.iter().filter(|t| !t.samples.is_empty()).enumerate() {
            m[data_offsets[i]..data_offsets[i] + 4].copy_from_slice(&(offset as u32).to_be_bytes());
            offset += t.data.len();
        }
        // until its data is on disk, the index is a box players skip
        m[4..8].copy_from_slice(b"free");
        m.extend_from_slice(&((data_len + 8) as u32).to_be_bytes());
        m.extend_from_slice(b"mdat");
        self.file.write_all(m)?;
        for t in &self.tracks {
            self.file.write_all(&t.data)?;
        }
        let video = self.video_index().is_some_and(|vi| !self.tracks[vi].samples.is_empty());
        match self.publisher.as_ref().and_then(|p| p.jobs.as_ref()) {
            // synced and published off this thread, in order (waits when [`PUBLISH_QUEUE`] already wait)
            Some(jobs) => {
                if let Some(e) = self.published.failed() {
                    return Err(e);
                }
                jobs.send((moof_at, video)).map_err(|_| self.published.failed().unwrap_or_else(|| io::Error::other("the publisher stopped")))?;
            }
            None => {
                self.file.write_all_at(b"moof", moof_at + 4)?;
                self.published.count(video);
            }
        }
        if let Some((at, start)) = last_video {
            self.last_video_duration = Some((moof_at + at as u64, start));
        }
        self.end += (moof_len + 8 + data_len) as u64;
        if let Some(vi) = self.video_index() {
            let v = &self.tracks[vi];
            if v.samples.first().is_some_and(|s| s.flags == FLAGS_SYNC) {
                self.keyframes.push((v.base_ticks.unwrap_or(0), moof_at));
            }
        }
        for t in &mut self.tracks {
            if !t.samples.is_empty() {
                // after a frame that went early, the timeline starts again at the next frame's own time
                t.base_ticks = if std::mem::take(&mut t.reopen) { None } else { Some(t.end_ticks) };
            }
            t.samples.clear();
            t.data.clear();
        }
        Ok(())
    }

    /// Writes what is pending, the seek index (`mfra`) and the final durations, and syncs.
    pub fn finish(mut self) -> io::Result<Summary> {
        let stop = self.stop_ns.map(|ns| ns_to_ticks(ns, VIDEO_TIMESCALE));
        if let Some(vi) = self.video_index() {
            let t = &mut self.tracks[vi];
            if let Some((prev, key)) = t.held.take() {
                let usual = if t.last_duration > 0 { t.last_duration } else { VIDEO_TIMESCALE / 60 };
                let at = if t.base_ticks.is_none() { prev } else { t.end_ticks };
                // the last picture lasts until the stop (a still screen at the end), at least a frame
                let duration = stop.map_or(usual, |s| s.saturating_sub(at).clamp(u64::from(usual), u64::from(u32::MAX)) as u32);
                let held = std::mem::take(&mut t.held_data);
                t.push(at, duration, if key { FLAGS_SYNC } else { FLAGS_NON_SYNC }, &held);
            } else if let Some(s) = stop.filter(|s| t.early && t.samples.is_empty() && *s != t.end_ticks) {
                // the picture went to disk early (a still screen) and nothing came since: it lasts until the stop (its
                // length there rewritten, as when the time went on; decoded once, a keyframe or not)
                self.set_picture_on_disk(vi, s)?;
            }
        }
        self.flush()?;
        // everything published before the seek index and the durations
        if let Some(p) = self.publisher.as_mut() {
            p.drain();
        }
        if let Some(e) = self.published.failed() {
            return Err(e);
        }
        if let Some(vi) = self.video_index() {
            let m = mfra_box(self.tracks[vi].id, &self.keyframes);
            self.file.write_all(&m)?;
            self.end += m.len() as u64;
        }
        let duration_ns = self.tracks.iter().map(|t| cast_core::clock::ticks_to_ns(t.end_ticks, t.timescale)).max().unwrap_or(0);
        let movie = ns_to_ticks(duration_ns, MOVIE_TIMESCALE);
        self.file.write_all_at(&movie.to_be_bytes(), self.mvhd_duration_at)?;
        self.file.write_all_at(&movie.to_be_bytes(), self.mehd_duration_at)?;
        // (the last sync held by the disk counts as the publisher's do, for a recording already released, or a clip)
        self.life.syncing(|| sync_all(&self.file, &self.stuck))?;
        if self.last_sync_fails.load(Ordering::Acquire) {
            return Err(io::Error::from_raw_os_error(libc::EIO));
        }
        Ok(Summary {
            duration_ns,
            video_frames: self.tracks.iter().filter(|t| t.video).map(|t| t.count).sum(),
            audio_packets: self.tracks.iter().filter(|t| !t.video).map(|t| t.count).sum(),
            fragments: self.seq,
            bytes: self.end,
        })
    }

    /// Fragments with video published (with `sync`, on disk): a recording with one is a playable file.
    pub fn video_fragments(&self) -> u32 {
        self.published.video_fragments.load(Ordering::Acquire)
    }

    /// Fragments published (on disk; sound alone counts).
    pub fn fragments(&self) -> u32 {
        self.published.fragments.load(Ordering::Acquire)
    }

    /// The recording into this writer stops when `released` is set (its file is then being finished, on a thread of its
    /// own): from then on its publisher, held in a sync by the disk, counts in the disk's limit as one given up does (a
    /// stuck disk never piles up recordings stopped on it: round 34).
    pub fn released_by(&self, released: Arc<AtomicBool>) {
        let _ = self.life.released.set(released);
    }

    /// For the tests: a watch on this writer's life (its publisher's, and its last sync's; a clip has no publisher).
    #[doc(hidden)]
    pub fn publisher_watch(&self) -> Option<PublisherWatch> {
        Some(PublisherWatch(self.life.clone()))
    }

    /// For the tests: while the flag is set, this writer's syncs (its publisher's, and the last one of `finish`) wait: a
    /// disk that does not finish.
    #[doc(hidden)]
    pub fn stuck_disk(&self) -> Arc<AtomicBool> {
        self.stuck.clone()
    }

    /// For the tests: while the flag is set, the last sync of `finish` fails (EIO).
    #[doc(hidden)]
    pub fn last_sync_fails(&self) -> Arc<AtomicBool> {
        self.last_sync_fails.clone()
    }

    /// Waits (up to `max`) until every fragment written is published; whether they are (the tests).
    #[doc(hidden)]
    pub fn wait_published(&self, max: std::time::Duration) -> bool {
        let until = std::time::Instant::now() + max;
        while self.fragments() < self.seq {
            if std::time::Instant::now() > until || self.published.failed().is_some() {
                return false;
            }
            std::thread::sleep(std::time::Duration::from_millis(2));
        }
        true
    }

    /// Bytes written so far.
    pub fn bytes(&self) -> u64 {
        self.end
    }
}

impl TrackState {
    fn new(id: u32, timescale: u32, video: bool) -> Self {
        TrackState {
            id,
            timescale,
            video,
            base_ticks: None,
            end_ticks: 0,
            samples: Vec::with_capacity(256),
            data: Vec::with_capacity(if video { 4 << 20 } else { 64 << 10 }),
            held: None,
            held_data: Vec::with_capacity(if video { 512 << 10 } else { 0 }),
            reopen: false,
            early: false,
            last_duration: 0,
            count: 0,
            shift: 0,
        }
    }
}

/// The seek index written at the end of a finished recording: the video fragments' (decode time, moof offset).
pub(crate) fn mfra_box(video_id: u32, keyframes: &[(u64, u64)]) -> Vec<u8> {
    let mut m = Vec::with_capacity(64 + keyframes.len() * 19);
    let mfra = open(&mut m, b"mfra");
    let tfra = open_full(&mut m, b"tfra", 1, 0);
    boxes::u32(&mut m, video_id);
    // traf, trun and sample numbers in one byte each
    boxes::u32(&mut m, 0);
    boxes::u32(&mut m, keyframes.len() as u32);
    for (time, at) in keyframes {
        boxes::u64(&mut m, *time);
        boxes::u64(&mut m, *at);
        m.extend_from_slice(&[1, 1, 1]);
    }
    close(&mut m, tfra);
    let mfro = open_full(&mut m, b"mfro", 0, 0);
    let mfro_size = (m.len() - mfra + 4) as u32;
    boxes::u32(&mut m, mfro_size);
    close(&mut m, mfro);
    close(&mut m, mfra);
    m
}

fn ftyp(b: &mut Vec<u8>, config: &Config) {
    let at = open(b, b"ftyp");
    b.extend_from_slice(b"isom");
    boxes::u32(b, 0x200);
    b.extend_from_slice(b"isomiso6mp41");
    match config.video.as_ref().map(|v| v.codec) {
        Some(VideoCodec::H264) => b.extend_from_slice(b"avc1"),
        Some(VideoCodec::Hevc) => b.extend_from_slice(b"hvc1"),
        None => {}
    }
    if !config.audio.is_empty() {
        b.extend_from_slice(b"Opus");
    }
    close(b, at);
}

/// Seconds between 1904-01-01 (MP4's epoch) and 1970-01-01.
const MP4_EPOCH_OFFSET: u64 = 2_082_844_800;

fn now_mp4() -> u64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_secs()) + MP4_EPOCH_OFFSET
}

/// What the writer puts in a new file before anything is recorded (`ftyp` + `moov`), made at `now` (MP4 seconds); with
/// where in it the durations are that finishing writes (mvhd's, mehd's).
/// With [`Tracks::AllEnabled`], as the writer made it before the first sound track was the one played.
pub(crate) fn empty_header(config: &Config, now: u64, played: Tracks) -> (Vec<u8>, [usize; 2]) {
    let mut head = Vec::with_capacity(4096);
    ftyp(&mut head, config);
    let (mvhd, mehd) = moov(&mut head, config, now, played);
    (head, [mvhd, mehd])
}

/// Which sound tracks a file says are played (`tkhd`'s enabled flag and alternate group).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Tracks {
    /// The first sound track (a recording's mix) is the one played: the only one enabled, all the sound tracks in one
    /// alternate group (as ffmpeg writes them; QuickTime then plays that one, not all of them at once). The others are
    /// for editing.
    Default,
    /// Every track enabled, no group: the writer's files before (still recognised, to finish one cut short).
    AllEnabled,
}

/// Writes `moov`, made at `now` (MP4 seconds); returns where mvhd's and mehd's durations are (patched at the end).
fn moov(b: &mut Vec<u8>, config: &Config, now: u64, played: Tracks) -> (usize, usize) {
    let moov = open(b, b"moov");
    let mvhd = open_full(b, b"mvhd", 1, 0);
    boxes::u64(b, now);
    boxes::u64(b, now);
    boxes::u32(b, MOVIE_TIMESCALE);
    let mvhd_duration = b.len();
    boxes::u64(b, 0);
    boxes::u32(b, 0x0001_0000);
    boxes::u16(b, 0x0100);
    boxes::zeros(b, 10);
    boxes::matrix(b);
    boxes::zeros(b, 24);
    let tracks = config.video.is_some() as u32 + config.audio.len() as u32;
    boxes::u32(b, tracks + 1);
    close(b, mvhd);
    let mut id = 1;
    if let Some(v) = &config.video {
        trak(b, id, now, Kind::Video(v), true, 0);
        id += 1;
    }
    for (k, a) in config.audio.iter().enumerate() {
        let (enabled, group) = match played {
            Tracks::Default => (k == 0, 1),
            Tracks::AllEnabled => (true, 0),
        };
        trak(b, id, now, Kind::Audio(a), enabled, group);
        id += 1;
    }
    let mvex = open(b, b"mvex");
    let mehd = open_full(b, b"mehd", 1, 0);
    let mehd_duration = b.len();
    boxes::u64(b, 0);
    close(b, mehd);
    for track in 1..id {
        let trex = open_full(b, b"trex", 0, 0);
        boxes::u32(b, track);
        boxes::u32(b, 1);
        boxes::zeros(b, 12);
        close(b, trex);
    }
    close(b, mvex);
    // (after mvex: the offsets of the durations above do not move)
    let udta = open(b, b"udta");
    let too = open(b, b"\xa9too");
    boxes::u16(b, TOOL.len() as u16);
    // language "und", packed ISO-639-2/T
    boxes::u16(b, 0x55c4);
    b.extend_from_slice(TOOL.as_bytes());
    close(b, too);
    close(b, udta);
    close(b, moov);
    (mvhd_duration, mehd_duration)
}

enum Kind<'a> {
    Video(&'a VideoTrack),
    Audio(&'a AudioTrack),
}

/// A track; `enabled`: played (else only in the movie, for editing); `group`: its alternate group (0: none).
fn trak(b: &mut Vec<u8>, id: u32, now: u64, kind: Kind, enabled: bool, group: u16) {
    let trak = open(b, b"trak");
    // flags: in the movie (2), and enabled (1)
    let tkhd = open_full(b, b"tkhd", 1, if enabled { 0x3 } else { 0x2 });
    boxes::u64(b, now);
    boxes::u64(b, now);
    boxes::u32(b, id);
    boxes::u32(b, 0);
    boxes::u64(b, 0);
    boxes::zeros(b, 8);
    // layer, alternate group, volume
    boxes::u16(b, 0);
    boxes::u16(b, group);
    boxes::u16(b, if matches!(kind, Kind::Audio(_)) { 0x0100 } else { 0 });
    boxes::u16(b, 0);
    boxes::matrix(b);
    let (w, h) = match &kind {
        Kind::Video(v) => (v.width, v.height),
        Kind::Audio(_) => (0, 0),
    };
    boxes::u32(b, w << 16);
    boxes::u32(b, h << 16);
    close(b, tkhd);
    let mdia = open(b, b"mdia");
    let mdhd = open_full(b, b"mdhd", 1, 0);
    boxes::u64(b, now);
    boxes::u64(b, now);
    boxes::u32(b, if matches!(kind, Kind::Video(_)) { VIDEO_TIMESCALE } else { AUDIO_TIMESCALE });
    boxes::u64(b, 0);
    // language "und", packed ISO-639-2/T
    boxes::u16(b, 0x55c4);
    boxes::u16(b, 0);
    close(b, mdhd);
    let hdlr = open_full(b, b"hdlr", 0, 0);
    boxes::u32(b, 0);
    let name = match &kind {
        Kind::Video(_) => {
            b.extend_from_slice(b"vide");
            "Kalango Cast"
        }
        Kind::Audio(a) => {
            b.extend_from_slice(b"soun");
            a.name.as_str()
        }
    };
    boxes::zeros(b, 12);
    b.extend_from_slice(name.as_bytes());
    b.push(0);
    close(b, hdlr);
    let minf = open(b, b"minf");
    match kind {
        Kind::Video(_) => {
            let vmhd = open_full(b, b"vmhd", 0, 1);
            boxes::zeros(b, 8);
            close(b, vmhd);
        }
        Kind::Audio(_) => {
            let smhd = open_full(b, b"smhd", 0, 0);
            boxes::zeros(b, 4);
            close(b, smhd);
        }
    }
    let dinf = open(b, b"dinf");
    let dref = open_full(b, b"dref", 0, 0);
    boxes::u32(b, 1);
    let url = open_full(b, b"url ", 0, 1);
    close(b, url);
    close(b, dref);
    close(b, dinf);
    let stbl = open(b, b"stbl");
    let stsd = open_full(b, b"stsd", 0, 0);
    boxes::u32(b, 1);
    match kind {
        Kind::Video(v) => {
            let entry = open(b, if v.codec == VideoCodec::H264 { b"avc1" } else { b"hvc1" });
            boxes::zeros(b, 6);
            boxes::u16(b, 1);
            boxes::zeros(b, 16);
            boxes::u16(b, v.width as u16);
            boxes::u16(b, v.height as u16);
            boxes::u32(b, 0x0048_0000);
            boxes::u32(b, 0x0048_0000);
            boxes::u32(b, 0);
            boxes::u16(b, 1);
            let mut compressor = [0u8; 32];
            let label = b"Kalango Cast";
            compressor[0] = label.len() as u8;
            compressor[1..=label.len()].copy_from_slice(label);
            b.extend_from_slice(&compressor);
            boxes::u16(b, 0x0018);
            boxes::u16(b, 0xffff);
            let cfg = open(b, if v.codec == VideoCodec::H264 { b"avcC" } else { b"hvcC" });
            b.extend_from_slice(&v.config);
            close(b, cfg);
            close(b, entry);
        }
        Kind::Audio(a) => {
            let entry = open(b, b"Opus");
            boxes::zeros(b, 6);
            boxes::u16(b, 1);
            boxes::zeros(b, 8);
            boxes::u16(b, a.channels as u16);
            boxes::u16(b, 16);
            boxes::zeros(b, 4);
            boxes::u32(b, AUDIO_TIMESCALE << 16);
            // OpusSpecificBox ("Encapsulation of Opus in ISO Base Media File Format" 4.3.2)
            let dops = open(b, b"dOps");
            boxes::u8(b, 0);
            boxes::u8(b, a.channels);
            boxes::u16(b, a.pre_skip);
            boxes::u32(b, a.input_sample_rate);
            boxes::u16(b, 0);
            boxes::u8(b, 0);
            close(b, dops);
            close(b, entry);
        }
    }
    close(b, stsd);
    for kind in [b"stts", b"stsc", b"stco"] {
        let at = open_full(b, kind, 0, 0);
        boxes::u32(b, 0);
        close(b, at);
    }
    let stsz = open_full(b, b"stsz", 0, 0);
    boxes::u32(b, 0);
    boxes::u32(b, 0);
    close(b, stsz);
    close(b, stbl);
    close(b, minf);
    close(b, mdia);
    close(b, trak);
}
