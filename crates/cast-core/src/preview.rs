//! The live picture shared with the person's app: one small frame (scaled down from the screen being recorded) in a
//! memory region the engine writes and the app reads. The region is a sealed memfd that only the authenticated app
//! receives (its descriptor goes over the app's own connection), never a file another program could open.
//!
//! Layout: a 64-byte header, then the pixels (BGRA, `stride` bytes per row). The header holds a sequence number that is
//! odd while a frame is being written (a reader that sees it change retries: never a torn picture), the frame's size
//! and stride, when it was written, until when the app wants frames (the engine writes none when nobody looks), and
//! what the frame holds: one picture, or a scene's formats side by side ([`atlas`]: the 16:9 one, then 9:16, then 1:1,
//! each at the size the app shows it).

use std::io;
use std::os::fd::{AsFd, AsRawFd, BorrowedFd, FromRawFd, OwnedFd};
use std::ptr::NonNull;
use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};

/// The largest single picture (it is scaled down to fit, keeping the aspect ratio).
pub const MAX_W: u32 = 960;
pub const MAX_H: u32 = 540;
/// The largest frame the region holds: a single picture, or the formats of a scene side by side ([`atlas`]).
pub const REGION_W: u32 = 1280;
pub const REGION_H: u32 = 540;
const HEADER: usize = 64;
/// The region's size.
pub const SIZE: usize = HEADER + REGION_W as usize * REGION_H as usize * 4;

// header offsets (all naturally aligned)
const SEQ: usize = 0;
const WIDTH: usize = 8;
const HEIGHT: usize = 12;
const STRIDE: usize = 16;
const WRITTEN_NS: usize = 24;
const WANTED_UNTIL_NS: usize = 32;
const LAYOUT: usize = 40;

/// The shared region, mapped in this process.
pub struct Shared {
    fd: OwnedFd,
    map: NonNull<u8>,
}

// SAFETY: the mapping lives as long as `Shared`; every access to the header goes through atomics, and the pixels are
// written by one writer only (the engine's capture thread) under the sequence number, read by copying under it.
unsafe impl Send for Shared {}
// SAFETY: as above.
unsafe impl Sync for Shared {}

impl Shared {
    /// A new region (the engine's): a memfd of [`SIZE`] bytes, sealed against growing and shrinking (a reader's
    /// mapping can never point past its end).
    pub fn create() -> io::Result<Shared> {
        let name = c"kalango-cast-preview";
        // SAFETY: a valid NUL-terminated name; the result is checked
        let raw = unsafe { libc::memfd_create(name.as_ptr(), libc::MFD_CLOEXEC | libc::MFD_ALLOW_SEALING) };
        if raw < 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: a descriptor just made, owned from here on
        let fd = unsafe { OwnedFd::from_raw_fd(raw) };
        // SAFETY: the descriptor is valid; the results are checked
        unsafe {
            if libc::ftruncate(fd.as_raw_fd(), SIZE as libc::off_t) != 0 {
                return Err(io::Error::last_os_error());
            }
            if libc::fcntl(fd.as_raw_fd(), libc::F_ADD_SEALS, libc::F_SEAL_SHRINK | libc::F_SEAL_GROW | libc::F_SEAL_SEAL) != 0 {
                return Err(io::Error::last_os_error());
            }
        }
        Shared::map(fd)
    }

    /// The region received from the engine (the app's). Refused if it is not one of ours: not exactly [`SIZE`] bytes,
    /// or not sealed against shrinking (it could be cut under the mapping).
    pub fn from_fd(fd: OwnedFd) -> io::Result<Shared> {
        // SAFETY: a valid descriptor; fstat fills a local struct, F_GET_SEALS only reads
        let (size, seals) = unsafe {
            let mut st: libc::stat = std::mem::zeroed();
            if libc::fstat(fd.as_raw_fd(), &mut st) != 0 {
                return Err(io::Error::last_os_error());
            }
            (st.st_size as usize, libc::fcntl(fd.as_raw_fd(), libc::F_GET_SEALS))
        };
        if size != SIZE || seals < 0 || seals & libc::F_SEAL_SHRINK == 0 {
            return Err(io::Error::new(io::ErrorKind::InvalidData, "not a preview region"));
        }
        Shared::map(fd)
    }

