//! Finishing a recording that was cut short (the engine, the session or the computer stopped mid way).
//!
//! The writer leaves every flushed fragment playable ([`crate`]), so nothing has to be re-encoded: the torn tail after
//! the last complete fragment (an unpublished `free` index and part of its media data) is moved aside, and the seek
//! index (`mfra`) and the durations that `finish` would have written are written. The bytes moved aside are kept in a
//! file next to the recording's folder, so the original is the finished file's media followed by them.

use std::ffi::CString;
use std::fs::File;
use std::io;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{DirBuilderExt, FileExt, MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use cast_core::clock::{ns_to_ticks, ticks_to_ns};

use crate::inspect::{inspect_open, Inspection};
use crate::writer::{mfra_box, AUDIO_TIMESCALE, MOVIE_TIMESCALE, VIDEO_TIMESCALE};
use crate::{AudioTrack, Config, VideoTrack};
use cast_core::VideoCodec;

/// What finishing an interrupted recording did.
#[derive(Clone, Debug, PartialEq)]
pub struct Recovered {
    /// Playable seconds (the longest track).
    pub duration_s: f64,
    /// Bytes of the torn tail moved aside (0 when the file ended on a fragment boundary).
    pub cut_bytes: u64,
    /// Where those bytes are kept, when there were any.
    pub kept: Option<PathBuf>,
    /// A recording with a video track in which no picture reached the disk: only its sound plays.
    pub sound_only: bool,
}

fn refuse(m: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, m.to_string())
}

/// Cheap first look: whether the file ends with the seek index's `mfro` box (a finished recording). Reads 16 bytes.
pub fn ends_finished(file: &File) -> bool {
    let Ok(len) = file.metadata().map(|m| m.len()) else { return false };
    let mut tail = [0u8; 16];
    len >= 16 && file.read_exact_at(&mut tail, len - 16).is_ok() && &tail[4..8] == b"mfro"
}

/// Opens `path` for repair: never through a link, and only a regular file of this user with a single name.
fn open_ours(path: &Path) -> io::Result<File> {
    let f = std::fs::OpenOptions::new().read(true).write(true).custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC).open(path)?;
    let meta = f.metadata()?;
    // SAFETY: geteuid has no preconditions.
    let me = unsafe { libc::geteuid() };
    if !meta.is_file() || meta.uid() != me || meta.nlink() != 1 {
        return Err(io::Error::new(io::ErrorKind::PermissionDenied, cast_core::tr("not a regular file of yours with a single name")));
    }
    Ok(f)
}

/// Whether `path` is an interrupted Kalango Cast recording that [`finish_interrupted`] would finish, and how many seconds
/// would play: the same gate, read-only ([`examine`]). One being recorded now, by any process (it holds the recording
/// lock), is not: it is unfinished because it goes on.
pub fn check(path: &Path) -> io::Result<Option<f64>> {
    Ok(match verdict(path)? {
        Verdict::Finishable(s) => Some(s),
        _ => None,
    })
}

/// What the recovery makes of a file.
#[derive(Clone, Debug, PartialEq)]
pub enum Verdict {
    /// An interrupted recording that [`finish_interrupted`] would finish: the seconds that would play.
    Finishable(f64),
    /// A recording of ours, never finished, that it would not: why (it is said, never skipped silently: round 27).
    Refused(String),
    /// Not one to finish: another program's file, a finished recording, or one being recorded now.
    NotOne,
}

/// [`check`], saying also why a recording of ours that did not finish would not be finished. Read-only.
pub fn verdict(path: &Path) -> io::Result<Verdict> {
    let f = File::open(path)?;
    if crate::being_recorded(&f) {
        return Ok(Verdict::NotOne);
    }
    match examine(&f) {
        Ok(plan) => Ok(Verdict::Finishable(plan.duration_s())),
        Err(e) if e.kind() == io::ErrorKind::InvalidData => {
            // ours and not finished: it is said with why; anything else is none of ours to speak of
            let i = inspect_open(&f, true)?;
            let finished = ends_finished(&f) || i.has_mfra || (i.video().is_none() && i.movie_duration_ms > 0);
            Ok(if i.is_ours() && !finished { Verdict::Refused(e.to_string()) } else { Verdict::NotOne })
        }
        Err(e) => Err(e),
    }
}

/// What finishing a recording will do, all of it known before a byte is written.
struct Plan {
    /// The whole unpublished fragments to publish (their `free` index renamed `moof`).
    pending: Vec<u64>,
    /// Where the playable part ends (after the last fragment kept); what follows is the torn tail.
    good: u64,
    len: u64,
    /// The fragments kept.
    fragments: usize,
    /// Each track's (timescale, where its media starts and ends), in the file's track order.
    ends: Vec<(u32, Option<(u64, u64)>)>,
    /// Each track's id, in the same order.
    tracks_ids: Vec<u32>,
    /// The video track's id and its fragments that start on a keyframe: (decode time, offset of the index).
    video: Option<u32>,
    keyframes: Vec<(u64, u64)>,
    /// Where the durations are that finishing writes.
    durations_at: [u64; 2],
}

impl Plan {
    /// Seconds that play, as players read them: where the latest track ends, from the recording's start (each track's
    /// end is already where it ends, its start included: round 33, a sound starting 19 ms in and outlasting the picture
    /// was counted twice from its start, 22.358 s said, 22.339 read; a track that starts late is read from 0 too).
    fn duration_s(&self) -> f64 {
        let s = |ticks: u64, ts: u32| ticks as f64 / f64::from(ts.max(1));
        self.ends.iter().filter_map(|(ts, e)| e.map(|(_, end)| s(end, *ts))).fold(0.0, f64::max)
    }

    fn duration_ns(&self) -> u64 {
        (self.duration_s() * 1e9).round() as u64
    }
}

/// The one gate of the recovery, for the app and for `kalango-cast recover` alike, read-only and complete: nothing is
/// written unless all of it holds. The file must be a recording of ours that did not finish (no seek index; a sound-only
/// one with no duration written), its header byte for byte the writer's ([`writer_header_len`]), its tracks the
/// writer's ([`real_tracks`]); what plays is what [`fragments`] keeps, every fragment checked as the writer makes it,
/// published or not, and at least one of them (a file where nothing plays is not finished to 0 s: it is set aside,
/// [`set_aside_if_nothing`]). Refusals are `InvalidData`.
fn examine(f: &File) -> io::Result<Plan> {
    let not_ours = || refuse(cast_core::tr("not an unfinished Kalango Cast recording"));
    if ends_finished(f) {
        return Err(refuse(cast_core::tr("the recording is already finished")));
    }
    let plan = fragments(f)?.ok_or_else(not_ours)?;
    if plan.fragments == 0 {
        return Err(refuse(cast_core::tr("nothing that plays was recorded in it")));
    }
    Ok(plan)
}

