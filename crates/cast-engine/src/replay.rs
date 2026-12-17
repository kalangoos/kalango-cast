//! The replay buffer: the last seconds of the recording, already encoded, kept in memory so that a moment can be saved
//! as a clip without stopping the recording. The samples are copied into one byte ring (no allocation per frame: it
//! grows, doubling, only while what it holds grows, up to its limit); the oldest go when the window or the memory limit
//! is passed. Saving copies the ring once and writes a
//! new fragmented MP4 from its first keyframe, with the times starting at zero.

use std::collections::VecDeque;
use std::path::{Path, PathBuf};

use cast_mux::{Config, Summary, Writer};

/// Audio packets are 20 ms (48 kHz Opus).
const AUDIO_FRAME: u32 = 960;

#[derive(Clone, Copy, Debug, PartialEq)]
enum Kind {
    Video { key: bool },
    Audio { track: usize },
}

#[derive(Clone, Copy, Debug)]
struct Entry {
    kind: Kind,
    pts_ns: u64,
    len: usize,
}

/// One sample of a snapshot.
#[derive(Clone, Debug, PartialEq)]
pub enum Sample {
    Video { data: Vec<u8>, pts_ns: u64, key: bool },
    Audio { track: usize, data: Vec<u8>, pts_ns: u64 },
}

pub struct Ring {
    window_ns: u64,
    max_bytes: usize,
    bytes: VecDeque<u8>,
    entries: VecDeque<Entry>,
}

/// The ring's bytes to begin with: it grows as what it holds does ([`Ring::push`]).
const RING_START: usize = 4 << 20;

impl Ring {
    /// Keeps `window_s` seconds, in at most `max_bytes`. The bytes are not all taken up front: a ring writes on around
    /// all its room before it comes back to its start, so room reserved for a high rate was all touched, little by
    /// little, by a low one too (F12: the service grew 3.4 MB a minute, the file's own rate, for over an hour, on a
    /// still screen whose 2 minutes take a few MB). It starts small and doubles while what it holds grows, never past
    /// `max_bytes`.
    pub fn new(window_s: u32, max_bytes: usize) -> Ring {
        Ring {
            window_ns: u64::from(window_s) * 1_000_000_000,
            max_bytes,
            bytes: VecDeque::with_capacity(max_bytes.min(RING_START)),
            entries: VecDeque::with_capacity(window_s as usize * 200),
        }
    }

    /// The memory a ring for `window_s` seconds at `kbps` needs: the media plus half again, between 16 and 512 MB.
    pub fn bytes_for(window_s: u32, kbps: u32) -> usize {
        let media = u64::from(window_s) * u64::from(kbps) * 1000 / 8;
        (media * 3 / 2).clamp(16 << 20, 512 << 20) as usize
    }

    fn drop_oldest(&mut self) {
        if let Some(e) = self.entries.pop_front() {
            self.bytes.drain(..e.len);
        }
    }

    fn push(&mut self, kind: Kind, data: &[u8], pts_ns: u64) {
        if data.len() > self.max_bytes {
            return;
        }
        while self.bytes.len() + data.len() > self.max_bytes {
            self.drop_oldest();
        }
        // more than it has room for: twice the room (a few times in a recording), never past the limit
        let need = self.bytes.len() + data.len();
        if need > self.bytes.capacity() {
            let room = need.max(self.bytes.capacity() * 2).min(self.max_bytes);
            self.bytes.reserve_exact(room - self.bytes.len());
        }
        self.bytes.extend(data.iter().copied());
        self.entries.push_back(Entry { kind, pts_ns, len: data.len() });
        // the window, by the newest video time (audio and video interleave a little)
        while self.entries.front().is_some_and(|e| pts_ns.saturating_sub(e.pts_ns) > self.window_ns) {
            self.drop_oldest();
        }
    }

    pub fn push_video(&mut self, data: &[u8], pts_ns: u64, key: bool) {
        self.push(Kind::Video { key }, data, pts_ns);
    }

    pub fn push_audio(&mut self, track: usize, data: &[u8], pts_ns: u64) {
        self.push(Kind::Audio { track }, data, pts_ns);
    }

    /// Seconds of video the ring holds now.
    pub fn held_s(&self) -> f64 {
        let mut video = self.entries.iter().filter(|e| matches!(e.kind, Kind::Video { .. }));
        let (first, last) = (video.next(), video.next_back());
        match (first, last) {
            (Some(a), Some(b)) => (b.pts_ns - a.pts_ns) as f64 / 1e9,
            _ => 0.0,
        }
    }

