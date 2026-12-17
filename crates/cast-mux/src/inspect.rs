//! Reads a fragmented MP4 back: its tracks and the samples of every complete fragment. A torn tail (a crash mid
//! fragment) is reported, not an error: what comes before it is the recording.

use std::io;
use std::path::Path;

#[derive(Clone, Debug, Default)]
pub struct TrackInfo {
    pub id: u32,
    /// `vide` or `soun`.
    pub handler: String,
    /// The sample entry: `avc1`, `hvc1`, `Opus`.
    pub codec: String,
    pub timescale: u32,
    pub name: String,
    /// The picture's size in pixels (video tracks; 0 for sound): `tkhd`'s 16.16 width and height, or the sample entry's
    /// when those are 0.
    pub width: u32,
    pub height: u32,
    /// The sample entry's channel count (sound tracks; 0 for video).
    pub channels: u16,
    /// `tkhd` says it is played (enabled): of a recording's sound tracks only the first, its mix, is (the writer's files
    /// before it had them all enabled).
    pub enabled: bool,
    /// `tkhd`'s alternate group (0: none): the tracks of one group are played one at a time.
    pub group: u16,
    /// Video tracks: how many frames last each whole number of milliseconds (at most [`MAX_FRAME_LENGTHS`] different
    /// lengths are counted). A screen capture's usual frame interval, which its average hides when the screen stood
    /// still for a while.
    pub frame_ms: std::collections::BTreeMap<u32, u64>,
    pub samples: u64,
    pub sync_samples: u64,
    pub bytes: u64,
    /// Decode time of the first sample and after the last one, in the track's ticks.
    pub first_ticks: Option<u64>,
    pub end_ticks: u64,
}

impl TrackInfo {
    pub fn start_s(&self) -> f64 {
        self.first_ticks.unwrap_or(0) as f64 / self.timescale.max(1) as f64
    }

    pub fn end_s(&self) -> f64 {
        self.end_ticks as f64 / self.timescale.max(1) as f64
    }

    pub fn duration_s(&self) -> f64 {
        self.end_s() - self.start_s()
    }

    /// The most common frame interval in milliseconds (the shortest of equally common ones), when frames were counted.
    pub fn usual_frame_ms(&self) -> Option<u32> {
        self.frame_ms.iter().filter(|(ms, _)| **ms > 0).max_by_key(|(ms, n)| (**n, std::cmp::Reverse(**ms))).map(|(ms, _)| *ms)
    }
}

/// The most different frame lengths a track's [`TrackInfo::frame_ms`] counts (a file of ours has a few dozen).
pub const MAX_FRAME_LENGTHS: usize = 4096;

#[derive(Clone, Debug, Default)]
pub struct Inspection {
    pub brand: String,
    /// Who wrote it (`udta/©too`): [`crate::TOOL`] for Kalango Cast's recordings.
    pub tool: String,
    pub tracks: Vec<TrackInfo>,
    pub fragments: u32,
    /// Bytes after the last complete fragment (a torn fragment, an unpublished `free` index, or `mfra`).
    pub tail_bytes: u64,
    /// The file has more boxes than [`MAX_BOXES`]: it was not read to its end (no recording of ours is like that).
    pub too_many_boxes: bool,
    pub has_mfra: bool,
    /// Track runs in the fragments that name no track of the file (none in a file of ours).
    pub unknown_runs: u32,
    /// Movie duration from `mvhd` in ms (0 until the recording is finished).
    pub movie_duration_ms: u64,
    /// The video fragments' (decode time, moof offset), as the `mfra` seek index lists them.
    pub keyframes: Vec<(u64, u64)>,
    /// Where the 64-bit durations of `mvhd` and `mehd` are in the file (version 1 boxes only), to finish it.
    pub mvhd_duration_at: Option<u64>,
    pub mehd_duration_at: Option<u64>,
}

impl Inspection {
    /// Written by Kalango Cast: it says so (`udta/©too`), or, in the recordings written before that mark, its video
    /// track's handler is named so by the writer.
    pub fn is_ours(&self) -> bool {
        self.tool == crate::TOOL || self.tracks.iter().any(|t| t.handler == "vide" && t.name == "Kalango Cast")
    }