    fn map(fd: OwnedFd) -> io::Result<Shared> {
        // SAFETY: maps the whole region (its size is fixed and sealed); the result is checked
        let p = unsafe { libc::mmap(std::ptr::null_mut(), SIZE, libc::PROT_READ | libc::PROT_WRITE, libc::MAP_SHARED, fd.as_raw_fd(), 0) };
        if p == libc::MAP_FAILED {
            return Err(io::Error::last_os_error());
        }
        Ok(Shared { fd, map: NonNull::new(p.cast()).ok_or_else(|| io::Error::other("mmap"))? })
    }

    pub fn fd(&self) -> BorrowedFd<'_> {
        self.fd.as_fd()
    }

    fn u64_at(&self, off: usize) -> &AtomicU64 {
        // SAFETY: `off` is a header offset, 8-byte aligned inside the mapping (page aligned), alive as long as self
        unsafe { &*self.map.as_ptr().add(off).cast::<AtomicU64>() }
    }

    fn u32_at(&self, off: usize) -> &AtomicU32 {
        // SAFETY: as above, 4-byte aligned
        unsafe { &*self.map.as_ptr().add(off).cast::<AtomicU32>() }
    }

    /// The app looks at the picture until `until_ns` (monotonic): the engine writes frames only until then.
    pub fn want_until(&self, until_ns: u64) {
        self.u64_at(WANTED_UNTIL_NS).store(until_ns, Ordering::Release);
    }

    /// Whether the app looks at the picture now.
    pub fn wanted(&self, now_ns: u64) -> bool {
        self.u64_at(WANTED_UNTIL_NS).load(Ordering::Acquire) > now_ns
    }

    /// Writes a picture of `width`×`height` BGRA pixels (rows `stride` bytes apart in `pixels`), written at `now_ns`.
    /// Larger than the region ([`REGION_W`]×[`REGION_H`]): not written.
    pub fn write(&self, width: u32, height: u32, stride: usize, pixels: &[u8], now_ns: u64) -> bool {
        self.write_parts(width, height, stride, pixels, now_ns, 0)
    }

    /// As [`Shared::write`], for a frame of a scene's formats side by side, `layout` the set of them (laid out by
    /// [`atlas`]; 0: a single picture).
    pub fn write_parts(&self, width: u32, height: u32, stride: usize, pixels: &[u8], now_ns: u64, layout: crate::FormatSet) -> bool {
        let row = width as usize * 4;
        if width == 0 || height == 0 || width > REGION_W || height > REGION_H || stride < row || pixels.len() < stride * (height as usize - 1) + row {
            return false;
        }
        let seq = self.u64_at(SEQ);
        let s = seq.load(Ordering::Relaxed);
        // odd while writing: a reader that copies now sees it and retries
        seq.store(s | 1, Ordering::Release);
        std::sync::atomic::fence(Ordering::Release);
        for y in 0..height as usize {
            // SAFETY: the row fits the region (height ≤ REGION_H, row ≤ REGION_W × 4, checked above); `pixels` holds it
            unsafe {
                std::ptr::copy_nonoverlapping(pixels.as_ptr().add(y * stride), self.map.as_ptr().add(HEADER + y * row), row);
            }
        }
        self.u32_at(WIDTH).store(width, Ordering::Relaxed);
        self.u32_at(HEIGHT).store(height, Ordering::Relaxed);
        self.u32_at(STRIDE).store(row as u32, Ordering::Relaxed);
        self.u64_at(WRITTEN_NS).store(now_ns, Ordering::Relaxed);
        self.u32_at(LAYOUT).store(layout, Ordering::Relaxed);
        seq.store((s | 1) + 1, Ordering::Release);
        true
    }

    /// The frame now, copied into `out` (reused): its sequence number, size and when it was written. None when no frame
    /// was ever written, or when it kept changing while being copied.
    pub fn read(&self, out: &mut Vec<u8>) -> Option<Frame> {
        let seq = self.u64_at(SEQ);
        for _ in 0..4 {
            let before = seq.load(Ordering::Acquire);
            if before == 0 || before & 1 == 1 {
                std::hint::spin_loop();
                continue;
            }
            let (w, h, stride) = (
                self.u32_at(WIDTH).load(Ordering::Relaxed),
                self.u32_at(HEIGHT).load(Ordering::Relaxed),
                self.u32_at(STRIDE).load(Ordering::Relaxed),
            );
            let written_ns = self.u64_at(WRITTEN_NS).load(Ordering::Relaxed);
            let layout = self.u32_at(LAYOUT).load(Ordering::Relaxed);
            if w == 0 || h == 0 || w > REGION_W || h > REGION_H || stride as usize != w as usize * 4 {
                return None;
            }
            let len = stride as usize * h as usize;
            out.resize(len, 0);
            // SAFETY: `len` ≤ REGION_W × REGION_H × 4, inside the region after the header
            unsafe { std::ptr::copy_nonoverlapping(self.map.as_ptr().add(HEADER), out.as_mut_ptr(), len) };
            std::sync::atomic::fence(Ordering::Acquire);
            if seq.load(Ordering::Acquire) == before {
                return Some(Frame { seq: before, width: w, height: h, stride, written_ns, layout });
            }
        }
        None
    }
}