    /// A copy of what the ring holds, from its first video keyframe (what comes before cannot be decoded), with the
    /// times starting at zero.
    pub fn snapshot(&self) -> Vec<Sample> {
        self.snapshot_of(None)
    }

    /// [`Ring::snapshot`] of the last `last_s` seconds only (all of it when none): from the last keyframe they all come
    /// after, so a little more, never less.
    pub fn snapshot_of(&self, last_s: Option<u32>) -> Vec<Sample> {
        let key = |e: &Entry| e.kind == Kind::Video { key: true };
        let Some(mut first_key) = self.entries.iter().position(key) else { return Vec::new() };
        let newest = self.entries.iter().rev().find(|e| matches!(e.kind, Kind::Video { .. })).map_or(0, |e| e.pts_ns);
        if let Some(from) = last_s.and_then(|s| newest.checked_sub(u64::from(s) * 1_000_000_000)) {
            first_key = self.entries.iter().rposition(|e| key(e) && e.pts_ns <= from).unwrap_or(first_key);
        }
        let base = self.entries[first_key].pts_ns;
        let skip: usize = self.entries.iter().take(first_key).map(|e| e.len).sum();
        let mut at = skip;
        let mut out = Vec::with_capacity(self.entries.len() - first_key);
        for e in self.entries.iter().skip(first_key) {
            let data: Vec<u8> = self.bytes.range(at..at + e.len).copied().collect();
            at += e.len;
            if e.pts_ns < base {
                continue;
            }
            let pts_ns = e.pts_ns - base;
            out.push(match e.kind {
                Kind::Video { key } => Sample::Video { data, pts_ns, key },
                Kind::Audio { track } => Sample::Audio { track, data, pts_ns },
            });
        }
        out
    }
}

/// Writes a snapshot as a new recording at `path`, or, that name taken, at "<name> (2).mp4", "(3)"… (each created
/// exclusively in a folder of this user, as recordings are: never over a file). The name is looked for here, on the
/// clip's thread, never with the daemon's lock held (round 36). Each name is first `claim`ed (false: another clip of
/// this service has it, even one that never made its file: skipped), so no two clips ever go by one name, nor are two
/// ends ever told of one (round 36: two clips in the same second collided, and one name was told both failed and
/// saved). What it holds, and where it went.
pub fn write_clip(path: &Path, config: &Config, samples: &[Sample], claim: impl FnMut(&Path) -> bool) -> std::io::Result<(Summary, PathBuf)> {
    write_clip_with(path, config, samples, claim, |_| {})
}

/// A clip's names, from `path` on: `path`, then "<name> (2).mp4", "(3)"…
pub fn names(path: &Path) -> impl Iterator<Item = PathBuf> + '_ {
    let stem = path.file_stem().map(|s| s.to_string_lossy().to_string()).unwrap_or_default();
    (1..1000u32).map(move |n| if n == 1 { path.to_path_buf() } else { path.with_file_name(format!("{stem} ({n}).mp4")) })
}

/// The first name from `path` on that this clip claims and that is free on disk, made exclusively.
fn create_free(path: &Path, mut claim: impl FnMut(&Path) -> bool) -> std::io::Result<(std::fs::File, PathBuf)> {
    for p in names(path) {
        if !claim(&p) {
            continue;
        }
        match cast_mux::open_output(&p, false) {
            Ok(f) => return Ok((f, p)),
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(e),
        }
    }
    Err(std::io::Error::from(std::io::ErrorKind::AlreadyExists))
}

/// [`write_clip`], with `prepare` done to its writer once it is open (the tests: a disk that does not finish).
fn write_clip_with(
    path: &Path,
    config: &Config,
    samples: &[Sample],
    claim: impl FnMut(&Path) -> bool,
    prepare: impl FnOnce(&Writer),
) -> std::io::Result<(Summary, PathBuf)> {
    let (file, path) = create_free(path, claim)?;
    // (a handle on it: what failed is removed by identity, never another file put at its name)
    let ours = match file.try_clone() {
        Ok(f) => f,
        Err(e) => {
            let _ = cast_mux::remove_if_ours(&file, &path);
            return Err(e);
        }
    };
    let mut w = match Writer::from_file(file, config) {
        Ok(w) => w,
        // its header not even written: nothing of it is anything
        Err(e) => {
            let _ = cast_mux::remove_if_ours(&ours, &path);
            return Err(e);
        }
    };
    // nobody records into a clip: held by its disk while it is finished, it counts in that disk's limit (round 35)
    w.released_by(std::sync::Arc::new(std::sync::atomic::AtomicBool::new(true)));
    prepare(&w);
    let written = samples
        .iter()
        .try_for_each(|s| match s {
            Sample::Video { data, pts_ns, key } => w.write_video(data, *pts_ns, *key),
            Sample::Audio { track, data, pts_ns } => w.write_audio(*track, data, *pts_ns, AUDIO_FRAME),
        })
        .and_then(|()| w.finish());
    match written {
        Ok(summary) => Ok((summary, path)),
        Err(e) => Err(set_aside(e, &ours, &path)),
    }
}