/// The recording's fragments as the writer made them, read-only: the header must be the writer's ([`writer_header_len`])
/// and the tracks its own, else None (no recording of ours to finish). Then, from right after the header, one fragment
/// after the other: published ones (`moof`) and, after them, whole unpublished ones (`free`) while every check holds
/// ([`fragment_at`]); anything else there (a box the writer never puts between fragments, a fragment that does not follow)
/// ends what plays, and from it on is the torn tail (kept). Only what the writer guarantees is checked, never how long
/// frames last: a recording of ours that plays is always recovered in full (still screens, late first frames, variable
/// rates, pauses: rounds 26 to 28).
fn fragments(f: &File) -> io::Result<Option<Plan>> {
    let len = f.metadata()?.len();
    let Some(header) = writer_header_len(f, true) else { return Ok(None) };
    let first = inspect_open(f, true)?;
    let (Some(mvhd_at), Some(mehd_at)) = (first.mvhd_duration_at, first.mehd_duration_at) else { return Ok(None) };
    // a sound-only file (an ISO track) is finished once its duration is written; a video one once its seek index is
    if !first.is_ours() || !real_tracks(&first) || (first.video().is_none() && first.movie_duration_ms > 0) {
        return Ok(None);
    }
    let tracks = &first.tracks;
    let mut kept: Vec<Fragment> = Vec::new();
    let (mut at, mut seq, mut boxes) = (header, 0u32, 0u64);
    let mut ends: Vec<Option<u64>> = vec![None; tracks.len()];
    let mut starts: Vec<Option<u64>> = vec![None; tracks.len()];
    // one sample at a time: at most the largest sample in memory, never the whole fragment's data
    let mut sample = Vec::new();
    while let Some((size, kind)) = box_at(f, at, len) {
        boxes += 1;
        let pending = &kind == b"free";
        // (published ones first: once one is unpublished, every later one is)
        let in_turn = pending || (&kind == b"moof" && kept.iter().all(|k| !k.pending));
        if boxes > crate::inspect::MAX_BOXES || !in_turn || kept.iter().filter(|k| k.pending).count() >= MAX_PENDING {
            break;
        }
        let Some(fragment) = fragment_at(f, at, size, len, tracks, &ends, &starts, seq, pending, &mut sample)? else { break };
        at = fragment.end;
        seq = fragment.seq;
        ends = fragment.ends.clone();
        starts = fragment.starts.clone();
        kept.push(fragment);
    }
    let good = kept.last().map_or(header, |k| k.end);
    let (ends, starts) = kept.last().map_or_else(|| (vec![None; tracks.len()], vec![None; tracks.len()]), |k| (k.ends.clone(), k.starts.clone()));
    let video = first.video().map(|v| v.id);
    Ok(Some(Plan {
        pending: kept.iter().filter(|k| k.pending).map(|k| k.at).collect(),
        good,
        len,
        fragments: kept.len(),
        ends: tracks.iter().zip(ends.into_iter().zip(starts)).map(|(t, (e, a))| (t.timescale, e.map(|e| (a.unwrap_or(0), e)))).collect(),
        tracks_ids: tracks.iter().map(|t| t.id).collect(),
        video,
        keyframes: kept.iter().filter_map(|k| k.keyframe.map(|t| (t, k.at))).collect(),
        durations_at: [mvhd_at, mehd_at],
    }))
}

/// A fragment kept.
struct Fragment {
    at: u64,
    /// Right after its media data.
    end: u64,
    seq: u32,
    pending: bool,
    /// Every track's media end after it.
    ends: Vec<Option<u64>>,
    /// Every track's first media start, after it.
    starts: Vec<Option<u64>>,
    /// Its video run's decode time, when that run starts on a keyframe.
    keyframe: Option<u64>,
}

/// The fragment whose index is at `at` (`size` bytes; `free` when `pending`), if it is one the writer made right after
/// the fragments before it (whose sequence number is `seq`, whose tracks end at `ends`), else None:
/// - its index is the writer's form ([`writer_fragment`]), not larger than [`MAX_INDEX`], with the next sequence number,
///   every track it names a track of the file, each once;
/// - the `mdat` right after it is whole in the file, not larger than [`MAX_FRAGMENT_DATA`], exactly the sizes listed;
/// - its times follow ([`in_time`]);
/// - unpublished, its data is real too: every video sample a whole access unit ([`whole_access_unit`]: holes of a sparse
///   file and random data fail), every sound sample a whole Opus packet that is not zeros, lasting what the index says
///   ([`opus_samples`]). (A published one's data was synced before it was published: its data is not read, a 2-hour
///   recording is not read whole.)
#[allow(clippy::too_many_arguments)]
fn fragment_at(
    f: &File,
    at: u64,
    size: u64,
    len: u64,
    tracks: &[crate::inspect::TrackInfo],
    ends: &[Option<u64>],
    starts: &[Option<u64>],
    seq: u32,
    pending: bool,
    sample: &mut Vec<u8>,
) -> io::Result<Option<Fragment>> {
    if size > MAX_INDEX {
        return Ok(None);
    }
    let Some((mdat_size, kind)) = box_at(f, at + size, len) else { return Ok(None) };
    if &kind != b"mdat" || mdat_size - 8 > MAX_FRAGMENT_DATA {
        return Ok(None);
    }
    let mut b = vec![0u8; size as usize];
    f.read_exact_at(&mut b, at)?;
    let Some((n, runs)) = writer_fragment(&b) else { return Ok(None) };
    let total: u64 = runs.iter().flat_map(|r| r.samples.iter()).map(|s| u64::from(s.1)).sum();
    let mut ids: Vec<u32> = runs.iter().map(|r| r.track).collect();
    ids.sort_unstable();
    ids.dedup();
    if n != seq.wrapping_add(1) || total + 8 != mdat_size || ids.len() != runs.len() {
        return Ok(None);
    }
    let Some((new_ends, new_starts)) = in_time(tracks, ends, starts, &runs) else { return Ok(None) };
    if pending {
        let mut pos = at + size + 8;
        for run in &runs {
            let Some(info) = tracks.iter().find(|t| t.id == run.track) else { return Ok(None) };
            for (duration, sz, flags) in &run.samples {
                sample.resize(*sz as usize, 0);
                f.read_exact_at(sample, pos)?;
                pos += u64::from(*sz);
                let ok = match info.handler.as_str() {
                    "vide" => matches!(*flags, SYNC | NON_SYNC) && whole_access_unit(sample, &info.codec, *flags == SYNC),
                    // (Opus in MP4 is timed at 48 kHz)
                    "soun" => *flags == SYNC && info.timescale == AUDIO_TIMESCALE && opus_samples(sample) == Some(*duration),
                    _ => false,
                };
                if !ok {
                    return Ok(None);
                }
            }
        }
    }
    let video = tracks.iter().find(|t| t.handler == "vide").map(|t| t.id);
    let keyframe = runs.iter().find(|r| Some(r.track) == video).filter(|r| r.samples.first().is_some_and(|s| s.2 == SYNC)).map(|r| r.start);
    Ok(Some(Fragment { at, end: at + size + mdat_size, seq: n, pending, ends: new_ends, starts: new_starts, keyframe }))
}

/// The tracks are the writer's: at most one video track and sound ones, each with an id no other track has and the
/// writer's timescale for its kind (a file where one is not is no recording of ours; a forged timescale of 1 would make
/// 6 s "100 hours").
fn real_tracks(i: &Inspection) -> bool {
    let mut ids: Vec<u32> = i.tracks.iter().map(|t| t.id).collect();
    ids.sort_unstable();
    ids.dedup();
    let kinds_ok = i.tracks.iter().all(|t| match t.handler.as_str() {
        "vide" => t.timescale == VIDEO_TIMESCALE,
        "soun" => t.timescale == AUDIO_TIMESCALE,
        _ => false,
    });
    !i.tracks.is_empty()
        && ids.len() == i.tracks.len()
        && i.tracks.iter().all(|t| t.id > 0)
        && kinds_ok
        && i.tracks.iter().filter(|t| t.handler == "vide").count() <= 1
}

/// Creates (or opens) the folder that keeps the moved-aside bytes: a real folder of this user, mode 0700.
fn keep_folder(dir: &Path) -> io::Result<File> {
    match std::fs::DirBuilder::new().mode(0o700).create(dir) {
        Ok(()) => {}
        Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {}
        Err(e) => return Err(e),
    }
    let c = CString::new(dir.as_os_str().as_bytes()).map_err(|_| refuse(cast_core::tr("NUL in the folder name")))?;
    // SAFETY: c is NUL-terminated; the fd returned (if any) is owned right away.
    let raw = unsafe { libc::open(c.as_ptr(), libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC) };
    if raw < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: raw is a fresh, valid fd that nothing else owns.
    let d = File::from(unsafe { OwnedFd::from_raw_fd(raw) });
    // SAFETY: geteuid has no preconditions.
    if d.metadata()?.uid() != unsafe { libc::geteuid() } {
        return Err(io::Error::new(io::ErrorKind::PermissionDenied, cast_core::tr("the recovery folder is not yours")));
    }
    Ok(d)
}

