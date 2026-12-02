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

use cast_core::clock::{ns_to_ticks, ticks_to_ns};

use crate::inspect::{inspect_open, inspect_open_published, Inspection};
use crate::writer::{mfra_box, MOVIE_TIMESCALE};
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

/// Whether `path` is an interrupted Kalango Cast recording that [`finish_interrupted`] would finish: the same gate,
/// read-only ([`examine`]). One being recorded now, by any process (it holds the recording lock), is not: it is
/// unfinished because it goes on.
pub fn check(path: &Path) -> io::Result<Option<Inspection>> {
    let f = File::open(path)?;
    if crate::being_recorded(&f) {
        return Ok(None);
    }
    match examine(&f) {
        Ok(plan) => Ok(Some(plan.after)),
        Err(e) if e.kind() == io::ErrorKind::InvalidData => Ok(None),
        Err(e) => Err(e),
    }
}

/// What finishing a recording will do, all of it known before a byte is written.
struct Plan {
    /// The whole unpublished fragments to publish (their `free` index renamed `moof`).
    pending: Vec<u64>,
    /// The file as it reads once they are published: what is kept, what is cut, the durations to write.
    after: Inspection,
    len: u64,
}

/// The one gate of the recovery, for the app and for `kalango-cast recover` alike, read-only and complete: nothing is
/// written unless all of it holds. The file must be a recording of ours that did not finish (no seek index) with its
/// durations where the writer puts them; every track a real one (a timescale, an id of its own); the unpublished fragments that are whole ([`whole_pending`]) are
/// published only in what is read here ([`inspect_open_published`]); and the result must be an unfinished recording of
/// ours with its playable part ending on a fragment. Refusals are `InvalidData`.
fn examine(f: &File) -> io::Result<Plan> {
    let not_ours = || refuse(cast_core::tr("not an unfinished Kalango Cast recording"));
    if ends_finished(f) {
        return Err(refuse(cast_core::tr("the recording is already finished")));
    }
    let len = f.metadata()?.len();
    let first = inspect_open(f, true)?;
    // (and its durations where the writer puts them: a finished file says so by them)
    if !first.is_ours() || first.has_mfra || !real_tracks(&first) || first.mvhd_duration_at.is_none() || first.mehd_duration_at.is_none() {
        return Err(not_ours());
    }
    let pending = whole_pending(f, &first)?;
    let after = if pending.is_empty() { first } else { inspect_open_published(f, &pending)? };
    if !after.is_unfinished() || after.has_mfra || !real_tracks(&after) || after.tail_bytes > len {
        return Err(not_ours());
    }
    Ok(Plan { pending, after, len })
}

/// Every track has a timescale and an id no other track has (a file where one does not is no recording of ours).
fn real_tracks(i: &Inspection) -> bool {
    let mut ids: Vec<u32> = i.tracks.iter().map(|t| t.id).collect();
    ids.sort_unstable();
    ids.dedup();
    !i.tracks.is_empty() && ids.len() == i.tracks.len() && i.tracks.iter().all(|t| t.timescale > 0 && t.id > 0)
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
    // nothing is written before all of it is known (one gate, read-only)
    let Plan { pending, after: i, len } = examine(&f)?;
    // where the torn tail goes, made before the recording is written to (no keep folder, too many kept tails: refused
    // with the recording untouched)
    let kept_file = if i.tail_bytes > 0 {
        let d = keep_folder(keep_dir)?;
        let name = format!("{}.cauda", path.file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_default());
        Some(create_kept(&d, keep_dir, &name)?)
    } else {
        None
    };
    // fragments whole and real in the file but not yet published (the process stopped between its data and its index)
    // are published; the file must then read as the gate said (it is locked: anything else is put back and refused)
    for at in &pending {
        f.write_all_at(b"moof", at + 4)?;
    }
    if !pending.is_empty() {
        let now = inspect_open(&f, true)?;
        if now.fragments != i.fragments || now.tail_bytes != i.tail_bytes || f.metadata()?.len() != len {
            for at in &pending {
                f.write_all_at(b"free", at + 4)?;
            }
            f.sync_data()?;
            return Err(refuse(cast_core::tr("the recording changed while it was being finished")));
        }
        f.sync_data()?;
    }
    let good = len - i.tail_bytes;
    let mut kept = None;
    if let Some((out, at)) = kept_file {
        copy_tail(&f, good, len, &out)?;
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
/// A fragment index read back: its sequence number, and per track its id and its samples' (size, flags).
type FragmentSamples = (u32, Vec<(u32, Vec<(u32, u32)>)>);

/// The samples of a fragment index as the writer makes it (`mfhd` then `traf`s of `tfhd`, `tfdt` and one `trun` with
/// duration, size and flags per sample), each with its track; with its sequence number. None when it is not one.
fn writer_fragment(b: &[u8]) -> Option<FragmentSamples> {
    let kids = children(b, 8)?;
    let (mut seq, mut trafs) = (None, Vec::new());
    for (t, start, end) in kids {
        match &t {
            b"mfhd" => seq = be32(&b[..end], start + 4),
            b"traf" => {
                let (mut track, mut samples) = (None, None);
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
                            samples = Some(
                                (0..n)
                                    .map(|k| Some((be32(&b[..e], first + k * 12 + 4)?, be32(&b[..e], first + k * 12 + 8)?)))
                                    .collect::<Option<Vec<(u32, u32)>>>()?,
                            );
                        }
                        b"tfdt" => {}
                        _ => return None,
                    }
                }
                trafs.push((track?, samples?));
            }
            _ => return None,
        }
    }
    Some((seq?, trafs)).filter(|(_, t)| !t.is_empty())
}