    /// A Kalango Cast recording that did not finish (the process, the session or the computer stopped mid way): no seek
    /// index at the end; a sound-only one (an ISO track, which has no seek index even finished) with something recorded
    /// and its durations never written. Everything before [`Inspection::tail_bytes`] is playable.
    pub fn is_unfinished(&self) -> bool {
        if !self.is_ours() {
            return false;
        }
        match self.video() {
            Some(_) => !self.has_mfra,
            None => self.movie_duration_ms == 0 && self.fragments > 0,
        }
    }

    /// The longest track, in seconds.
    pub fn duration_s(&self) -> f64 {
        self.tracks.iter().map(TrackInfo::end_s).fold(0.0, f64::max)
    }

    pub fn video(&self) -> Option<&TrackInfo> {
        self.tracks.iter().find(|t| t.handler == "vide")
    }

    /// The sound track a file plays, when it says so: the only one of its sound tracks enabled, the first, among others
    /// (a recording's mix; the others are its sources, apart). None for a file with one sound track, or of the writer's
    /// before (every track enabled: they all play).
    pub fn mix(&self) -> Option<&TrackInfo> {
        let mut audio = self.audio();
        let first = audio.next().filter(|t| t.enabled)?;
        let mut rest = audio.peekable();
        (rest.peek().is_some() && rest.all(|t| !t.enabled)).then_some(first)
    }

    pub fn audio(&self) -> impl Iterator<Item = &TrackInfo> {
        self.tracks.iter().filter(|t| t.handler == "soun")
    }
}

fn be32(b: &[u8], at: usize) -> Option<u32> {
    Some(u32::from_be_bytes(b.get(at..at + 4)?.try_into().ok()?))
}

fn be64(b: &[u8], at: usize) -> Option<u64> {
    Some(u64::from_be_bytes(b.get(at..at + 8)?.try_into().ok()?))
}

/// The child boxes of a container body: (type, body). Stops at a malformed child.
fn children(body: &[u8]) -> Vec<([u8; 4], &[u8])> {
    let mut out = Vec::new();
    let mut i = 0;
    while i + 8 <= body.len() {
        let size = be32(body, i).unwrap_or(0) as usize;
        let kind: [u8; 4] = body[i + 4..i + 8].try_into().unwrap_or([0; 4]);
        if size < 8 || i + size > body.len() {
            break;
        }
        out.push((kind, &body[i + 8..i + size]));
        i += size;
    }
    out
}

fn child<'a>(body: &'a [u8], kind: &[u8; 4]) -> Option<&'a [u8]> {
    children(body).into_iter().find(|(k, _)| k == kind).map(|(_, b)| b)
}

/// Reads a file's structure without loading it: only the box headers and the small index boxes (`ftyp`, `moov`,
/// `moof`) are read; the media data is skipped by its size. A two-hour recording is a few MB of reads.
pub fn inspect_file(path: &Path) -> io::Result<Inspection> {
    let file = std::fs::File::open(path)?;
    inspect_open(&file, false)
}

/// [`inspect_file`] on a file already open (read by position: its offset is not moved). With `ours_only`, a file
/// whose `moov` is not a Kalango Cast recording ([`Inspection::is_ours`]) stops being read right there.
pub fn inspect_open(file: &std::fs::File, ours_only: bool) -> io::Result<Inspection> {
    let len = file.metadata()?.len();
    Ok(walk(&mut FileSource { file: file.try_clone()?, len }, ours_only))
}

/// [`inspect_open`] (`ours_only`) of the file as it would read with the `free` boxes at `published` renamed `moof`:
/// what publishing them would make, known before a byte is written.
pub fn inspect_open_published(file: &std::fs::File, published: &[u64]) -> io::Result<Inspection> {
    let len = file.metadata()?.len();
    let mut s = Published { inner: FileSource { file: file.try_clone()?, len }, at: published };
    Ok(walk(&mut s, true))
}

/// A source whose boxes at `at` read as `moof`.
struct Published<'a> {
    inner: FileSource,
    at: &'a [u64],
}