/// A new file in the keep folder (exclusive, mode 0600, never through a link); `name`, then `name.2`, `name.3`… (with
/// [`UNSYNCED`] after `name` when its time is not to be trusted: [`marked_now`]).
fn create_kept(dir: &File, dir_path: &Path, name: &str) -> io::Result<(File, PathBuf)> {
    let name = &format!("{name}{}", if marked_now(dir_path) { UNSYNCED } else { "" });
    for n in 1..100 {
        let candidate = if n == 1 { name.to_string() } else { format!("{name}.{n}") };
        let c = CString::new(candidate.as_bytes()).map_err(|_| refuse(cast_core::tr("NUL in the file name")))?;
        // SAFETY: dir is an open directory fd, c a NUL-terminated name; the fd returned is owned right away.
        let fd = unsafe {
            libc::openat(
                dir.as_raw_fd(),
                c.as_ptr(),
                libc::O_WRONLY | libc::O_CREAT | libc::O_EXCL | libc::O_NOFOLLOW | libc::O_CLOEXEC,
                0o600 as libc::c_uint,
            )
        };
        if fd >= 0 {
            // SAFETY: fd is a fresh, valid fd that nothing else owns.
            let file = File::from(unsafe { OwnedFd::from_raw_fd(fd) });
            kept_this_session(dir, &candidate);
            return Ok((file, dir_path.join(candidate)));
        }
        let e = io::Error::last_os_error();
        if e.kind() != io::ErrorKind::AlreadyExists {
            return Err(e);
        }
    }
    Err(refuse(cast_core::tr("too many kept tails with this name")))
}

/// Finishes the unfinished recording at `path`, keeping its torn tail (if any) in `keep_dir`. Refuses anything that is
/// not an unfinished Kalango Cast recording, checked on the open file, and a file still being recorded (by any process:
/// it holds the recording lock, [`crate::lock_recording`]).
pub fn finish_interrupted(path: &Path, keep_dir: &Path) -> io::Result<Recovered> {
    let f = open_ours(path)?;
    // a recording another process is writing holds the lock: never written to here; held from now on, so no recorder
    // takes the file over while it is finished
    crate::lock_recording(&f).map_err(|e| match e.kind() {
        io::ErrorKind::WouldBlock => io::Error::new(io::ErrorKind::WouldBlock, cast_core::tr("the recording is still being written")),
        _ => e,
    })?;
    // nothing is written before all of it is known (one gate, read-only)
    let plan = examine(&f)?;
    finish_steps(&f, path, keep_dir, &plan, usize::MAX)
}

/// [`finish_interrupted`] stopped after its first `steps` writes, as a crash there would leave it: for the tests that
/// show any such point leaves a file the recovery finishes the same (or, a sound track whose durations are written,
/// already finished).
#[doc(hidden)]
pub fn finish_interrupted_until(path: &Path, keep_dir: &Path, steps: usize) -> io::Result<Recovered> {
    let f = open_ours(path)?;
    crate::lock_recording(&f)?;
    let plan = examine(&f)?;
    finish_steps(&f, path, keep_dir, &plan, steps)
}

/// The writes, in an order where stopping after any of them leaves a recording that is still recovered: the unpublished
/// fragments published, the torn tail moved aside, the durations, and the seek index last (a video recording with its
/// seek index is finished: before it, it is still one to finish).
fn finish_steps(f: &File, path: &Path, keep_dir: &Path, plan: &Plan, steps: usize) -> io::Result<Recovered> {
    let cut = plan.len - plan.good;
    // where the torn tail goes, made before the recording is written to (no keep folder, too many kept tails: refused
    // with the recording untouched)
    let kept_file = if cut > 0 {
        let d = keep_folder(keep_dir)?;
        // the whole tail is kept (its data: holes stay holes), or nothing is written
        let data: u64 = data_runs(f, plan.good, plan.len).iter().map(|(a, b)| b - a).sum();
        let (free, block) = free_space(&d)?;
        let need = room_needed(data, plan.video.map_or(0, |v| mfra_box(v, &plan.keyframes).len() as u64), block);
        if free < need {
            return Err(io::Error::new(io::ErrorKind::StorageFull, no_room_text(need, free)));
        }
        let name = format!("{}.cauda", path.file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_default());
        Some(create_kept(&d, keep_dir, &name)?)
    } else {
        None
    };
    let sound_only = plan.video.is_some_and(|v| plan.ends.iter().zip(&plan.tracks_ids).any(|((_, e), id)| *id == v && e.is_none()));
    let done = Recovered { duration_s: plan.duration_s(), cut_bytes: cut, kept: kept_file.as_ref().map(|k| k.1.clone()), sound_only };
    // 1. fragments whole and real in the file but not yet published (the process stopped between their data and their
    // index) are published (the file is locked: it reads as the gate read it)
    for at in &plan.pending {
        f.write_all_at(b"moof", at + 4)?;
    }
    f.sync_data()?;
    if steps <= 1 {
        return Ok(done);
    }
    // 2. the torn tail, moved aside
    if let Some((out, _)) = &kept_file {
        copy_tail(f, plan.good, plan.len, out)?;
        out.sync_all()?;
        f.set_len(plan.good)?;
        f.sync_all()?;
    }
    if steps <= 2 {
        return Ok(done);
    }
    // 3. the durations
    let movie = ns_to_ticks(plan.duration_ns(), MOVIE_TIMESCALE);
    for at in plan.durations_at {
        f.write_all_at(&movie.to_be_bytes(), at)?;
    }
    f.sync_data()?;
    if steps <= 3 {
        return Ok(done);
    }
    // 4. the seek index of the video fragments, last (a sound-only file, an ISO track, has none, finished or not)
    if let Some(video) = plan.video {
        f.write_all_at(&mfra_box(video, &plan.keyframes), plan.good)?;
    }
    f.sync_all()?;
    Ok(done)
}

/// A box header at `at`: its size and type (the 64-bit size form is not one the writer uses).
pub(crate) fn box_at(f: &File, at: u64, len: u64) -> Option<(u64, [u8; 4])> {
    if at + 8 > len {
        return None;
    }
    let mut h = [0u8; 8];
    f.read_exact_at(&mut h, at).ok()?;
    let size = u64::from(u32::from_be_bytes([h[0], h[1], h[2], h[3]]));
    (size >= 8 && at + size <= len).then_some((size, [h[4], h[5], h[6], h[7]]))
}

fn be32(b: &[u8], at: usize) -> Option<u32> {
    b.get(at..at + 4).map(|x| u32::from_be_bytes([x[0], x[1], x[2], x[3]]))
}

/// The children of a box's payload `b` (from `from`): (type, start, end) of each.
fn children(b: &[u8], from: usize) -> Option<Vec<([u8; 4], usize, usize)>> {
    let mut out = Vec::new();
    let mut at = from;
    while at < b.len() {
        let size = be32(b, at)? as usize;
        if size < 8 || at + size > b.len() {
            return None;
        }
        out.push(([b[at + 4], b[at + 5], b[at + 6], b[at + 7]], at + 8, at + size));
        at += size;
    }
    Some(out)
}

/// A track's run in a fragment index as the writer makes it.
pub(crate) struct Run {
    pub(crate) track: u32,
    /// Decode time of its first sample (`tfdt`), in the track's timescale.
    pub(crate) start: u64,
    /// Each sample's (duration, size, flags).
    pub(crate) samples: Vec<(u32, u32, u32)>,
}

/// A fragment index read back: its sequence number and its runs.
pub(crate) type FragmentSamples = (u32, Vec<Run>);

