//! Still pictures of a scene (a background, a name tag the app draws): a raw file the app writes, read once when the
//! scene starts and uploaded once as a texture. There is no image decoder in the engine: the file is the pixels.
//!
//! The file (`KCI1`): the magic `b"KCI1"`, the width and the height (`u32`, little-endian), then width × height × 4
//! bytes of RGBA, straight (not premultiplied) alpha, rows top to bottom, no padding. From 1 × 1 to 7680 × 4320.
//!
//! Only a file of the person's own is read: an absolute path, a regular file opened without following a symbolic link
//! (and without waiting on a pipe), owned by the daemon's user, not writable by its group or by others, and exactly as
//! long as its header says.

use std::fs::File;
use std::io::Read;
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::Path;

use crate::{tr, trf};

/// The first four bytes of a picture file.
pub const MAGIC: &[u8; 4] = b"KCI1";
/// The magic, the width and the height.
pub const HEADER_LEN: usize = 12;
pub const MAX_WIDTH: u32 = 7680;
pub const MAX_HEIGHT: u32 = 4320;

/// A picture as the GPU takes it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Picture {
    pub width: u32,
    pub height: u32,
    /// RGBA rows, top to bottom, with the alpha **premultiplied** (what the GPU filters without dark edges).
    pub rgba: Vec<u8>,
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

/// Opens a picture file under the rules above and reads its header: the file, positioned at its pixels, and its size.
fn open(path: &Path) -> Result<(File, u32, u32), String> {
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
    if meta.len() < HEADER_LEN as u64 || f.read_exact(&mut header).is_err() || &header[..4] != MAGIC {
        return Err(named("The picture {name} is not a Kalango Cast picture (KCI1)"));
    }
    let width = u32::from_le_bytes([header[4], header[5], header[6], header[7]]);
    let height = u32::from_le_bytes([header[8], header[9], header[10], header[11]]);
    if !(1..=MAX_WIDTH).contains(&width) || !(1..=MAX_HEIGHT).contains(&height) {
        return Err(named("The picture {name} must be from 1 × 1 to 7680 × 4320 pixels"));
    }
    if meta.len() != HEADER_LEN as u64 + u64::from(width) * u64::from(height) * 4 {
        return Err(named("The picture {name} is not as long as its size says"));
    }
    Ok((f, width, height))
}

/// Checks a picture file (its rules and its header, not its pixels): its size, or why it cannot be shown.
pub fn check(path: &Path) -> Result<(u32, u32), String> {
    open(path).map(|(_, w, h)| (w, h))
}

/// Reads a picture file whole (checked as [`check`] does), its alpha premultiplied.
pub fn load(path: &Path) -> Result<Picture, String> {
    let (mut f, width, height) = open(path)?;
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
    premultiply(&mut rgba);
    Ok(Picture { width, height, rgba })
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