impl Source for Published<'_> {
    fn len(&self) -> u64 {
        self.inner.len
    }

    fn read_at(&mut self, at: u64, n: usize) -> Option<Vec<u8>> {
        let mut b = self.inner.read_at(at, n)?;
        let end = at + n as u64;
        for box_at in self.at {
            for (k, byte) in b"moof".iter().enumerate() {
                let pos = box_at + 4 + k as u64;
                if (at..end).contains(&pos) {
                    b[(pos - at) as usize] = *byte;
                }
            }
        }
        Some(b)
    }
}

/// Parses a whole file held in memory.
pub fn inspect(data: &[u8]) -> Inspection {
    walk(&mut SliceSource(data), false)
}

/// An index box larger than this is not read into memory; for a recording of ours (`ours_only`: the writer's are a few
/// kB), one larger than [`MAX_OURS_INDEX_BOX`] is not one of its.
const MAX_INDEX_BOX: u64 = 64 << 20;
const MAX_OURS_INDEX_BOX: u64 = 1 << 20;
/// At most this many top-level boxes are read (a 48-hour recording has under 200 000): a file of millions of tiny boxes
/// is not walked for minutes.
pub const MAX_BOXES: u64 = 1_000_000;

/// Where the bytes come from: a file read by position or a slice.
trait Source {
    fn len(&self) -> u64;
    /// `n` bytes at `at`, or `None` past the end or on a read error.
    fn read_at(&mut self, at: u64, n: usize) -> Option<Vec<u8>>;
}

struct SliceSource<'a>(&'a [u8]);

impl Source for SliceSource<'_> {
    fn len(&self) -> u64 {
        self.0.len() as u64
    }

    fn read_at(&mut self, at: u64, n: usize) -> Option<Vec<u8>> {
        let at = usize::try_from(at).ok()?;
        self.0.get(at..at.checked_add(n)?).map(<[u8]>::to_vec)
    }
}

struct FileSource {
    file: std::fs::File,
    len: u64,
}

impl Source for FileSource {
    fn len(&self) -> u64 {
        self.len
    }

    fn read_at(&mut self, at: u64, n: usize) -> Option<Vec<u8>> {
        use std::os::unix::fs::FileExt;
        if at.checked_add(n as u64)? > self.len {
            return None;
        }
        let mut buf = vec![0u8; n];
        self.file.read_exact_at(&mut buf, at).ok()?;
        Some(buf)
    }
}

/// A box header at `at`: (type, header length, whole size), or `None` if it does not fit in the source.
fn header_at(s: &mut dyn Source, at: u64) -> Option<([u8; 4], u64, u64)> {
    let h = s.read_at(at, 16.min(s.len().saturating_sub(at)) as usize)?;
    if h.len() < 8 {
        return None;
    }
    let kind: [u8; 4] = h[4..8].try_into().ok()?;
    let mut size = be32(&h, 0)? as u64;
    let mut header = 8;
    if size == 1 {
        size = be64(&h, 8)?;
        header = 16;
    }
    Some((kind, header, size))
}