/// The runs of a fragment index `b` (the whole box) as the writer makes it, None when it is not that: `mfhd` then
/// `traf`s of `tfhd` (default-base-is-moof), `tfdt` (version 1) and one `trun` with a data offset and duration, size and
/// flags per sample, its sample count exactly what its bytes hold, and each data offset exactly where that track's data
/// starts in the `mdat` right after it (the tracks' data one after the other, as the writer puts it).
pub(crate) fn writer_fragment(b: &[u8]) -> Option<FragmentSamples> {
    let kids = children(b, 8)?;
    // exactly the writer's boxes, each once and in its order: `mfhd`, then the `traf`s; in each `traf` a `tfhd`, a `tfdt`
    // and a `trun`, nothing else (a repeated or reordered box would be checked here as one and read by a player as
    // another)
    let ([(mfhd_kind, mfhd_start, mfhd_end)], trafs) = kids.split_at_checked(1)? else { return None };
    let mfhd = &b[*mfhd_start..*mfhd_end];
    if mfhd_kind != b"mfhd" || mfhd.len() != 8 || be32(mfhd, 0)? != 0 {
        return None;
    }
    let seq = be32(mfhd, 4)?;
    let mut runs = Vec::new();
    // where the next track's data starts, from the index's first byte
    let mut offset = b.len().checked_add(8)?;
    for (t, start, end) in trafs {
        if t != b"traf" {
            return None;
        }
        let parts = children(&b[..*end], *start)?;
        let [(hk, hs, he), (dk, ds, de), (rk, rs, re)] = parts.as_slice() else { return None };
        if (hk, dk, rk) != (b"tfhd", b"tfdt", b"trun") {
            return None;
        }
        let (tfhd, tfdt, trun) = (&b[*hs..*he], &b[*ds..*de], &b[*rs..*re]);
        if tfhd.len() != 8 || be32(tfhd, 0)? != 0x02_0000 || tfdt.len() != 12 || be32(tfdt, 0)? != 1 << 24 {
            return None;
        }
        if be32(trun, 0)? != 0x0001 | 0x0100 | 0x0200 | 0x0400 {
            return None;
        }
        let n = be32(trun, 4)? as usize;
        if n.checked_mul(12)?.checked_add(12)? != trun.len() || be32(trun, 8)? as usize != offset {
            return None;
        }
        let samples: Vec<(u32, u32, u32)> =
            trun[12..].chunks_exact(12).map(|x| Some((be32(x, 0)?, be32(x, 4)?, be32(x, 8)?))).collect::<Option<_>>()?;
        offset = offset.checked_add(samples.iter().map(|x| x.1 as usize).sum())?;
        runs.push(Run { track: be32(tfhd, 4)?, start: u64::from_be_bytes(tfdt[4..12].try_into().ok()?), samples });
    }
    Some((seq, runs)).filter(|(_, r)| !r.is_empty())
}

/// How long one Opus packet plays, in 48 kHz samples, when it is one by its structure (RFC 6716 3.1 and 3.2: the TOC
/// byte, the frame count, the frame lengths fitting the packet); None when it is not. A packet of zeros (a hole of a
/// sparse file, a page the disk never wrote) is not one: it is read as nothing at all.
fn opus_samples(p: &[u8]) -> Option<u32> {
    let (&toc, rest) = p.split_first()?;
    if p.iter().all(|b| *b == 0) {
        return None;
    }
    let config = toc >> 3;
    // the frame length of each configuration, in 48 kHz samples (SILK, hybrid, CELT)
    let frame = match config {
        0..=11 => [480, 960, 1920, 2880][usize::from(config % 4)],
        12..=15 => [480, 960][usize::from(config % 2)],
        _ => [120, 240, 480, 960][usize::from(config % 4)],
    };
    let frames = match toc & 3 {
        0 => (rest.len() <= 1275).then_some(1)?,
        1 => (rest.len() % 2 == 0 && rest.len() / 2 <= 1275).then_some(2)?,
        2 => {
            let (&b0, after) = rest.split_first()?;
            let (first, after) = if b0 < 252 { (usize::from(b0), after) } else { (usize::from(*after.first()?) * 4 + usize::from(b0), &after[1..]) };
            (first <= after.len() && first <= 1275 && after.len() - first <= 1275).then_some(2)?
        }
        _ => {
            let (&count, mut after) = rest.split_first()?;
            let m = u32::from(count & 0x3f);
            if m == 0 || m * frame > 5760 {
                return None;
            }
            if count & 0x40 != 0 {
                // padding: its length in bytes of 255 (each meaning 254 and more) and a last one
                let mut padding = 0usize;
                loop {
                    let (&b, next) = after.split_first()?;
                    after = next;
                    padding += if b == 255 { 254 } else { usize::from(b) };
                    if b != 255 {
                        break;
                    }
                }
                after = after.get(..after.len().checked_sub(padding)?)?;
            }
            if count & 0x80 == 0 {
                (after.len() % m as usize == 0 && after.len() / m as usize <= 1275).then_some(m)?
            } else {
                // variable: m - 1 frame lengths, then the frames, the last one taking the rest
                let mut total = 0usize;
                for _ in 1..m {
                    let (&b0, next) = after.split_first()?;
                    let (len, next) =
                        if b0 < 252 { (usize::from(b0), next) } else { (usize::from(*next.first()?) * 4 + usize::from(b0), &next[1..]) };
                    after = next;
                    total += len;
                }
                (total <= after.len() && after.len() - total <= 1275).then_some(m)?
            }
        }
    };
    Some(frames * frame)
}

/// The largest fragment index looked at (the writer's are a few kB), and the largest media data of one fragment (the
/// writer flushes before 48 MB): anything larger is no fragment of ours and is never read whole.
pub(crate) const MAX_INDEX: u64 = 1 << 20;
// every fragment index the writer can make is read: at most MAX_FRAGMENT_SAMPLES samples of 12 bytes, and a few hundred
// bytes a track
const _: () = assert!(crate::writer::MAX_FRAGMENT_SAMPLES as u64 * 12 + 64 * 1024 < MAX_INDEX);
pub(crate) const MAX_FRAGMENT_DATA: u64 = 64 << 20;
/// At most this many unpublished fragments are looked at (the writer leaves one at most; a few are tolerated).
const MAX_PENDING: usize = 4;

/// The writer's sample flags.
const SYNC: u32 = 0x0200_0000;
const NON_SYNC: u32 = 0x0101_0000;

/// Whether `sample` is a whole video access unit as the writer stores it for `codec`: NAL units each with a 4-byte
/// length, the lengths covering the sample exactly, every NAL header valid (forbidden bit clear, a type the encoder
/// makes, HEVC layer 0), and a sync sample holds an IDR/IRAP picture.
fn whole_access_unit(sample: &[u8], codec: &str, sync: bool) -> bool {
    let hevc = matches!(codec, "hvc1" | "hev1");
    let mut at = 0usize;
    let (mut nals, mut irap) = (0, false);
    while at < sample.len() {
        let Some(len) = sample.get(at..at + 4).map(|b| u32::from_be_bytes([b[0], b[1], b[2], b[3]]) as usize) else { return false };
        let Some(nal) = sample.get(at + 4..at + 4 + len).filter(|n| !n.is_empty()) else { return false };
        if nal[0] & 0x80 != 0 {
            return false;
        }
        if hevc {
            let t = (nal[0] >> 1) & 0x3f;
            let layer = ((nal[0] & 1) << 5) | (nal.get(1).copied().unwrap_or(0) >> 3);
            let tid = nal.get(1).map_or(0, |b| b & 7);
            if t > 40 || layer != 0 || tid == 0 {
                return false;
            }
            irap |= (16..=21).contains(&t);
        } else {
            let t = nal[0] & 0x1f;
            if t == 0 || t > 20 {
                return false;
            }
            irap |= t == 5;
        }
        nals += 1;
        at += 4 + len;
    }
    nals > 0 && at == sample.len() && (!sync || irap)
}

/// The longest a recording's media can last for players to read it as it says (2^62 ns: 146 years).
const MAX_MEDIA_NS: u64 = 1 << 62;
/// With several tracks, each starts this close to the recording's start (the writer's silence before late sound is in
/// 20 ms packets: the first starts within one of 0).
const FIRST_MEDIA_NS: u64 = 20_000_000;

/// The lengths an Opus packet can last, at 48 kHz (2.5 to 120 ms: RFC 6716).
const OPUS_PACKET: std::ops::RangeInclusive<u32> = 120..=5760;