/// The largest fragment index looked at (the writer's are a few kB), and the largest media data of one fragment (the
/// writer flushes before 48 MB): anything larger is no fragment of ours and is never read whole.
const MAX_INDEX: u64 = 1 << 20;
const MAX_FRAGMENT_DATA: u64 = 64 << 20;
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

/// The unpublished fragments of a recording of ours that are whole and real, by the offset of their index: the writer
/// puts a fragment's index out as `free`, then its data, syncs, and only then renames it `moof`; a process stopped and
/// killed in between leaves a whole fragment that would be cut as a "torn tail" (round 23: 4 s lost). Read-only: nothing
/// is written here. A `free` right after the published fragments counts only when every check holds:
/// - its index is the writer's form, not larger than [`MAX_INDEX`], with the next sequence number;
/// - every track it names is a track of the file, each once, with the writer's sample flags;
/// - the `mdat` right after it is whole in the file, not larger than [`MAX_FRAGMENT_DATA`], and exactly the sizes listed;
/// - every video sample is a whole access unit ([`whole_access_unit`]: holes of a sparse file and random data fail) and
///   every sound sample is at least one byte.
///
/// The first one that does not stops the look: it and what follows stay the tail.
fn whole_pending(f: &File, i: &Inspection) -> io::Result<Vec<u64>> {
    let len = f.metadata()?.len();
    let (mut at, mut seq, mut found) = (0u64, 0u32, Vec::new());
    while let Some((size, t)) = box_at(f, at, len) {
        match &t {
            b"moof" if found.is_empty() => {
                if size > MAX_INDEX {
                    return Ok(found);
                }
                let mut b = vec![0u8; size as usize];
                f.read_exact_at(&mut b, at)?;
                match writer_fragment(&b) {
                    Some((n, _)) => seq = n,
                    None => return Ok(found),
                }
            }
            b"free" => {
                if size > MAX_INDEX || found.len() >= MAX_PENDING {
                    return Ok(found);
                }
                let Some((mdat_size, kind)) = box_at(f, at + size, len) else { return Ok(found) };
                if &kind != b"mdat" || mdat_size - 8 > MAX_FRAGMENT_DATA {
                    return Ok(found);
                }
                let mut b = vec![0u8; size as usize];
                f.read_exact_at(&mut b, at)?;
                let Some((n, trafs)) = writer_fragment(&b) else { return Ok(found) };
                let total: u64 = trafs.iter().flat_map(|(_, s)| s.iter()).map(|(sz, _)| u64::from(*sz)).sum();
                let mut ids: Vec<u32> = trafs.iter().map(|(t, _)| *t).collect();
                ids.sort_unstable();
                ids.dedup();
                if n != seq + 1 || total + 8 != mdat_size || ids.len() != trafs.len() {
                    return Ok(found);
                }
                let mut data = vec![0u8; total as usize];
                f.read_exact_at(&mut data, at + size + 8)?;
                let mut pos = 0usize;
                for (track, samples) in &trafs {
                    let Some(info) = i.tracks.iter().find(|t| t.id == *track) else { return Ok(found) };
                    for (sz, flags) in samples {
                        let sample = &data[pos..pos + *sz as usize];
                        pos += *sz as usize;
                        let ok = match info.handler.as_str() {
                            "vide" => matches!(*flags, SYNC | NON_SYNC) && whole_access_unit(sample, &info.codec, *flags == SYNC),
                            "soun" => *flags == SYNC && !sample.is_empty(),
                            _ => false,
                        };
                        if !ok {
                            return Ok(found);
                        }
                    }
                }
                found.push(at);
                seq = n;
                at += size + mdat_size;
                continue;
            }
            b"moof" => return Ok(found),
            _ => {}
        }
        at += size;
    }
    Ok(found)
}

/// The most of a torn tail kept, in bytes actually stored (a real tail is one fragment at most: the writer flushes before
/// 48 MB).
const MAX_KEPT: u64 = 64 << 20;

