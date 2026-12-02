//! Finishing a recording that was cut short (the engine, the session or the computer stopped mid way).
//!
//! The writer leaves every flushed fragment playable ([`crate`]), so nothing has to be re-encoded: the torn tail after
//! the last complete fragment (an unpublished `free` index and part of its media data) is moved aside, and the seek
//! index (`mfra`) and the durations that `finish` would have written are written. The bytes moved aside are kept in a
//! file next to the recording's folder, so the original is the finished file's media followed by them.

use std::ffi::CString;
use std::fs::File;
use std::io::{self, Write};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{DirBuilderExt, FileExt, MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};

use cast_core::clock::{ns_to_ticks, ticks_to_ns};

use crate::inspect::{inspect_open, Inspection};
use crate::writer::{mfra_box, MOVIE_TIMESCALE};

/// What finishing an interrupted recording did.
#[derive(Clone, Debug, PartialEq)]
pub struct Recovered {
    /// Playable seconds (the longest track).
    pub duration_s: f64,
    /// Bytes of the torn tail moved aside (0 when the file ended on a fragment boundary).
    pub cut_bytes: u64,
    /// Where those bytes are kept, when there were any.
    pub kept: Option<PathBuf>,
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

/// Whether `path` is an interrupted Kalango Cast recording (headers only; the media data is not read). One being
/// recorded now, by any process (it holds the recording lock), is not: it is unfinished because it goes on.
pub fn check(path: &Path) -> io::Result<Option<Inspection>> {
    let f = File::open(path)?;
    if ends_finished(&f) || crate::being_recorded(&f) {
        return Ok(None);
    }
    let i = inspect_open(&f, true)?;
    Ok(i.is_unfinished().then_some(i))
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

/// A new file in the keep folder (exclusive, mode 0600, never through a link); `name`, then `name.2`, `name.3`…
fn create_kept(dir: &File, dir_path: &Path, name: &str) -> io::Result<(File, PathBuf)> {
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
            return Ok((File::from(unsafe { OwnedFd::from_raw_fd(fd) }), dir_path.join(candidate)));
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
    if ends_finished(&f) {
        return Err(refuse(cast_core::tr("the recording is already finished")));
    }
    // fragments whole in the file but not yet published (the process stopped between its data and its index) count
    let video = inspect_open(&f, true)?.video().map(|v| v.id);
    publish_whole_pending(&f, video)?;
    let i = inspect_open(&f, true)?;
    if !i.is_unfinished() {
        return Err(refuse(cast_core::tr("not an unfinished Kalango Cast recording")));
    }
    let len = f.metadata()?.len();
    let good = len - i.tail_bytes;
    let mut kept = None;
    if i.tail_bytes > 0 {
        let d = keep_folder(keep_dir)?;
        let name = format!("{}.cauda", path.file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_default());
        let (mut out, at) = create_kept(&d, keep_dir, &name)?;
        let mut buf = vec![0u8; 4 << 20];
        let mut pos = good;
        while pos < len {
            let n = ((len - pos) as usize).min(buf.len());
            f.read_exact_at(&mut buf[..n], pos)?;
            out.write_all(&buf[..n])?;
            pos += n as u64;
        }
        out.sync_all()?;
        kept = Some(at);
        f.set_len(good)?;
    }
    // the seek index of the video fragments (a sound-only file, an ISO track, has none, finished or not)
    if let Some(video) = i.video() {
        f.write_all_at(&mfra_box(video.id, &i.keyframes), good)?;
    }
    let duration_ns = i.tracks.iter().map(|t| ticks_to_ns(t.end_ticks, t.timescale)).max().unwrap_or(0);
    let movie = ns_to_ticks(duration_ns, MOVIE_TIMESCALE);
    for at in [i.mvhd_duration_at, i.mehd_duration_at].into_iter().flatten() {
        f.write_all_at(&movie.to_be_bytes(), at)?;
    }
    f.sync_all()?;
    Ok(Recovered { duration_s: i.duration_s(), cut_bytes: i.tail_bytes, kept })
}

/// A box header at `at`: its size and type (the 64-bit size form is not one the writer uses).
fn box_at(f: &File, at: u64, len: u64) -> Option<(u64, [u8; 4])> {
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

/// The sample sizes of a fragment index as the writer makes it (`mfhd` then `traf`s of `tfhd`, `tfdt` and one `trun`
/// with duration, size and flags per sample), each with its track; with its sequence number. None when it is not one.
/// A fragment index read back: its sequence number, and per track its id and its samples' sizes.
type FragmentSizes = (u32, Vec<(u32, Vec<u32>)>);

fn writer_fragment(b: &[u8]) -> Option<FragmentSizes> {
    let kids = children(b, 8)?;
    let (mut seq, mut trafs) = (None, Vec::new());
    for (t, start, end) in kids {
        match &t {
            b"mfhd" => seq = be32(&b[..end], start + 4),
            b"traf" => {
                let (mut track, mut sizes) = (None, None);
                for (k, s, e) in children(&b[..end], start)? {
                    match &k {
                        b"tfhd" => track = be32(&b[..e], s + 4),
                        b"trun" => {
                            let flags = be32(&b[..e], s)? & 0x00ff_ffff;
                            if flags != 0x0001 | 0x0100 | 0x0200 | 0x0400 {
                                return None;
                            }
                            let n = be32(&b[..e], s + 4)? as usize;
                            let first = s + 12;
                            if first + n * 12 != e {
                                return None;
                            }
                            sizes = Some((0..n).map(|k| be32(&b[..e], first + k * 12 + 4)).collect::<Option<Vec<u32>>>()?);
                        }
                        _ => {}
                    }
                }
                trafs.push((track?, sizes?));
            }
            _ => return None,
        }
    }
    Some((seq?, trafs)).filter(|(_, t)| !t.is_empty())
}

/// Publishes the fragments whose data reached the file whole but whose index did not get published: the writer puts
/// a fragment's index out as `free`, then its data, syncs, and only then renames it `moof`; a process stopped and
/// killed in between (a frozen service) left a whole fragment unpublished, and a recovery that cut it as a "torn tail"
/// lost real seconds (round 23: 4 s down to 0). A `free` right after the published fragments is published here only
/// when it is such an index (the writer's form, the next sequence number) whose `mdat` follows at once and is whole in
/// the file with exactly the sizes it lists, and whose video samples each start with a NAL length that fits (data
/// that is really there, not zeros). Returns how many were published. The rest stays the tail.
fn publish_whole_pending(f: &File, video: Option<u32>) -> io::Result<u32> {
    let len = f.metadata()?.len();
    let (mut at, mut seq, mut published) = (0u64, 0u32, 0u32);
    // past the header boxes and the published fragments, to the first one that is not
    while let Some((size, t)) = box_at(f, at, len) {
        match &t {
            b"moof" => {
                let mut b = vec![0u8; size as usize];
                f.read_exact_at(&mut b, at)?;
                match writer_fragment(&b) {
                    Some((n, _)) => seq = n,
                    None => return Ok(published),
                }
            }
            b"free" => {
                let Some((mdat_size, kind)) = box_at(f, at + size, len) else { return Ok(published) };
                if &kind != b"mdat" {
                    return Ok(published);
                }
                if size > 1 << 20 {
                    return Ok(published);
                }
                let mut b = vec![0u8; size as usize];
                f.read_exact_at(&mut b, at)?;
                let Some((n, trafs)) = writer_fragment(&b) else { return Ok(published) };
                let total: u64 = trafs.iter().flat_map(|(_, s)| s.iter()).map(|x| u64::from(*x)).sum();
                if n != seq + 1 || total + 8 != mdat_size {
                    return Ok(published);
                }
                // the video samples (laid out after the tracks before them) each start with a NAL length that fits
                let mut data_at = at + size + 8;
                for (track, sizes) in &trafs {
                    for sz in sizes {
                        if Some(*track) == video {
                            let mut l = [0u8; 4];
                            f.read_exact_at(&mut l, data_at)?;
                            let nal = u64::from(u32::from_be_bytes(l));
                            if *sz < 5 || nal == 0 || nal + 4 > u64::from(*sz) {
                                return Ok(published);
                            }
                        }
                        data_at += u64::from(*sz);
                    }
                }
                f.write_all_at(b"moof", at + 4)?;
                f.sync_data()?;
                seq = n;
                published += 1;
                at += size + mdat_size;
                continue;
            }
            _ => {}
        }
        at += size;
    }
    Ok(published)
}

/// Whether `i` is a recording of ours in which nothing was recorded and that was never finished: only its header (a
/// crash before its first fragment, an ISO sound track whose sound never came). Nothing to recover: a leftover.
pub fn is_empty_leftover(i: &Inspection) -> bool {
    i.is_ours() && !i.has_mfra && i.movie_duration_ms == 0 && i.fragments == 0 && i.tail_bytes == 0 && i.tracks.iter().all(|t| t.samples == 0)
}

/// Removes `path` when it is an empty leftover of ours ([`is_empty_leftover`]), checked on the open file while it is
/// locked (never one being recorded: refused) and only by that name, still that file (a single name, this user's).
/// Returns whether it was removed.
pub fn remove_empty_leftover(path: &Path) -> io::Result<bool> {
    let f = open_ours(path)?;
    crate::lock_recording(&f)?;
    if !is_empty_leftover(&inspect_open(&f, true)?) {
        return Ok(false);
    }
    let (Ok(mine), Ok(there)) = (f.metadata(), std::fs::symlink_metadata(path)) else { return Ok(false) };
    if !there.is_file() || there.dev() != mine.dev() || there.ino() != mine.ino() {
        return Ok(false);
    }
    std::fs::remove_file(path)?;
    Ok(true)
}

/// Removes `path` when it is an empty file (0 bytes: a recording killed before its header) of this user with a single
/// name that nobody is writing (unlocked), by that name, still that file. Only when asked for that file (`kalango-cast
/// recover`): an empty `.mp4` may be anybody's. Returns whether it was removed.
pub fn remove_zero_length(path: &Path) -> io::Result<bool> {
    let f = open_ours(path)?;
    crate::lock_recording(&f)?;
    let (Ok(mine), Ok(there)) = (f.metadata(), std::fs::symlink_metadata(path)) else { return Ok(false) };
    if mine.len() != 0 || !there.is_file() || there.dev() != mine.dev() || there.ino() != mine.ino() {
        return Ok(false);
    }
    std::fs::remove_file(path)?;
    Ok(true)
}

/// Removes kept tails older than `max_age` from `keep_dir` (only regular files named `*.cauda*` of this user).
pub fn clean_kept(keep_dir: &Path, max_age: std::time::Duration) -> usize {
    // only a real folder of this user: a link there would make this delete in the folder it points to
    // SAFETY: geteuid has no preconditions.
    let ours = std::fs::symlink_metadata(keep_dir).is_ok_and(|m| m.is_dir() && m.uid() == unsafe { libc::geteuid() });
    if !ours {
        return 0;
    }
    let Ok(entries) = std::fs::read_dir(keep_dir) else { return 0 };
    // SAFETY: geteuid has no preconditions.
    let me = unsafe { libc::geteuid() };
    let now = std::time::SystemTime::now();
    let mut removed = 0;
    for e in entries.flatten() {
        let name = e.file_name().to_string_lossy().to_string();
        let Ok(meta) = std::fs::symlink_metadata(e.path()) else { continue };
        let old = meta.modified().ok().and_then(|m| now.duration_since(m).ok()).is_some_and(|age| age > max_age);
        if name.contains(".cauda") && meta.is_file() && meta.uid() == me && old && std::fs::remove_file(e.path()).is_ok() {
            removed += 1;
        }
    }
    removed
}
