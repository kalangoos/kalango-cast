//! Still pictures of a scene (a background, a name tag the app draws): a raw file the app writes, read once when the
//! scene starts and uploaded once as a texture. There is no image decoder in the engine: the file is the pixels.
//!
//! The file (`KCI1`): the magic `b"KCI1"`, the width and the height (`u32`, little-endian), then width × height × 4
//! bytes of RGBA, straight (not premultiplied) alpha, rows top to bottom, no padding. From 1 × 1 to 7680 × 4320.
//!
//! The captions' picture (`KCC1`) is the same with, after the height, when the words it shows were said (from and to,
//! `u64` CLOCK_MONOTONIC ns, little-endian; both 0: it shows none, and then every pixel must be clear): what may go out is
//! told by that (the engine's `speech`), so it comes in the same file as the words, read with them.
//!
//! Only a file of the person's own is read: an absolute path, a regular file opened without following a symbolic link
//! (and without waiting on a pipe), owned by the daemon's user, not writable by its group or by others, and exactly as
//! long as its header says.

use std::fs::File;
use std::io::Read;
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::Path;

use crate::clock::Spoken;
use crate::{tr, trf};

/// The first four bytes of a picture file.
pub const MAGIC: &[u8; 4] = b"KCI1";
/// The first four bytes of a captions picture's file.
pub const CAPTIONS_MAGIC: &[u8; 4] = b"KCC1";
/// The magic, the width and the height.
pub const HEADER_LEN: usize = 12;
/// …and when its words were said.
pub const CAPTIONS_HEADER_LEN: usize = HEADER_LEN + 16;
pub const MAX_WIDTH: u32 = 7680;
pub const MAX_HEIGHT: u32 = 4320;

/// What a picture says of the words on it.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Words {
    /// It is not the captions'.
    #[default]
    None,
    /// The captions': its words were said then (None: it shows none).
    Captions(Option<Spoken>),
}

/// A picture as the GPU takes it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Picture {
    pub width: u32,
    pub height: u32,
    /// RGBA rows, top to bottom, with the alpha **premultiplied** (what the GPU filters without dark edges).
    pub rgba: Vec<u8>,
    pub words: Words,
}

impl Picture {
    /// A clear picture of the same size (the captions' one, showing no words).
    pub fn cleared(&self) -> Picture {
        Picture::clear(self.width, self.height)
    }

    /// A captions picture that shows nothing.
    pub fn clear(width: u32, height: u32) -> Picture {
        Picture { width, height, rgba: vec![0; width as usize * height as usize * 4], words: Words::Captions(None) }
    }
}

/// The header of a captions picture's file (`width` × `height`), its words said then (None: it shows none).
pub fn captions_header(width: u32, height: u32, spoken: Option<Spoken>) -> Vec<u8> {
    let s = spoken.unwrap_or(Spoken { from_ns: 0, to_ns: 0 });
    let mut out = Vec::with_capacity(CAPTIONS_HEADER_LEN);
    out.extend_from_slice(CAPTIONS_MAGIC);
    out.extend_from_slice(&width.to_le_bytes());
    out.extend_from_slice(&height.to_le_bytes());
    out.extend_from_slice(&s.from_ns.to_le_bytes());
    out.extend_from_slice(&s.to_ns.to_le_bytes());
    out
}

/// The bytes of a picture file of `rgba` (`width` × `height`, straight alpha): what the app writes.
pub fn encode(width: u32, height: u32, rgba: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(HEADER_LEN + rgba.len());
    out.extend_from_slice(MAGIC);
    out.extend_from_slice(&width.to_le_bytes());
    out.extend_from_slice(&height.to_le_bytes());
    out.extend_from_slice(rgba);
    out
}