fn walk(s: &mut dyn Source, ours_only: bool) -> Inspection {
    let mut out = Inspection::default();
    let len = s.len();
    let mut i = 0u64;
    let mut last_good = 0u64;
    let mut prev = [0u8; 4];
    let max_box = if ours_only { MAX_OURS_INDEX_BOX } else { MAX_INDEX_BOX };
    let mut boxes = 0u64;
    while i + 8 <= len {
        boxes += 1;
        if boxes > MAX_BOXES {
            out.too_many_boxes = true;
            break;
        }
        let Some((kind, header, size)) = header_at(s, i) else { break };
        if size < header || i.saturating_add(size) > len {
            break;
        }
        let body_len = size - header;
        let body = |s: &mut dyn Source| if body_len <= max_box { s.read_at(i + header, body_len as usize) } else { None };
        match &kind {
            b"ftyp" => {
                if let Some(b) = s.read_at(i + header, body_len.min(4) as usize) {
                    out.brand = String::from_utf8_lossy(&b).into_owned();
                }
            }
            b"moov" => match body(s) {
                Some(b) => {
                    read_moov(&b, i + header, &mut out);
                    if ours_only && !out.is_ours() {
                        out.tail_bytes = len - (i + size);
                        return out;
                    }
                }
                None => break,
            },
            b"moof" => {
                // the fragment counts only with its whole mdat after it
                let next = i + size;
                let mdat_ok = header_at(s, next).is_some_and(|(k, h, sz)| &k == b"mdat" && sz >= h && next.saturating_add(sz) <= len);
                if !mdat_ok {
                    break;
                }
                let Some(b) = body(s) else { break };
                let video = out.video().map(|t| t.id);
                for (id, time, sync) in read_moof(&b, &mut out) {
                    // a fragment that starts on a frame between keyframes (cut on time with the screen still) is not
                    // a place to seek to
                    if Some(id) == video && sync {
                        out.keyframes.push((time, i));
                    }
                }
                out.fragments += 1;
            }
            // media data counts once its index is published (after a `free`, it is a torn fragment)
            b"mdat" if &prev == b"moof" => last_good = i + size,
            b"mfra" => out.has_mfra = true,
            _ => {}
        }
        if matches!(&kind, b"ftyp" | b"moov" | b"mfra") {
            last_good = i + size;
        }
        prev = kind;
        i += size;
    }
    out.tail_bytes = len - last_good.min(len);
    out
}

/// `at` is where the moov body starts in the file (to say where its durations are).
fn read_moov(moov: &[u8], at: u64, out: &mut Inspection) {
    let offset = |inner: &[u8], field: usize| at + (inner.as_ptr() as usize - moov.as_ptr() as usize + field) as u64;
    if let Some(mvhd) = child(moov, b"mvhd") {
        out.movie_duration_ms = if mvhd.first() == Some(&1) { be64(mvhd, 24).unwrap_or(0) } else { be32(mvhd, 16).unwrap_or(0) as u64 };
        if mvhd.first() == Some(&1) && mvhd.len() >= 32 {
            out.mvhd_duration_at = Some(offset(mvhd, 24));
        }
    }
    if let Some(too) = child(moov, b"udta").and_then(|u| child(u, b"\xa9too")) {
        out.tool = String::from_utf8_lossy(too.get(4..).unwrap_or(b"")).into_owned();
    }
    if let Some(mehd) = child(moov, b"mvex").and_then(|m| child(m, b"mehd")) {
        if mehd.first() == Some(&1) && mehd.len() >= 12 {
            out.mehd_duration_at = Some(offset(mehd, 4));
        }
    }
    for (kind, trak) in children(moov) {
        if &kind != b"trak" {
            continue;
        }
        let mut t = TrackInfo::default();
        if let Some(tkhd) = child(trak, b"tkhd") {
            let v1 = tkhd.first() == Some(&1);
            t.id = if v1 { be32(tkhd, 20) } else { be32(tkhd, 12) }.unwrap_or(0);
            t.enabled = be32(tkhd, 0).is_some_and(|f| f & 1 != 0);
            // after the times, the id, the duration and 8 reserved bytes: the layer, then the group
            let group_at = if v1 { 46 } else { 34 };
            t.group = tkhd.get(group_at..group_at + 2).map_or(0, |g| u16::from_be_bytes([g[0], g[1]]));
            // after the matrix: width and height, 16.16 fixed point (version 1 has 64-bit times before them)
            let at = if v1 { 88 } else { 76 };
            t.width = be32(tkhd, at).unwrap_or(0) >> 16;
            t.height = be32(tkhd, at + 4).unwrap_or(0) >> 16;
        }
        if let Some(mdia) = child(trak, b"mdia") {
            if let Some(mdhd) = child(mdia, b"mdhd") {
                t.timescale = if mdhd.first() == Some(&1) { be32(mdhd, 20) } else { be32(mdhd, 12) }.unwrap_or(0);
            }
            if let Some(hdlr) = child(mdia, b"hdlr") {
                t.handler = String::from_utf8_lossy(hdlr.get(8..12).unwrap_or(b"")).into_owned();
                t.name = String::from_utf8_lossy(hdlr.get(24..).unwrap_or(b"")).trim_end_matches('\0').to_string();
            }
            let stsd = child(mdia, b"minf").and_then(|m| child(m, b"stbl")).and_then(|s| child(s, b"stsd"));
            if let Some(stsd) = stsd {
                t.codec = String::from_utf8_lossy(stsd.get(12..16).unwrap_or(b"")).into_owned();
                // the first sample entry starts at 8: a visual one has its width and height at 32 and 34 of it, a sound
                // one its channel count at 24
                let be16 = |at: usize| stsd.get(at..at + 2).map_or(0, |b| u16::from_be_bytes([b[0], b[1]]));
                match t.handler.as_str() {
                    "vide" if t.width == 0 || t.height == 0 => (t.width, t.height) = (be16(40).into(), be16(42).into()),
                    "soun" => t.channels = be16(32),
                    _ => {}
                }
            }
        }
        out.tracks.push(t);
    }
}