/// Whether a fragment's `runs` follow the recording, whose `tracks` end at `ends` (None: nothing yet), by what the
/// writer guarantees, and the ends after it: every run names a track of the file and has samples, each at least one
/// byte and lasting at least a tick (the writer gives a repeated timestamp one tick, and never writes an empty sample);
/// sound goes on exactly where it ended (the writer puts its packets one after the other: no gap, no time going back);
/// video never goes back, and may go on later (the writer leaves a still screen's frame early when sound waits, and the
/// next frame starts at its own time, whether or not sound still comes: round 29); sound packets last what an Opus
/// packet can. How long frames last is not checked: a still screen holds one for as long as it is still (round 28).
#[allow(clippy::type_complexity)]
fn in_time(
    tracks: &[crate::inspect::TrackInfo],
    ends: &[Option<u64>],
    starts: &[Option<u64>],
    runs: &[Run],
) -> Option<(Vec<Option<u64>>, Vec<Option<u64>>)> {
    let mut new = ends.to_vec();
    let mut starts = starts.to_vec();
    for run in runs {
        let k = tracks.iter().position(|t| t.id == run.track)?;
        if run.samples.is_empty() || run.samples.iter().any(|s| s.0 == 0 || s.1 == 0) {
            return None;
        }
        let end = run.samples.iter().try_fold(run.start, |at, s| at.checked_add(u64::from(s.0)))?;
        // a time players can hold (in microseconds, in 64 bits: ffmpeg read a forged 10^14 s as 4 s, round 29)
        if ticks_to_ns(end, tracks[k].timescale) > MAX_MEDIA_NS {
            return None;
        }
        if new[k].is_none() {
            starts[k] = Some(run.start);
        }
        let continues = match (new[k], tracks[k].handler.as_str()) {
            (None, _) => true,
            (Some(e), "vide") => run.start >= e,
            (Some(e), _) => run.start == e,
        };
        let packets_ok = tracks[k].handler != "soun" || run.samples.iter().all(|s| OPUS_PACKET.contains(&s.0));
        if !continues || !packets_ok {
            return None;
        }
        new[k] = Some(end);
    }
    // once two tracks have media, each starts at the recording's start (the writer shows the first picture from 0 and
    // puts silence before late sound, from 0 exactly since round 33; before, sound started up to 20 ms in): players
    // read a track that starts later as that much longer (a forged 47721 s start was read as 95445 s, round 29). A
    // track alone with media (the others empty) may start anywhere: players read it right.
    let firsts: Vec<u64> = tracks.iter().zip(&starts).filter_map(|(t, s)| s.map(|s| ticks_to_ns(s, t.timescale))).collect();
    if firsts.len() > 1 && firsts.iter().any(|s| *s >= FIRST_MEDIA_NS) {
        return None;
    }
    Some((new, starts))
}

/// The data (not the holes of a sparse file) of `f` between `from` and `to`, as runs (start, end).
fn data_runs(f: &File, from: u64, to: u64) -> Vec<(u64, u64)> {
    let mut runs = Vec::new();
    let mut pos = from;
    while pos < to {
        // SAFETY: lseek on a descriptor we own; SEEK_DATA/SEEK_HOLE only move its offset (reads here are positional)
        let data = unsafe { libc::lseek(f.as_raw_fd(), pos as libc::off_t, libc::SEEK_DATA) };
        if data < 0 || data as u64 >= to {
            // ENXIO: no data after `pos` (the rest is a hole)
            break;
        }
        let data = data as u64;
        // SAFETY: as above
        let hole = unsafe { libc::lseek(f.as_raw_fd(), data as libc::off_t, libc::SEEK_HOLE) };
        let end = if hole < 0 { to } else { (hole as u64).min(to) };
        runs.push((data, end));
        pos = end;
    }
    runs
}

/// Copies `f`'s bytes from `from` to `to` into `out` (at the same offsets from `from`), all of its data and its holes
/// left holes (a sparse file's 4 GB of nothing is not 4 GB written: round 24); `out` has the tail's length. Nothing of a
/// recording is ever cut without being kept whole (round 27: a 73 MB tail kept only 64 MB).
fn copy_tail(f: &File, from: u64, to: u64, out: &File) -> io::Result<()> {
    let mut buf = vec![0u8; 4 << 20];
    for (start, end) in data_runs(f, from, to) {
        let mut at = start;
        while at < end {
            let n = ((end - at) as usize).min(buf.len());
            f.read_exact_at(&mut buf[..n], at)?;
            out.write_all_at(&buf[..n], at - from)?;
            at += n as u64;
        }
    }
    out.set_len(to - from)
}

/// What finishing needs free on the disk: the kept tail's data and the seek index written at the file's end, each in
/// whole blocks of the filesystem, and a little room left over ([`SPARE_BYTES`]) so the disk is never filled to its last
/// byte. Only that: 64 MB more was asked before, so a disk a little short refused a tail of a few kB with "no room", and
/// the person, who freed some space, could not tell why it still failed (F6).
fn room_needed(tail: u64, index: u64, block: u64) -> u64 {
    let blocks = |n: u64| n.div_ceil(block.max(1)).saturating_mul(block.max(1));
    blocks(tail).saturating_add(blocks(index)).saturating_add(SPARE_BYTES.load(std::sync::atomic::Ordering::Relaxed))
}

/// "No room", with how much it needs, how much is free and how much more to free (F6).
fn no_room_text(need: u64, free: u64) -> String {
    cast_core::trf(
        "no room on the disk to keep the torn end: it needs {need} and {free} are free; free {missing} more and try again",
        &[("need", size_text(need)), ("free", size_text(free)), ("missing", size_text(need.saturating_sub(free).max(1)))],
    )
}

/// A size as people read it (kB from 1 000 bytes, MB from 1 000 000, GB from 10⁹), rounded up: what is "missing" is never
/// said smaller than it is.
fn size_text(bytes: u64) -> String {
    let up = |unit: u64| bytes.div_ceil(unit / 10) as f64 / 10.0;
    match bytes {
        0..1_000 => format!("{bytes} B"),
        1_000..1_000_000 => format!("{:.1} kB", up(1_000)),
        1_000_000..1_000_000_000 => format!("{:.1} MB", up(1_000_000)),
        _ => format!("{:.1} GB", up(1_000_000_000)),
    }
}

/// Bytes the filesystem holding `dir` has free for this user, and its block size.
fn free_space(dir: &File) -> io::Result<(u64, u64)> {
    let mut st = std::mem::MaybeUninit::<libc::statvfs>::uninit();
    // SAFETY: fstatvfs fills `st` from an open descriptor we own
    if unsafe { libc::fstatvfs(dir.as_raw_fd(), st.as_mut_ptr()) } != 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: fstatvfs succeeded: `st` is filled
    let st = unsafe { st.assume_init() };
    Ok((st.f_bavail.saturating_mul(st.f_frsize), st.f_frsize.max(1)))
}

/// Room left on the disk after keeping a tail, so the copy never fills it to its last byte (and the filesystem has room
/// for the kept file's own records).
static SPARE_BYTES: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1 << 20);

/// Sets the room to leave on the disk: for the tests that show a tail the disk cannot hold is never cut.
#[doc(hidden)]
pub fn leave_spare_bytes(bytes: u64) {
    SPARE_BYTES.store(bytes, std::sync::atomic::Ordering::Relaxed);
}

/// The largest file that can be only a header (the writer's is a few kB).
const MAX_HEADER: u64 = 64 << 10;

/// The child boxes of `b`, which must tile it exactly: (type, body).
fn kids(b: &[u8]) -> Option<Vec<([u8; 4], &[u8])>> {
    Some(children(b, 0)?.into_iter().map(|(k, s, e)| (k, &b[s..e])).collect())
}

fn kid<'a>(b: &'a [u8], kind: &[u8; 4]) -> Option<&'a [u8]> {
    kids(b)?.into_iter().find(|(k, _)| k == kind).map(|(_, x)| x)
}

fn be16(b: &[u8], at: usize) -> Option<u16> {
    b.get(at..at + 2).map(|x| u16::from_be_bytes([x[0], x[1]]))
}