/// Opens a picture file under the rules above and reads its header: the file, positioned at its pixels, its size and what
/// it says of its words.
fn open(path: &Path) -> Result<(File, u32, u32, Words), String> {
    let name = path.file_name().map_or_else(|| path.display().to_string(), |n| n.to_string_lossy().into_owned());
    let named = |msg: &str| trf(msg, &[("name", name.clone())]);
    if !path.is_absolute() {
        return Err(tr("A picture's path must be absolute").into());
    }
    // the last part is never followed (a link is refused, not read), and a pipe does not hold the start
    let mut f =
        std::fs::OpenOptions::new().read(true).custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_NOCTTY).open(path).map_err(|e| {
            if e.raw_os_error() == Some(libc::ELOOP) {
                named("The picture {name} is a symbolic link: give the file itself")
            } else {
                format!("{}: {e}", named("The picture {name} could not be opened"))
            }
        })?;
    let meta = f.metadata().map_err(|e| format!("{}: {e}", named("The picture {name} could not be opened")))?;
    if !meta.file_type().is_file() {
        return Err(named("The picture {name} is not a regular file"));
    }
    // SAFETY: geteuid has no preconditions and cannot fail.
    if meta.uid() != unsafe { libc::geteuid() } {
        return Err(named("The picture {name} belongs to another user"));
    }
    if meta.mode() & 0o022 != 0 {
        return Err(named("The picture {name} may be changed by others (writable by its group or by everyone)"));
    }
    let mut header = [0u8; HEADER_LEN];
    let known = meta.len() >= HEADER_LEN as u64 && f.read_exact(&mut header).is_ok();
    let captions = known && &header[..4] == CAPTIONS_MAGIC;
    if !captions && (!known || &header[..4] != MAGIC) {
        return Err(named("The picture {name} is not a Kalango Cast picture (KCI1)"));
    }
    let width = u32::from_le_bytes([header[4], header[5], header[6], header[7]]);
    let height = u32::from_le_bytes([header[8], header[9], header[10], header[11]]);
    if !(1..=MAX_WIDTH).contains(&width) || !(1..=MAX_HEIGHT).contains(&height) {
        return Err(named("The picture {name} must be from 1 × 1 to 7680 × 4320 pixels"));
    }
    let header_len = if captions { CAPTIONS_HEADER_LEN } else { HEADER_LEN };
    if meta.len() != header_len as u64 + u64::from(width) * u64::from(height) * 4 {
        return Err(named("The picture {name} is not as long as its size says"));
    }
    let mut words = Words::None;
    if captions {
        let (mut from, mut to) = ([0u8; 8], [0u8; 8]);
        f.read_exact(&mut from).and_then(|()| f.read_exact(&mut to)).map_err(|_| named("The picture {name} is not as long as its size says"))?;
        let s = Spoken { from_ns: u64::from_le_bytes(from), to_ns: u64::from_le_bytes(to) };
        words = Words::Captions(Some(s).filter(|s| s.to_ns > 0));
    }
    Ok((f, width, height, words))
}

/// Checks a picture file (its rules and its header, not its pixels): its size, or why it cannot be shown.
pub fn check(path: &Path) -> Result<(u32, u32), String> {
    open(path).map(|(_, w, h, _)| (w, h))
}

/// Reads a picture file whole (checked as [`check`] does), its alpha premultiplied.
pub fn load(path: &Path) -> Result<Picture, String> {
    let (mut f, width, height, words) = open(path)?;
    let mut rgba = vec![0u8; width as usize * height as usize * 4];
    let short = || {
        let name = path.file_name().map_or_else(|| path.display().to_string(), |n| n.to_string_lossy().into_owned());
        trf("The picture {name} is not as long as its size says", &[("name", name)])
    };
    f.read_exact(&mut rgba).map_err(|_| short())?;
    // nothing past the pixels (a file that grew since it was looked at)
    if f.read(&mut [0u8; 1]).map_err(|_| short())? != 0 {
        return Err(short());
    }
    // captions that do not say when they were said show nothing
    if words == Words::Captions(None) && rgba.iter().skip(3).step_by(4).any(|a| *a != 0) {
        let name = path.file_name().map_or_else(|| path.display().to_string(), |n| n.to_string_lossy().into_owned());
        return Err(trf("The captions in {name} do not say when they were said", &[("name", name)]));
    }
    premultiply(&mut rgba);
    Ok(Picture { width, height, rgba, words })
}