/// Copies `f`'s bytes from `from` to `to` into `out` (at the same offsets from `from`), its holes left holes (a sparse
/// file's 4 GB of nothing is not 4 GB written: round 24) and at most [`MAX_KEPT`] bytes of data; `out` has the tail's
/// length (holes after what was kept).
fn copy_tail(f: &File, from: u64, to: u64, out: &File) -> io::Result<()> {
    let mut buf = vec![0u8; 4 << 20];
    let (mut pos, mut kept) = (from, 0u64);
    while pos < to && kept < MAX_KEPT {
        // SAFETY: lseek on a descriptor we own; SEEK_DATA/SEEK_HOLE only move its offset (reads here are positional)
        let data = unsafe { libc::lseek(f.as_raw_fd(), pos as libc::off_t, libc::SEEK_DATA) };
        if data < 0 {
            // ENXIO: no data after `pos` (the rest is a hole)
            break;
        }
        let data = data as u64;
        // SAFETY: as above
        let hole = unsafe { libc::lseek(f.as_raw_fd(), data as libc::off_t, libc::SEEK_HOLE) };
        let end = if hole < 0 { to } else { (hole as u64).min(to) };
        let mut at = data;
        while at < end && kept < MAX_KEPT {
            let n = ((end - at) as usize).min(buf.len()).min((MAX_KEPT - kept) as usize);
            f.read_exact_at(&mut buf[..n], at)?;
            out.write_all_at(&buf[..n], at - from)?;
            at += n as u64;
            kept += n as u64;
        }
        pos = end;
    }
    out.set_len(to - from)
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
fn header_config(file: &[u8]) -> Option<(Config, u64)> {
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
    let Ok(len) = f.metadata().map(|m| m.len()) else { return false };
    if !(16..=MAX_HEADER).contains(&len) {
        return false;
    }
    let mut b = vec![0u8; len as usize];
    if f.read_exact_at(&mut b, 0).is_err() {
        return false;
    }
    header_config(&b).is_some_and(|(config, now)| crate::writer::empty_header(&config, now) == b)
}

/// Sets aside `path` when nothing was recorded in it: it is only a recording's header ([`header_only`]), or, with
/// `zero_length`, an empty `.mp4` (killed before its header). Never deleted: moved into `keep_dir` as `NAME.vazio` (never
/// over another file), checked on the open file while it is locked (never one being recorded: refused), only a regular
/// file of this user with a single name, and only that file (one put at that name meanwhile goes back). Returns where it
/// went, or None when something was recorded in it.
pub fn set_aside_if_nothing(path: &Path, keep_dir: &Path, zero_length: bool) -> io::Result<Option<PathBuf>> {
    let f = open_ours(path)?;
    crate::lock_recording(&f)?;
    let mine = f.metadata()?;
    // (an empty file only by a recording's name: `recover notas.txt` never moves a note, round 24)
    let mp4 = path.extension().and_then(|e| e.to_str()).is_some_and(|e| e.eq_ignore_ascii_case("mp4"));
    if !(header_only(&f) || (zero_length && mp4 && mine.len() == 0)) {
        return Ok(None);
    }
    let there = std::fs::symlink_metadata(path)?;
    if !there.is_file() || there.dev() != mine.dev() || there.ino() != mine.ino() {
        return Ok(None);
    }
    let d = keep_folder(keep_dir)?;
    let name = format!("{}.vazio", path.file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_default());
    let old = CString::new(path.as_os_str().as_bytes()).map_err(|_| refuse(cast_core::tr("NUL in the file name")))?;
    for n in 1..100 {
        let candidate = if n == 1 { name.clone() } else { format!("{name}.{n}") };
        let new = CString::new(candidate.as_bytes()).map_err(|_| refuse(cast_core::tr("NUL in the file name")))?;
        // SAFETY: both names are NUL-terminated, `d` an open directory fd; nothing is replaced (RENAME_NOREPLACE)
        if unsafe { libc::renameat2(libc::AT_FDCWD, old.as_ptr(), d.as_raw_fd(), new.as_ptr(), libc::RENAME_NOREPLACE) } == 0 {
            let moved = keep_dir.join(&candidate);
            if std::fs::symlink_metadata(&moved).is_ok_and(|m| m.dev() == mine.dev() && m.ino() == mine.ino()) {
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

/// Removes kept tails and files set aside older than `max_age` from `keep_dir` (only regular files named `*.cauda*` or
/// `*.vazio*` of this user).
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
        if (name.contains(".cauda") || name.contains(".vazio")) && meta.is_file() && meta.uid() == me && old && std::fs::remove_file(e.path()).is_ok()
        {
            removed += 1;
        }
    }
    removed
}