/// The writer's configuration and creation time as a file's `ftyp` + `moov` (and nothing else) would say them, read
/// back from them; None when they are not that shape.
pub(crate) fn header_config(file: &[u8]) -> Option<(Config, u64)> {
    let top = kids(file)?;
    let [(ftyp, _), (moov_kind, moov)] = top.as_slice() else { return None };
    if ftyp != b"ftyp" || moov_kind != b"moov" {
        return None;
    }
    let mvhd = kid(moov, b"mvhd")?;
    let now = u64::from_be_bytes(mvhd.get(4..12)?.try_into().ok()?);
    let mut config = Config { video: None, audio: Vec::new(), fragment_ns: 0, sync: false };
    for (kind, trak) in kids(moov)? {
        if &kind != b"trak" {
            continue;
        }
        let mdia = kid(trak, b"mdia")?;
        let hdlr = kid(mdia, b"hdlr")?;
        let stsd = kid(kid(kid(mdia, b"minf")?, b"stbl")?, b"stsd")?;
        let entries = kids(stsd.get(8..)?)?;
        let [(entry_kind, entry)] = entries.as_slice() else { return None };
        match hdlr.get(8..12)? {
            b"vide" => {
                let codec = match entry_kind {
                    b"avc1" => VideoCodec::H264,
                    b"hvc1" => VideoCodec::Hevc,
                    _ => return None,
                };
                let inner = kids(entry.get(78..)?)?;
                let [(_, params)] = inner.as_slice() else { return None };
                if config.video.is_some() || !config.audio.is_empty() {
                    return None;
                }
                let (width, height) = (u32::from(be16(entry, 24)?), u32::from(be16(entry, 26)?));
                config.video = Some(VideoTrack { codec, width, height, config: params.to_vec() });
            }
            b"soun" => {
                let inner = kids(entry.get(28..)?)?;
                let [(_, dops)] = inner.as_slice() else { return None };
                let name = String::from_utf8(hdlr.get(24..)?.strip_suffix(&[0])?.to_vec()).ok()?;
                config.audio.push(AudioTrack { channels: *dops.get(1)?, pre_skip: be16(dops, 2)?, input_sample_rate: be32(dops, 4)?, name });
            }
            _ => return None,
        }
    }
    Some((config, now))
}

/// Whether the open file is provably only the header the writer puts in a new recording before anything is recorded (a
/// crash before its first piece, an ISO sound track whose sound never came): no larger than [`MAX_HEADER`], and every
/// byte of it is what the writer makes from the configuration it states ([`header_config`]). A file with anything else
/// in it, a size field that claims more, one forged word, is not.
pub fn header_only(f: &File) -> bool {
    f.metadata().is_ok_and(|m| writer_header_len(f, false) == Some(m.len()))
}

/// The length of the file's `ftyp` + `moov` when they are byte for byte what the writer puts in a new recording, made
/// from the configuration they state ([`header_config`]), its durations 0 (not finished) or, with `durations`, any (a
/// finished file whose seek index was cut off); None when they are not (another program's, an older writer's, a forged
/// word, a `moov` whose size claims what follows it).
pub(crate) fn writer_header_len(f: &File, durations: bool) -> Option<u64> {
    let len = f.metadata().ok()?.len();
    let mut h = [0u8; 8];
    f.read_exact_at(&mut h, 0).ok()?;
    let ftyp = u64::from(u32::from_be_bytes([h[0], h[1], h[2], h[3]]));
    f.read_exact_at(&mut h, ftyp).ok()?;
    let total = ftyp.checked_add(u64::from(u32::from_be_bytes([h[0], h[1], h[2], h[3]])))?;
    if total > len.min(MAX_HEADER) {
        return None;
    }
    let mut b = vec![0u8; total as usize];
    f.read_exact_at(&mut b, 0).ok()?;
    let (config, now) = header_config(&b)?;
    // (a recording the writer made before its first sound track was the one played: every track enabled)
    let ours = [crate::writer::Tracks::Default, crate::writer::Tracks::AllEnabled].into_iter().any(|tracks| {
        let (head, at) = crate::writer::empty_header(&config, now, tracks);
        let mut b = b.clone();
        if durations && head.len() == b.len() {
            for a in at {
                b[a..a + 8].fill(0);
            }
        }
        head == b
    });
    ours.then_some(total)
}

/// Whether the open file is a recording of ours, never finished (its header the writer's with its durations still 0, no
/// seek index at its end), whose first fragment is torn: after the header, only part of an index and its data (a crash
/// in its first 2 s). Finishing it would make a "recovered" file of 0 s (round 26). A file with a whole fragment after
/// its header, even one that does not play, is not: it is refused and left as it is, never moved.
pub fn nothing_plays(f: &File) -> io::Result<bool> {
    let len = f.metadata()?.len();
    let Some(header) = writer_header_len(f, false) else { return Ok(false) };
    if ends_finished(f) || header >= len {
        return Ok(false);
    }
    let whole = box_at(f, header, len)
        .is_some_and(|(size, kind)| matches!(&kind, b"moof" | b"free") && box_at(f, header + size, len).is_some_and(|(_, k)| &k == b"mdat"));
    Ok(!whole)
}

/// Sets aside `path` when nothing was recorded in it: it is only a recording's header ([`header_only`]), or a recording
/// of ours never finished in which nothing plays ([`nothing_plays`]: a crash in its first 2 s, its first fragment torn),
/// or, with `zero_length`, an empty `.mp4` (killed before its header). Never deleted: moved into `keep_dir` as `NAME.vazio` (never
/// over another file), checked on the open file while it is locked (never one being recorded: refused), only a regular
/// file of this user with a single name, and only that file (one put at that name meanwhile goes back). Returns where it
/// went, or None when something was recorded in it.
pub fn set_aside_if_nothing(path: &Path, keep_dir: &Path, zero_length: bool) -> io::Result<Option<PathBuf>> {
    set_aside(path, keep_dir, zero_length, &mut || {})
}

/// [`set_aside_if_nothing`] with `meanwhile` run after the file was found to hold nothing and before it is moved: for
/// the tests that put another file at its name then (it must never be the one moved).
#[doc(hidden)]
pub fn set_aside_meanwhile(path: &Path, keep_dir: &Path, meanwhile: &mut dyn FnMut()) -> io::Result<Option<PathBuf>> {
    set_aside(path, keep_dir, true, meanwhile)
}

fn set_aside(path: &Path, keep_dir: &Path, zero_length: bool, meanwhile: &mut dyn FnMut()) -> io::Result<Option<PathBuf>> {
    let f = open_ours(path)?;
    crate::lock_recording(&f)?;
    let mine = f.metadata()?;
    // (an empty file only by a recording's name: `recover notas.txt` never moves a note, round 24)
    let mp4 = path.extension().and_then(|e| e.to_str()).is_some_and(|e| e.eq_ignore_ascii_case("mp4"));
    if !(header_only(&f) || nothing_plays(&f)? || (zero_length && mp4 && mine.len() == 0)) {
        return Ok(None);
    }
    meanwhile();
    let there = std::fs::symlink_metadata(path)?;
    if !there.is_file() || there.dev() != mine.dev() || there.ino() != mine.ino() {
        return Ok(None);
    }
    let d = keep_folder(keep_dir)?;
    let name = format!(
        "{}.vazio{}",
        path.file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_default(),
        if marked_now(keep_dir) { UNSYNCED } else { "" }
    );
    let old = CString::new(path.as_os_str().as_bytes()).map_err(|_| refuse(cast_core::tr("NUL in the file name")))?;
    for n in 1..100 {
        let candidate = if n == 1 { name.clone() } else { format!("{name}.{n}") };
        let new = CString::new(candidate.as_bytes()).map_err(|_| refuse(cast_core::tr("NUL in the file name")))?;
        // SAFETY: both names are NUL-terminated, `d` an open directory fd; nothing is replaced (RENAME_NOREPLACE)
        if unsafe { libc::renameat2(libc::AT_FDCWD, old.as_ptr(), d.as_raw_fd(), new.as_ptr(), libc::RENAME_NOREPLACE) } == 0 {
            let moved = keep_dir.join(&candidate);
            if std::fs::symlink_metadata(&moved).is_ok_and(|m| m.dev() == mine.dev() && m.ino() == mine.ino()) {
                // (its time, when it was set aside: what the folder's list shows)
                let _ = f.set_modified(std::time::SystemTime::now());
                kept_this_session(&d, &candidate);
                return Ok(Some(moved));
            }
            // another file was put at that name meanwhile: it goes back where it was
            // SAFETY: as above
            unsafe { libc::renameat2(d.as_raw_fd(), new.as_ptr(), libc::AT_FDCWD, old.as_ptr(), libc::RENAME_NOREPLACE) };
            return Err(refuse(cast_core::tr("the file changed while it was set aside")));
        }
        let e = io::Error::last_os_error();
        if e.kind() != io::ErrorKind::AlreadyExists {
            return Err(e);
        }
    }
    Err(refuse(cast_core::tr("too many kept tails with this name")))
}