impl std::fmt::Debug for Shared {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("preview::Shared")
    }
}

impl Drop for Shared {
    fn drop(&mut self) {
        // SAFETY: the mapping made in `map`, of SIZE bytes, unmapped once
        unsafe { libc::munmap(self.map.as_ptr().cast(), SIZE) };
    }
}

/// A frame read from the region.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Frame {
    pub seq: u64,
    pub width: u32,
    pub height: u32,
    pub stride: u32,
    pub written_ns: u64,
    /// The formats side by side in it ([`atlas`]); 0: a single picture.
    pub layout: crate::FormatSet,
}

/// The parts of a frame of a scene's formats side by side, as the app shows them: the 16:9 one (768 × 432), then 9:16
/// (244 × 432), then 1:1 (268 × 268), left to right from the top, each only when in `formats`. Returns the frame's size
/// and each format's part (by [`crate::Format::index`]); it always fits the region.
pub fn atlas(formats: crate::FormatSet) -> (u32, u32, [Option<crate::Rect>; 3]) {
    let mut parts = [None; 3];
    let (mut x, mut h) = (0, 0);
    for f in crate::formats::formats_of(formats) {
        let (pw, ph) = match f {
            crate::Format::Landscape => (768, 432),
            crate::Format::Vertical => (244, 432),
            crate::Format::Square => (268, 268),
        };
        parts[f.index()] = Some(crate::Rect { x, y: 0, width: pw, height: ph });
        x += pw;
        h = h.max(ph);
    }
    (x, h, parts)
}

/// The size a `width`×`height` picture is scaled to (fits [`MAX_W`]×[`MAX_H`], keeps the aspect ratio, even sizes).
pub fn fit(width: u32, height: u32) -> (u32, u32) {
    if width == 0 || height == 0 {
        return (0, 0);
    }
    let scale = (MAX_W as f64 / width as f64).min(MAX_H as f64 / height as f64).min(1.0);
    let (w, h) = ((width as f64 * scale).round() as u32, (height as f64 * scale).round() as u32);
    ((w & !1).max(2), (h & !1).max(2))
}