/// Straight alpha to premultiplied, in place (each colour times its alpha, rounded).
pub fn premultiply(rgba: &mut [u8]) {
    for px in rgba.chunks_exact_mut(4) {
        let a = u32::from(px[3]);
        if a == 255 {
            continue;
        }
        for c in &mut px[..3] {
            let x = u32::from(*c) * a + 128;
            *c = ((x + (x >> 8)) >> 8) as u8;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;
    use std::path::PathBuf;

    /// The captions' picture says when its words were said, with its pixels; with no words every pixel must be clear.
    #[test]
    fn a_captions_picture_says_when_its_words_were_said() {
        let p = std::env::temp_dir().join(format!("kalango-cast-kcc-{}.kci", std::process::id()));
        let write = |spoken, px: &[u8]| {
            std::fs::write(&p, [&captions_header(1, 1, spoken)[..], px].concat()).unwrap();
            std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o600)).unwrap();
            load(&p)
        };
        let s = Spoken { from_ns: 7, to_ns: 9 };
        assert_eq!(write(Some(s), &[1, 2, 3, 255]).unwrap().words, Words::Captions(Some(s)));
        assert_eq!(check(&p), Ok((1, 1)));
        assert_eq!(write(None, &[9, 9, 9, 0]).unwrap().words, Words::Captions(None));
        assert!(write(None, &[9, 9, 9, 1]).is_err(), "words nobody says when they were said");
        assert!(write(Some(s), &[1, 2, 3]).is_err(), "cut");
        let _ = std::fs::remove_file(&p);
    }

    /// A folder of the test's own in the temporary folder (never the person's home).
    fn scratch(name: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("kalango-cast-picture-{}-{name}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    fn write(path: &Path, bytes: &[u8], mode: u32) {
        std::fs::write(path, bytes).unwrap();
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode)).unwrap();
    }

    #[test]
    fn a_good_picture_is_read_with_its_alpha_premultiplied() {
        let d = scratch("good");
        let p = d.join("tag.kci");
        // 2 × 1: opaque red, then white at half alpha
        write(&p, &encode(2, 1, &[255, 0, 0, 255, 255, 255, 255, 128]), 0o600);
        assert_eq!(check(&p), Ok((2, 1)));
        let pic = load(&p).unwrap();
        assert_eq!((pic.width, pic.height), (2, 1));
        assert_eq!(pic.rgba, vec![255, 0, 0, 255, 128, 128, 128, 128]);
        // a read-only file of the person's, and one readable by others, are fine: only writing by others is not
        write(&p, &encode(1, 1, &[1, 2, 3, 4]), 0o444);
        assert!(load(&p).is_ok());
        std::fs::remove_dir_all(&d).unwrap();
    }

    #[test]
    fn premultiplying_rounds_and_keeps_the_ends() {
        let mut px = [255, 128, 0, 0, 200, 100, 50, 255, 255, 255, 255, 1, 255, 0, 0, 127];
        premultiply(&mut px);
        assert_eq!(px, [0, 0, 0, 0, 200, 100, 50, 255, 1, 1, 1, 1, 127, 0, 0, 127]);
    }

    #[test]
    fn a_bad_file_is_refused_with_its_reason() {
        let d = scratch("bad");
        let good = encode(2, 2, &[7; 16]);
        let err = |p: &Path| load(p).unwrap_err();
        // a symbolic link to a good picture: refused, not followed
        let target = d.join("real.kci");
        write(&target, &good, 0o600);
        let link = d.join("link.kci");
        std::os::unix::fs::symlink(&target, &link).unwrap();
        assert_eq!(err(&link), trf("The picture {name} is a symbolic link: give the file itself", &[("name", "link.kci".into())]));
        assert!(check(&link).is_err());
        // writable by the group, or by everyone
        for mode in [0o620, 0o602, 0o666] {
            let p = d.join(format!("shared-{mode:o}.kci"));
            write(&p, &good, mode);
            assert_eq!(
                err(&p),
                trf(
                    "The picture {name} may be changed by others (writable by its group or by everyone)",
                    &[("name", format!("shared-{mode:o}.kci"))]
                ),
                "mode {mode:o}"
            );
        }
        // the wrong length: one byte short, one byte over, a header alone
        let length = |n: &str| trf("The picture {name} is not as long as its size says", &[("name", n.into())]);
        let p = d.join("short.kci");
        write(&p, &good[..good.len() - 1], 0o600);
        assert_eq!(err(&p), length("short.kci"));
        let mut over = good.clone();
        over.push(0);
        let p = d.join("long.kci");
        write(&p, &over, 0o600);
        assert_eq!(err(&p), length("long.kci"));
        // too big, or empty, whatever the length
        let size = |n: &str| trf("The picture {name} must be from 1 × 1 to 7680 × 4320 pixels", &[("name", n.into())]);
        for (w, h) in [(7681, 1), (1, 4321), (0, 4), (4, 0), (u32::MAX, u32::MAX)] {
            let p = d.join("huge.kci");
            write(&p, &encode(w, h, &[]), 0o600);
            assert_eq!(err(&p), size("huge.kci"), "{w}×{h}");
        }
        // not ours: no magic, or nothing at all
        let p = d.join("photo.png");
        write(&p, b"\x89PNG\r\n\x1a\n0000", 0o600);
        assert_eq!(err(&p), trf("The picture {name} is not a Kalango Cast picture (KCI1)", &[("name", "photo.png".into())]));
        let p = d.join("empty.kci");
        write(&p, b"", 0o600);
        assert!(err(&p).contains("KCI1"));
        // not a file: a folder, a pipe (refused at once, not waited on)
        assert_eq!(err(&d), trf("The picture {name} is not a regular file", &[("name", d.file_name().unwrap().to_string_lossy().into())]));
        let fifo = d.join("pipe.kci");
        let c = std::ffi::CString::new(fifo.as_os_str().as_encoded_bytes()).unwrap();
        // SAFETY: a valid NUL-terminated path.
        assert_eq!(unsafe { libc::mkfifo(c.as_ptr(), 0o600) }, 0);
        assert_eq!(err(&fifo), trf("The picture {name} is not a regular file", &[("name", "pipe.kci".into())]));
        // a relative path, a file that is not there
        assert_eq!(load(Path::new("tag.kci")).unwrap_err(), tr("A picture's path must be absolute"));
        assert!(err(&d.join("missing.kci")).starts_with(&trf("The picture {name} could not be opened", &[("name", "missing.kci".into())])));
        std::fs::remove_dir_all(&d).unwrap();
    }

    #[test]
    fn a_picture_of_another_user_is_refused() {
        // a system file belongs to root: a file not ours is never read, whatever it holds
        // SAFETY: geteuid has no preconditions.
        if unsafe { libc::geteuid() } == 0 {
            return;
        }
        let theirs = Path::new("/etc/passwd");
        assert_eq!(load(theirs).unwrap_err(), trf("The picture {name} belongs to another user", &[("name", "passwd".into())]));
    }
}