/// Removes kept tails and files set aside more than `max_age` ago (by when they were put there, never by the
/// recording's own time) from `keep_dir` (only regular files named `*.cauda*` or
/// `*.vazio*` of this user).
pub fn clean_kept(keep_dir: &Path, max_age: std::time::Duration) -> usize {
    let now = wall_now();
    // only as [`aging`] decides, the one decision the page says too (round 34: the page said "7 days from when the clock
    // is set" while this followed another rule)
    if aging(keep_dir, now) != KeptFor::Week {
        return 0;
    }
    clean_kept_at(keep_dir, max_age, now)
}

/// How what is in `keep_dir` is aged now: the one decision [`clean_kept`] acts on, [`kept_for`] says and the marks
/// follow ([`marked_now`]). An age is told by the folder's clock (a file's change time) and counted by ours: on a disk
/// without change times (vfat, exFAT, one whose type cannot be told) never ([`KeptFor::ByHand`]); with our clock not
/// synchronized, or the folder's not agreeing with ours (a network share whose server is a week behind would make
/// every kept file a week old at once; round 33: with only the process's clock moved 8 days ahead, a file unmarked in a
/// scan was removed in the same scan), not now: what goes there meanwhile is marked, and ages from when both are right
/// ([`KeptFor::OnceTheClockIsSet`]).
fn aging(keep_dir: &Path, now: std::time::SystemTime) -> KeptFor {
    if ages_untrusted(fs_type(keep_dir)) {
        KeptFor::ByHand
    } else if !clock_synced() || !clocks_agree(keep_dir, now) {
        KeptFor::OnceTheClockIsSet
    } else {
        KeptFor::Week
    }
}

/// Whether what goes into `keep_dir` now is marked [`UNSYNCED`] (its time is not to be trusted): with our clock not
/// synchronized, or the folder's not agreeing with ours ([`aging`]'s reasons, also on a disk without change times).
fn marked_now(keep_dir: &Path) -> bool {
    !clock_synced() || !clocks_agree(keep_dir, wall_now())
}

thread_local! {
    /// For the tests: what this thread's wall clock is moved by, in seconds (only the process's view, as the critic's
    /// LD_PRELOAD moved it: the files' times stay the filesystem's).
    static WALL_MOVED: std::cell::Cell<i64> = const { std::cell::Cell::new(0) };
}

/// Runs `f` with this thread's wall clock moved by `secs` (the tests: a process clock that is not the folder's).
#[doc(hidden)]
pub fn with_wall_clock_moved<R>(secs: i64, f: impl FnOnce() -> R) -> R {
    let before = WALL_MOVED.with(|c| c.replace(secs));
    let r = f();
    WALL_MOVED.with(|c| c.set(before));
    r
}

fn wall_now() -> std::time::SystemTime {
    let now = std::time::SystemTime::now();
    let moved = WALL_MOVED.with(|c| c.get());
    let by = std::time::Duration::from_secs(moved.unsigned_abs());
    if moved >= 0 {
        now + by
    } else {
        now - by
    }
}

/// How far the folder's clock and ours may differ for ages to be told there.
const CLOCKS_AGREE_WITHIN: std::time::Duration = std::time::Duration::from_secs(3600);

/// The folder's clock: the change time its filesystem gives a change made now (a network share's is its server's
/// clock), by setting the folder's own times to now. None when it cannot be told (not a folder of ours, read-only…).
fn folder_clock(dir: &Path) -> Option<std::time::SystemTime> {
    let c = CString::new(dir.as_os_str().as_bytes()).ok()?;
    // SAFETY: c is NUL-terminated; the fd returned (if any) is owned right away.
    let raw = unsafe { libc::open(c.as_ptr(), libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC) };
    if raw < 0 {
        return None;
    }
    // SAFETY: raw is a fresh, valid fd that nothing else owns.
    let d = File::from(unsafe { OwnedFd::from_raw_fd(raw) });
    // SAFETY: geteuid has no preconditions.
    if d.metadata().ok()?.uid() != unsafe { libc::geteuid() } {
        return None;
    }
    // SAFETY: futimens on a descriptor we own; NULL sets both times to now (the filesystem's now)
    if unsafe { libc::futimens(d.as_raw_fd(), std::ptr::null()) } != 0 {
        return None;
    }
    let m = d.metadata().ok()?;
    Some(std::time::UNIX_EPOCH + std::time::Duration::new(u64::try_from(m.ctime()).ok()?, m.ctime_nsec().clamp(0, 999_999_999) as u32))
}

/// Whether the folder's clock and ours (`now`) agree, within [`CLOCKS_AGREE_WITHIN`].
fn clocks_agree(dir: &Path, now: std::time::SystemTime) -> bool {
    folder_clock(dir).is_some_and(|t| {
        let apart = t.duration_since(now).or_else(|_| now.duration_since(t)).unwrap_or(std::time::Duration::MAX);
        apart <= CLOCKS_AGREE_WITHIN
    })
}

/// What this process put in a keep folder (the folder's device and inode, the file's name: never reused while the
/// folder is there, unlike a file's inode once another is deleted): never removed by it, whatever its times say.
static KEPT_THIS_SESSION: Mutex<Vec<(u64, u64, String)>> = Mutex::new(Vec::new());

fn kept_this_session(dir: &File, name: &str) {
    if let (Ok(d), Ok(mut k)) = (dir.metadata(), KEPT_THIS_SESSION.lock()) {
        k.push((d.dev(), d.ino(), name.to_string()));
    }
}

/// After a kept file's name when it was put there with the clock not synchronized (a machine without a real-time clock
/// restores a saved time at boot, before the network time): its inode time is not when it was put there. At the first
/// scan with a synchronized clock it loses the mark (a rename, which makes that its time: its age starts again).
pub const UNSYNCED: &str = ".sem-hora";

thread_local! {
    /// For the tests: whether the clock counts as synchronized on this thread (None: ask the system).
    static CLOCK_SYNCED: std::cell::Cell<Option<bool>> = const { std::cell::Cell::new(None) };
}

/// Runs `f` with the clock counted as synchronized or not on this thread (the tests: a clock wrong at boot).
#[doc(hidden)]
pub fn with_clock_synced<R>(synced: bool, f: impl FnOnce() -> R) -> R {
    let before = CLOCK_SYNCED.with(|c| c.replace(Some(synced)));
    let r = f();
    CLOCK_SYNCED.with(|c| c.set(before));
    r
}

/// Whether the system clock is synchronized (adjtimex, only read: needs no privilege).
fn clock_synced() -> bool {
    if let Some(s) = CLOCK_SYNCED.with(|c| c.get()) {
        return s;
    }
    // SAFETY: a zeroed timex is valid; modes 0 only reads the kernel's clock state into it.
    let mut t: libc::timex = unsafe { std::mem::zeroed() };
    // SAFETY: `t` is a valid, writable timex.
    let state = unsafe { libc::adjtimex(&mut t) };
    state >= 0 && state != libc::TIME_ERROR && t.status & libc::STA_UNSYNC == 0
}

/// The type of the filesystem `dir` is on (statfs), if it can be told.
fn fs_type(dir: &Path) -> Option<i64> {
    let c = CString::new(dir.as_os_str().as_bytes()).ok()?;
    let mut st = std::mem::MaybeUninit::<libc::statfs>::uninit();
    // SAFETY: statfs fills `st` for a NUL-terminated path
    if unsafe { libc::statfs(c.as_ptr(), st.as_mut_ptr()) } != 0 {
        return None;
    }
    // SAFETY: statfs succeeded
    Some(unsafe { st.assume_init() }.f_type)
}