/// Scales a shared-memory frame (XRGB/ARGB, little endian: BGRA in memory) down to `w`×`h` into `out` (nearest pixel;
/// the CPU path, when there is no GPU to do it).
pub fn scale_bgra(src: &[u8], src_w: u32, src_h: u32, src_stride: usize, w: u32, h: u32, out: &mut Vec<u8>) {
    out.resize(w as usize * h as usize * 4, 0);
    for y in 0..h as usize {
        let sy = (y * src_h as usize / h as usize).min(src_h as usize - 1);
        for x in 0..w as usize {
            let sx = (x * src_w as usize / w as usize).min(src_w as usize - 1);
            let s = sy * src_stride + sx * 4;
            let d = (y * w as usize + x) * 4;
            if let (Some(px), Some(dst)) = (src.get(s..s + 4), out.get_mut(d..d + 4)) {
                dst.copy_from_slice(px);
                dst[3] = 255;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_frame_goes_through_whole_and_a_foreign_region_is_refused() {
        let s = Shared::create().unwrap();
        let mut out = Vec::new();
        assert!(s.read(&mut out).is_none(), "nothing written yet");
        let px: Vec<u8> = (0..64 * 36 * 4).map(|i| (i % 251) as u8).collect();
        assert!(s.write(64, 36, 64 * 4, &px, 7));
        // the app's mapping of the same region (its descriptor)
        let fd = s.fd().try_clone_to_owned().unwrap();
        let app = Shared::from_fd(fd).unwrap();
        let f = app.read(&mut out).unwrap();
        assert_eq!((f.width, f.height, f.stride, f.written_ns), (64, 36, 256, 7));
        assert_eq!(out, px);
        assert!(f.seq > 0 && f.seq % 2 == 0);
        assert_eq!(f.layout, 0, "a single picture");
        assert!(!s.write(REGION_W + 2, 10, (REGION_W as usize + 2) * 4, &vec![0; (REGION_W as usize + 2) * 40], 8), "too big");
        // a scene's formats side by side: what they are comes with the frame
        let all = crate::Format::Landscape.bit() | crate::Format::Vertical.bit() | crate::Format::Square.bit();
        let (w, h, _) = atlas(all);
        assert!(s.write_parts(w, h, w as usize * 4, &vec![7; (w * h * 4) as usize], 9, all));
        let f = app.read(&mut out).unwrap();
        assert_eq!((f.width, f.height, f.layout), (w, h, all));
        // wanted only while the app says so
        assert!(!s.wanted(100));
        app.want_until(200);
        assert!(s.wanted(100) && !s.wanted(300));
        // a file that is not a sealed region of ours is refused
        let path = std::env::temp_dir().join(format!("kalango-cast-not-preview-{}", std::process::id()));
        std::fs::write(&path, vec![0u8; SIZE]).unwrap();
        let f = std::fs::File::open(&path).unwrap();
        assert!(Shared::from_fd(OwnedFd::from(f)).is_err());
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn a_scenes_formats_side_by_side_fit_the_region_at_the_apps_sizes() {
        use crate::{Format, Rect};
        let all = Format::Landscape.bit() | Format::Vertical.bit() | Format::Square.bit();
        let (w, h, parts) = atlas(all);
        assert_eq!((w, h), (1280, 432));
        assert!(w <= REGION_W && h <= REGION_H);
        assert_eq!(parts[0], Some(Rect { x: 0, y: 0, width: 768, height: 432 }));
        assert_eq!(parts[1], Some(Rect { x: 768, y: 0, width: 244, height: 432 }));
        assert_eq!(parts[2], Some(Rect { x: 1012, y: 0, width: 268, height: 268 }));
        // only the ones asked for, packed
        let (w, h, parts) = atlas(Format::Landscape.bit() | Format::Square.bit());
        assert_eq!((w, h, parts[1], parts[2]), (1036, 432, None, Some(Rect { x: 768, y: 0, width: 268, height: 268 })));
    }

    #[test]
    fn a_picture_is_scaled_to_fit() {
        assert_eq!(fit(3440, 1440), (960, 402));
        assert_eq!(fit(1920, 1080), (960, 540));
        assert_eq!(fit(640, 360), (640, 360), "never scaled up");
        let src: Vec<u8> = [[1u8, 2, 3, 0], [4, 5, 6, 0]].iter().flatten().copied().collect::<Vec<_>>().repeat(2);
        let mut out = Vec::new();
        scale_bgra(&src, 2, 2, 8, 1, 1, &mut out);
        assert_eq!(out, [1, 2, 3, 255]);
    }
}