/// A clip that failed after its header (a full disk, a sync that failed): if nothing of it plays it goes (ours, by
/// identity), and the error says so; what plays is kept beside, under a name that says it is unfinished (never at the
/// clip's name, which the service says was not saved), and the error says where (round 36: a failed clip left a 0- or
/// 756-byte file, and a whole-looking one at its name).
fn set_aside(e: std::io::Error, ours: &std::fs::File, path: &Path) -> std::io::Error {
    if cast_mux::remove_if_ours_and_unrecorded(ours, path) {
        return e;
    }
    // (still ours, at its name: anything else there is not touched)
    let mine = match (ours.metadata(), std::fs::symlink_metadata(path)) {
        (Ok(a), Ok(b)) => {
            use std::os::unix::fs::MetadataExt;
            b.is_file() && a.dev() == b.dev() && a.ino() == b.ino()
        }
        _ => false,
    };
    if !mine {
        return e;
    }
    // nothing in it plays (a header and a piece of a fragment nobody can read back): it goes, and that is said (round 37:
    // a "· incompleta" of 1 584 bytes with nothing playable was kept); the clip's pictures were in memory only
    let plays = cast_mux::inspect::inspect_file(path).is_ok_and(|i| i.tracks.iter().any(|t| t.samples > 0));
    if !plays && cast_mux::remove_if_ours(ours, path) {
        return std::io::Error::new(
            e.kind(),
            cast_core::trf("{why}: nothing playable was written, and the file was removed", &[("why", e.to_string())]),
        );
    }
    let kept = crate::recorder::keep_beside(path, path, cast_core::tr("unfinished")).unwrap_or_else(|| path.to_path_buf());
    std::io::Error::new(e.kind(), crate::recorder::kept_message(e.to_string(), &[kept]))
}

#[cfg(test)]
mod tests {
    use super::*;

    const S: u64 = 1_000_000_000;