/// vfat's filesystem type (statfs).
pub const MSDOS_TYPE: i64 = 0x4d44;
/// exFAT's.
pub const EXFAT_TYPE: i64 = 0x2011_bab0;

/// Whether the ages of what is on a filesystem of type `kind` cannot be trusted: vfat's and exFAT's inode time is the
/// creation time, no change time; an unknown type is not trusted either.
fn ages_untrusted(kind: Option<i64>) -> bool {
    kind.is_none_or(|k| k == MSDOS_TYPE || k == EXFAT_TYPE)
}

/// How long what goes to a keep folder stays there.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum KeptFor {
    /// Its age is told: removed after the week.
    Week,
    /// Our clock is not synchronized now, or the folder's does not agree with ours: nothing goes by age until both are
    /// right, and then a week from then (what goes there meanwhile is marked).
    OnceTheClockIsSet,
    /// On this disk (vfat, exFAT, one whose type cannot be told) no age is told: it stays until removed by hand.
    ByHand,
}

/// How long what goes to `keep_dir` stays there: [`aging`], what [`clean_kept`] does with it.
pub fn kept_for(keep_dir: &Path) -> KeptFor {
    aging(keep_dir, wall_now())
}

/// [`kept_for`] with the filesystem's type and the clock's state given (the tests).
#[doc(hidden)]
pub fn kept_for_with(fs: Option<i64>, synced: bool) -> KeptFor {
    if ages_untrusted(fs) {
        KeptFor::ByHand
    } else if !synced {
        KeptFor::OnceTheClockIsSet
    } else {
        KeptFor::Week
    }
}

/// [`clean_kept`] as if it were `now`: for the tests that inject times (a clock wrong at boot, a time in the future).
/// Nothing is removed whose age cannot be trusted: on a filesystem without a real change time, with a time after now,
/// put there by this process, put there while the clock was not synchronized, or with the clock not synchronized now.
#[doc(hidden)]
pub fn clean_kept_at(keep_dir: &Path, max_age: std::time::Duration, now: std::time::SystemTime) -> usize {
    clean_kept_with(keep_dir, max_age, now, fs_type(keep_dir), clock_synced())
}

/// [`clean_kept_at`] with the filesystem's type and the clock's state given (the tests).
#[doc(hidden)]
pub fn clean_kept_with(keep_dir: &Path, max_age: std::time::Duration, now: std::time::SystemTime, fs: Option<i64>, synced: bool) -> usize {
    // (a clock not synchronized now: no age can be told)
    if ages_untrusted(fs) || !synced {
        return 0;
    }
    // only a real folder of this user: a link there would make this delete in the folder it points to
    // SAFETY: geteuid has no preconditions.
    let me = unsafe { libc::geteuid() };
    let Ok(folder) = std::fs::symlink_metadata(keep_dir) else { return 0 };
    if !folder.is_dir() || folder.uid() != me {
        return 0;
    }
    let Ok(entries) = std::fs::read_dir(keep_dir) else { return 0 };
    let mine = KEPT_THIS_SESSION.lock().map(|k| k.clone()).unwrap_or_default();
    let mut removed = 0;
    for e in entries.flatten() {
        let name = e.file_name().to_string_lossy().to_string();
        let Ok(meta) = std::fs::symlink_metadata(e.path()) else { continue };
        if !((name.contains(".cauda") || name.contains(".vazio")) && meta.is_file() && meta.uid() == me) {
            continue;
        }
        if name.contains(UNSYNCED) {
            // put there with the clock wrong: from now on its time is right (the rename sets it)
            unmark(keep_dir, &name);
            continue;
        }
        // aged by when it was put there (moving it there changes its inode's time; its own time is the recording's, which
        // may be weeks old: round 29, a file set aside was deleted at the next scan)
        let put = std::time::UNIX_EPOCH + std::time::Duration::new(meta.ctime().max(0) as u64, meta.ctime_nsec().clamp(0, 999_999_999) as u32);
        // (a time after now: a clock that was wrong; its age is not known, it stays)
        let old = now.duration_since(put).is_ok_and(|age| age > max_age)
            && !mine.iter().any(|(dev, ino, n)| *dev == folder.dev() && *ino == folder.ino() && *n == name);
        if old && std::fs::remove_file(e.path()).is_ok() {
            removed += 1;
        }
    }
    removed
}

/// Takes the [`UNSYNCED`] mark off a kept file's name (never replacing another file: `.2`, `.3`… if taken).
fn unmark(keep_dir: &Path, name: &str) {
    let Ok(d) = keep_folder(keep_dir) else { return };
    let base = name.replacen(UNSYNCED, "", 1);
    let Ok(old) = CString::new(name.as_bytes()) else { return };
    for n in 1..100 {
        let candidate = if n == 1 { base.clone() } else { format!("{base}.{n}") };
        let Ok(new) = CString::new(candidate.as_bytes()) else { return };
        // SAFETY: both names are NUL-terminated, `d` an open directory fd; nothing is replaced (RENAME_NOREPLACE)
        if unsafe { libc::renameat2(d.as_raw_fd(), old.as_ptr(), d.as_raw_fd(), new.as_ptr(), libc::RENAME_NOREPLACE) } == 0 {
            return;
        }
        if io::Error::last_os_error().kind() != io::ErrorKind::AlreadyExists {
            return;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The room asked for is the tail and the index in whole blocks and 1 MiB, no more; "no room" says how much it needs,
    /// how much is free and how much is missing (F6: 64 MB more was asked, and only "no room" said).
    #[test]
    fn the_room_asked_is_what_finishing_writes_and_its_lack_is_said() {
        assert_eq!(room_needed(3_000, 200, 4096), 4096 + 4096 + (1 << 20));
        assert_eq!(room_needed(0, 0, 4096), 1 << 20);
        assert_eq!(room_needed(8192, 0, 0), 8192 + (1 << 20), "a block size of 0 is taken as 1");
        // a tail of a few kB fits on a disk with 1.9 MB free (the F6 tmpfs) and on one with 4.9 MB
        assert!(room_needed(6_000, 300, 4096) < 1_998_848);
        assert_eq!(size_text(999), "999 B");
        assert_eq!(size_text(1_000), "1.0 kB");
        assert_eq!(size_text(1_000_001), "1.1 MB", "rounded up");
        assert_eq!(size_text(68_000_000_000), "68.0 GB");
        let t = no_room_text(1_056_768, 1_000_000);
        assert!(t.contains("1.1 MB") && t.contains("1.0 MB") && t.contains("56.8 kB"), "{t}");
    }

    /// The length is where the latest track ends: a track's end already counts where it starts (round 33: a sound
    /// starting 19.083 ms in and ending at 22.339083 s, the picture at 21.526 s, was said and written 22.358 s). The
    /// writer starts every track at 0 since then; a recording from before, whose sound starts some ms in, says where
    /// its content ends.
    #[test]
    fn the_length_is_where_the_latest_track_ends() {
        let plan = |ends: Vec<(u32, Option<(u64, u64)>)>| Plan {
            pending: Vec::new(),
            good: 0,
            len: 0,
            fragments: 1,
            tracks_ids: (1..=ends.len() as u32).collect(),
            ends,
            video: Some(1),
            keyframes: Vec::new(),
            durations_at: [0, 0],
        };
        let late = plan(vec![(90_000, Some((0, 1_937_371))), (48_000, Some((916, 1_072_276))), (48_000, Some((122, 1_070_522)))]);
        assert!((late.duration_s() - 22.339_083).abs() < 1e-6, "{}", late.duration_s());
        let picture_last = plan(vec![(90_000, Some((0, 1_939_198))), (48_000, Some((584, 1_027_784))), (48_000, None)]);
        assert!((picture_last.duration_s() - 21.546_644).abs() < 1e-6, "{}", picture_last.duration_s());
        // one sound alone, starting 3 s in: 6.8 s, as players read it
        let alone = plan(vec![(90_000, None), (48_000, Some((144_000, 326_400)))]);
        assert!((alone.duration_s() - 6.8).abs() < 1e-9, "{}", alone.duration_s());
        assert_eq!(plan(vec![(90_000, None)]).duration_s(), 0.0);
    }
}