/// Returns each track fragment's (track id, decode time of its first sample, whether that sample is a sync sample).
fn read_moof(moof: &[u8], out: &mut Inspection) -> Vec<(u32, u64, bool)> {
    let mut starts = Vec::new();
    for (kind, traf) in children(moof) {
        if &kind != b"traf" {
            continue;
        }
        let Some(id) = child(traf, b"tfhd").and_then(|b| be32(b, 4)) else { continue };
        let base = child(traf, b"tfdt").and_then(|b| if b.first() == Some(&1) { be64(b, 4) } else { be32(b, 4).map(u64::from) });
        let Some(t) = out.tracks.iter_mut().find(|t| t.id == id) else {
            out.unknown_runs += 1;
            continue;
        };
        let mut time = base.unwrap_or(t.end_ticks);
        let first_time = time;
        let video = t.handler == "vide";
        let timescale = u64::from(t.timescale.max(1));
        let mut first_sync = true;
        let mut first = true;
        if t.first_ticks.is_none() {
            t.first_ticks = Some(time);
        }
        for (k, trun) in children(traf) {
            if &k != b"trun" {
                continue;
            }
            let flags = be32(trun, 0).unwrap_or(0) & 0xff_ffff;
            let mut at = 8;
            if flags & 0x1 != 0 {
                at += 4;
            }
            let mut first_flags = None;
            if flags & 0x4 != 0 {
                first_flags = be32(trun, at);
                at += 4;
            }
            // the samples the box really holds: a count is never more than its own bytes allow (a forged count of 4
            // billion is no loop of 4 billion), and a run without per-sample fields holds none we can count
            let per_sample = [0x100, 0x200, 0x400, 0x800].iter().filter(|f| flags & **f != 0).count() * 4;
            let room = trun.len().saturating_sub(at);
            let count = match per_sample {
                0 => 0,
                n => (be32(trun, 4).unwrap_or(0) as usize).min(room / n),
            };
            for _ in 0..count {
                let mut duration = 0;
                let mut sflags = 0;
                if flags & 0x100 != 0 {
                    duration = be32(trun, at).unwrap_or(0);
                    at += 4;
                }
                if flags & 0x200 != 0 {
                    t.bytes = t.bytes.saturating_add(be32(trun, at).unwrap_or(0) as u64);
                    at += 4;
                }
                if flags & 0x400 != 0 {
                    sflags = be32(trun, at).unwrap_or(0);
                    at += 4;
                }
                if flags & 0x800 != 0 {
                    at += 4;
                }
                time = time.saturating_add(duration as u64);
                t.samples += 1;
                if video && duration > 0 {
                    let ms = ((u64::from(duration) * 1000 + timescale / 2) / timescale).min(u64::from(u32::MAX)) as u32;
                    if t.frame_ms.len() < MAX_FRAME_LENGTHS || t.frame_ms.contains_key(&ms) {
                        *t.frame_ms.entry(ms).or_default() += 1;
                    }
                }
                let sample_flags = if first { first_flags.unwrap_or(sflags) } else { sflags };
                if first {
                    first_sync = sample_flags & 0x0001_0000 == 0;
                    first = false;
                }
                if sflags & 0x0001_0000 == 0 {
                    t.sync_samples += 1;
                }
            }
        }
        t.end_ticks = time;
        starts.push((id, first_time, first_sync));
    }
    starts
}