    /// A clip that fails leaves nothing that looks saved (round 36: a failed clip left a 0- or 756-byte file, and one
    /// whose last sync failed stayed at its name, looking whole, while the service said it was not saved): with
    /// pictures in it, what it holds is kept beside under a name that says it is unfinished, and the error says where;
    /// with nothing recorded, it goes.
    #[test]
    fn a_clip_that_fails_leaves_nothing_that_looks_saved() {
        use std::sync::atomic::Ordering;
        const PARAMS: &[u8] =
            &[0, 0, 0, 1, 0x67, 0x64, 0x00, 0x28, 0xac, 0xd9, 0x40, 0x78, 0x02, 0x27, 0xe5, 0x84, 0, 0, 0, 1, 0x68, 0xeb, 0xe3, 0xcb, 0x22, 0xc0];
        let dir = cast_core::testing::path("cast-clip-failed");
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let video =
            cast_mux::VideoTrack { codec: cast_core::VideoCodec::H264, width: 640, height: 360, config: cast_mux::avc::avcc(PARAMS).unwrap() };
        let config = Config { video: Some(video), audio: vec![], fragment_ns: 2 * S, sync: false };
        let samples: Vec<Sample> = (0..90u64)
            .map(|i| Sample::Video { data: vec![0, 0, 0, 4, if i % 30 == 0 { 0x65 } else { 0x41 }, 1, 2, 3], pts_ns: i * S / 30, key: i % 30 == 0 })
            .collect();
        let fails = |w: &Writer| w.last_sync_fails().store(true, Ordering::SeqCst);
        let path = dir.join("clip.mp4");
        let e = write_clip_with(&path, &config, &samples, |_| true, fails).unwrap_err();
        assert!(!path.exists(), "nothing at the clip's name");
        let kept = dir.join(format!("clip · {}.mp4", cast_core::tr("unfinished")));
        assert!(cast_mux::inspect::inspect_file(&kept).is_ok_and(|i| i.video().is_some_and(|v| v.samples == 90)), "kept beside, whole");
        assert!(e.to_string().contains(&kept.display().to_string()), "{e}");
        // nothing recorded in it: it goes
        let empty = dir.join("empty.mp4");
        assert!(write_clip_with(&empty, &config, &[], |_| true, fails).is_err());
        assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 1, "only the one kept");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A failed clip with nothing that plays (its header and a piece of a fragment) goes, and that is said (round 37: a
    /// "· incompleta" of 1 584 bytes with nothing playable was kept); someone else's file at its name is never touched.
    #[test]
    fn a_failed_clip_with_nothing_playable_goes() {
        let dir = cast_core::testing::path("cast-clip-nothing");
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let config = Config {
            video: None,
            audio: vec![cast_mux::AudioTrack { channels: 2, pre_skip: 312, input_sample_rate: 48_000, name: "Som".into() }],
            fragment_ns: 2 * S,
            sync: false,
        };
        let path = dir.join("clip.mp4");
        drop(Writer::create(&path, &config, false).unwrap());
        // a piece of a fragment after the header
        {
            use std::io::Write as _;
            let mut f = std::fs::OpenOptions::new().append(true).open(&path).unwrap();
            f.write_all(&[0, 0, 3, 0x20, b'f', b'r', b'e', b'e']).unwrap();
            f.write_all(&[7u8; 800]).unwrap();
        }
        let ours = std::fs::File::open(&path).unwrap();
        assert!(!cast_mux::remove_if_ours_and_unrecorded(&ours, &path), "not provably empty: a piece is there");
        let e = set_aside(std::io::Error::from_raw_os_error(libc::ENOSPC), &ours, &path);
        assert!(!path.exists() && std::fs::read_dir(&dir).unwrap().count() == 0, "nothing kept");
        let said = cast_core::trf(
            "{why}: nothing playable was written, and the file was removed",
            &[("why", std::io::Error::from_raw_os_error(libc::ENOSPC).to_string())],
        );
        assert_eq!(e.to_string(), said);
        // someone else's file at the name: never touched
        std::fs::write(&path, b"someone's").unwrap();
        let _ = set_aside(std::io::Error::from_raw_os_error(libc::ENOSPC), &ours, &path);
        assert_eq!(std::fs::read(&path).unwrap(), b"someone's");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A clip is released from the start (nobody records into it): held by its disk in its last sync, it counts in
    /// that disk's limit (round 35: each clip asked on a stuck disk left a thread nobody counted).
    #[test]
    fn a_clip_held_by_its_disk_counts_in_its_limit() {
        use std::sync::atomic::Ordering;
        const PARAMS: &[u8] =
            &[0, 0, 0, 1, 0x67, 0x64, 0x00, 0x28, 0xac, 0xd9, 0x40, 0x78, 0x02, 0x27, 0xe5, 0x84, 0, 0, 0, 1, 0x68, 0xeb, 0xe3, 0xcb, 0x22, 0xc0];
        let dir = cast_core::testing::path("cast-clip-held");
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let video =
            cast_mux::VideoTrack { codec: cast_core::VideoCodec::H264, width: 640, height: 360, config: cast_mux::avc::avcc(PARAMS).unwrap() };
        let config = Config { video: Some(video), audio: vec![], fragment_ns: 2 * S, sync: false };
        let samples: Vec<Sample> = (0..30u64)
            .map(|i| Sample::Video { data: vec![0, 0, 0, 4, if i == 0 { 0x65 } else { 0x41 }, 1, 2, 3], pts_ns: i * S / 30, key: i == 0 })
            .collect();
        // (its disk's flag, and a watch on its life)
        type Held = std::sync::Arc<std::sync::Mutex<Option<(std::sync::Arc<std::sync::atomic::AtomicBool>, cast_mux::PublisherWatch)>>>;
        let held: Held = Default::default();
        let (h2, path) = (held.clone(), dir.join("clip.mp4"));
        let writing = std::thread::spawn(move || {
            write_clip_with(
                &path,
                &config,
                &samples,
                |_| true,
                |w| {
                    w.stuck_disk().store(true, Ordering::SeqCst);
                    *h2.lock().unwrap() = Some((w.stuck_disk(), w.publisher_watch().unwrap()));
                },
            )
        });
        let end = std::time::Instant::now() + std::time::Duration::from_secs(10);
        let waits = || held.lock().unwrap().as_ref().is_some_and(|(_, w)| w.waits());
        while !waits() && std::time::Instant::now() < end {
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        assert!(waits(), "the clip, held in its last sync, does not count");
        held.lock().unwrap().as_ref().unwrap().0.store(false, Ordering::SeqCst);
        assert!(writing.join().unwrap().is_ok());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn the_ring_keeps_the_window_and_starts_on_a_keyframe() {
        let mut r = Ring::new(3, 1 << 20);
        // 6 s at 10 fps, a keyframe every 2 s, a 20 ms audio packet each 100 ms
        for i in 0..60u64 {
            let pts = i * S / 10;
            r.push_video(&[i as u8; 100], pts, i % 20 == 0);
            r.push_audio(0, &[7; 10], pts);
        }
        assert!(r.held_s() <= 3.0 && r.held_s() > 2.8, "{}", r.held_s());
        let snap = r.snapshot();
        let Some(Sample::Video { pts_ns, key, data }) = snap.first() else { panic!("starts with video: {snap:?}") };
        assert_eq!((*pts_ns, *key), (0, true), "times start at zero on a keyframe");
        assert_eq!(data[0], 40, "the keyframe at 4 s (the one at 2 s left the 3 s window)");
        assert!(snap.iter().all(|s| matches!(s, Sample::Video { pts_ns, .. } | Sample::Audio { pts_ns, .. } if *pts_ns < 2 * S)));
    }

    /// The last seconds only: every one of them, from the keyframe right before; more than it holds is all of it.
    #[test]
    fn the_last_seconds_are_all_there() {
        let mut r = Ring::new(120, 1 << 20);
        // 100 s at 10 fps, a keyframe every 2 s, and sound
        for i in 0..1000u64 {
            r.push_video(&[1; 10], i * S / 10, i % 20 == 0);
            r.push_audio(0, &[7; 10], i * S / 10);
        }
        for (last, frames) in [(30, 320), (1, 20), (2, 40), (99, 1000), (120, 1000)] {
            let snap = r.snapshot_of(Some(last));
            let video = snap.iter().filter(|s| matches!(s, Sample::Video { .. })).count();
            assert_eq!(video, frames, "{last} s");
            assert_eq!(snap.len(), 2 * frames, "and its sound");
            assert!(matches!(snap.first(), Some(Sample::Video { pts_ns: 0, key: true, .. })));
        }
        assert_eq!(r.snapshot_of(None), r.snapshot());
    }

    #[test]
    fn the_memory_limit_drops_the_oldest() {
        let mut r = Ring::new(600, 1000);
        for i in 0..50u64 {
            r.push_video(&[1; 100], i * S / 10, i % 5 == 0);
        }
        assert!(r.bytes.len() <= 1000);
        assert_eq!(r.entries.len(), 10);
        assert!(r.snapshot().len() <= 10);
    }

    /// The memory a full replay buffer takes (resident, not just reserved): `cargo test -p cast-engine
    /// replay_memory -- --ignored --nocapture`. The numbers go to docs/DESEMPENHO.md.
    #[test]
    #[ignore = "a measurement, not a check"]
    fn replay_memory() {
        for (kbps, fps, name) in [(3_000u32, 30u64, "Podcast 3 Mbit/s"), (6_000, 30, "Trabalho 6 Mbit/s"), (15_000, 60, "Gamer 15 Mbit/s")] {
            let before = crate::stats::rss_mb();
            let mut r = Ring::new(120, Ring::bytes_for(120, kbps));
            let reserved = Ring::bytes_for(120, kbps) as f64 / 1e6;
            let frame = vec![7u8; (u64::from(kbps) * 1000 / 8 / fps) as usize];
            for i in 0..(150 * fps) {
                r.push_video(&frame, i * 1_000_000_000 / fps, i % (2 * fps) == 0);
            }
            let after = crate::stats::rss_mb();
            println!("{name}: reservado {reserved:.0} MB, residente +{:.0} MB, {:.0} s guardados", after - before, r.held_s());
            assert!(after - before < reserved + 16.0);
        }
    }

    /// A ring sized for a high rate holding a low one takes room for what it holds only, however long it runs (F12: all
    /// of its 270 MB was touched little by little, at the file's own rate); it still grows to hold a high rate, and
    /// never past its limit.
    #[test]
    fn a_ring_takes_room_for_what_it_holds() {
        let max = Ring::bytes_for(120, 12_000);
        let mut r = Ring::new(120, max);
        // a still screen: 2 KB a frame at 30 fps (60 kB/s, 7.2 MB in 2 min), for 20 minutes
        let small = vec![1u8; 2_000];
        for i in 0..(20 * 60 * 30u64) {
            r.push_video(&small, i * S / 30, i % 60 == 0);
        }
        assert!((r.held_s() - 120.0).abs() < 0.1, "{}", r.held_s());
        assert!(r.bytes.capacity() <= 16 << 20, "room for what it holds, not for its limit: {} MB", r.bytes.capacity() >> 20);
        // motion: 50 kB a frame (12 Mbit/s): it grows to hold it, up to its limit and no more
        let big = vec![2u8; 50_000];
        for i in 0..(4 * 60 * 30u64) {
            r.push_video(&big, (20 * 60 * 30 + i) * S / 30, i % 60 == 0);
        }
        assert!(r.bytes.capacity() <= max && r.bytes.len() <= max, "{} > {max}", r.bytes.capacity());
        assert!(r.held_s() > 100.0, "{}", r.held_s());
    }

    #[test]
    fn sizes_follow_the_bitrate_within_limits() {
        assert_eq!(Ring::bytes_for(120, 12_000), 270_000_000);
        assert_eq!(Ring::bytes_for(10, 100), 16 << 20);
        assert_eq!(Ring::bytes_for(600, 80_000), 512 << 20);
    }

    #[test]
    fn a_snapshot_becomes_a_playable_clip() {
        use cast_core::VideoCodec;
        // a real H.264 SPS/PPS so that the sample description is valid
        const PARAMS: &[u8] =
            &[0, 0, 0, 1, 0x67, 0x64, 0x00, 0x28, 0xac, 0xd9, 0x40, 0x78, 0x02, 0x27, 0xe5, 0x84, 0, 0, 0, 1, 0x68, 0xeb, 0xe3, 0xcb, 0x22, 0xc0];
        let config = Config {
            video: Some(cast_mux::VideoTrack { codec: VideoCodec::H264, width: 1920, height: 1080, config: cast_mux::avc::avcc(PARAMS).unwrap() }),
            audio: vec![cast_mux::AudioTrack { channels: 2, pre_skip: 312, input_sample_rate: 48_000, name: "Desktop".into() }],
            fragment_ns: 2 * S,
            sync: false,
        };
        let mut r = Ring::new(4, 8 << 20);
        let mut sample = Vec::new();
        for i in 0..300u64 {
            let pts = i * S / 60;
            let key = i % 120 == 0;
            let au = [&[0u8, 0, 0, 1, if key { 0x65 } else { 0x41 }][..], &[i as u8; 200][..]].concat();
            cast_mux::avc::annexb_to_sample(VideoCodec::H264, &au, &mut sample);
            r.push_video(&sample, pts, key);
            if pts % (20 * 1_000_000) < S / 60 {
                r.push_audio(0, &[0xfc, 0xff, 0xfe], pts);
            }
        }
        let dir = cast_core::testing::path("cast-replay");
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("clip.mp4");
        let _ = std::fs::remove_file(&path);
        let (summary, at) = write_clip(&path, &config, &r.snapshot(), |_| true).unwrap();
        assert!(summary.video_frames > 100, "{summary:?}");
        assert_eq!(at, path);
        let i = cast_mux::inspect::inspect_file(&path).unwrap();
        assert!(i.has_mfra && i.tail_bytes == 0);
        let v = i.video().unwrap();
        assert_eq!(v.first_ticks, Some(0), "the clip starts at zero");
        assert!(v.sync_samples >= 1);
        // a name taken: the next free one, never over the file there (round 36: two clips in the same second collided)
        let before = std::fs::read(&path).unwrap();
        let mut claimed = Vec::new();
        let (_, second) = write_clip(&path, &config, &r.snapshot(), |p| {
            claimed.push(p.to_path_buf());
            true
        })
        .unwrap();
        assert_eq!(second, dir.join("clip (2).mp4"));
        assert_eq!(claimed, [path.clone(), second.clone()], "each name claimed before it is tried");
        assert_eq!(std::fs::read(&path).unwrap(), before, "an existing file is never replaced");
        // a name another clip claimed (even one that never made its file) is skipped
        let (_, fourth) = write_clip(&path, &config, &r.snapshot(), |p| *p != dir.join("clip (3).mp4")).unwrap();
        assert_eq!(fourth, dir.join("clip (4).mp4"));
        assert!(!dir.join("clip (3).mp4").exists());
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
