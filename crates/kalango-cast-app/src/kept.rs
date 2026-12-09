//! Files that hold what a person may take away (the phones allowed to control the studio, a switch turned off). What is
//! on disk must never give it back: a new version that cannot be written (the disk full, the folder read-only) does not
//! leave the old one standing, it is erased. What reads such a file takes a missing or empty one as "nothing allowed".

use std::io::{self, Write};
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
use std::path::{Path, PathBuf};

/// What was asked to be kept was not (why: for people).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Unkept {
    /// The old version was erased: nothing that was taken away comes back.
    Erased(String),
    /// Nor could the old version be erased: whoever uses it must stop, until it can.
    Stuck(String),
}

fn why(e: &io::Error) -> String {
    cast_core::text::humane(&e.to_string())
}

/// Where a new version of `path` is written before it takes its place.
pub fn beside(path: &Path) -> PathBuf {
    let name = path.file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_default();
    path.with_file_name(format!(".{name}.tmp"))
}

/// Makes what was done to the names in `path`'s folder last through a power cut.
fn settle_folder(path: &Path) -> io::Result<()> {
    match path.parent() {
        Some(dir) => std::fs::File::open(dir)?.sync_all(),
        None => Ok(()),
    }
}

/// Writes a private file (0600, in a folder made 0700 if it is not there, never through a link): whole beside it, on the disk, then in its
/// place, so a failure or a power cut leaves the old one or the new one, never a part.
pub fn write(path: &Path, body: &[u8]) -> io::Result<()> {
    if let Some(dir) = path.parent() {
        std::fs::DirBuilder::new().recursive(true).mode(0o700).create(dir)?;
    }
    let tmp = beside(path);
    let _ = std::fs::remove_file(&tmp);
    let written = (|| {
        let mut f = std::fs::OpenOptions::new().write(true).create_new(true).mode(0o600).custom_flags(libc::O_NOFOLLOW).open(&tmp)?;
        f.write_all(body)?;
        f.sync_all()?;
        std::fs::rename(&tmp, path)
    })();
    if written.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    written.and_then(|()| settle_folder(path))
}

/// A private file's bytes: a regular file, not a link, at most `max` bytes.
pub fn read(path: &Path, max: u64) -> Option<Vec<u8>> {
    let meta = std::fs::symlink_metadata(path).ok()?;
    if !meta.is_file() || meta.len() > max {
        return None;
    }
    std::fs::read(path).ok()
}

/// Erases `path`: removed, or (its folder does not let go of it) emptied.
fn erase(path: &Path) -> io::Result<()> {
    match std::fs::remove_file(path) {
        Ok(()) => settle_folder(path),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(e) => {
            std::fs::OpenOptions::new().write(true).truncate(true).custom_flags(libc::O_NOFOLLOW).open(path).and_then(|f| f.sync_all()).map_err(|_| e)
        }
    }
}

/// [`write`], for what may not survive in its old version: when it cannot be written, the old one is erased.
pub fn keep(path: &Path, body: &[u8]) -> Result<(), Unkept> {
    write(path, body).map_err(|e| match erase(path) {
        Ok(()) => Unkept::Erased(why(&e)),
        Err(_) => Unkept::Stuck(why(&e)),
    })
}

/// Whether the names in `dir` can be changed (a folder not there yet can be made): asked without changing any.
pub fn writable(dir: &Path) -> Result<(), String> {
    use std::os::unix::ffi::OsStrExt;
    let Ok(c) = std::ffi::CString::new(dir.as_os_str().as_bytes()) else { return Err(why(&io::ErrorKind::InvalidInput.into())) };
    // SAFETY: `c` is a NUL-terminated path that lives through the call, which only looks.
    if unsafe { libc::access(c.as_ptr(), libc::W_OK | libc::X_OK) } == 0 {
        return Ok(());
    }
    let e = io::Error::last_os_error();
    if e.kind() == io::ErrorKind::NotFound {
        Ok(())
    } else {
        Err(why(&e))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    pub fn dir(name: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("kalango-cast-kept-{name}-{}", std::process::id()));
        let _ = std::fs::set_permissions(&d, std::fs::Permissions::from_mode(0o700));
        let _ = std::fs::remove_dir_all(&d);
        d
    }

    #[test]
    fn a_file_is_private_and_whole() {
        let d = dir("whole");
        let p = d.join("a.json");
        write(&p, b"one").unwrap();
        keep(&p, b"two").unwrap();
        assert_eq!(read(&p, 10).unwrap(), b"two");
        assert_eq!(std::fs::metadata(&p).unwrap().permissions().mode() & 0o777, 0o600);
        assert_eq!(std::fs::metadata(&d).unwrap().permissions().mode() & 0o777, 0o700);
        assert!(!beside(&p).exists());
        assert!(read(&p, 2).is_none(), "too big");
        // a part left by a crash is not read, and does not get in the way
        std::fs::write(beside(&p), b"half a thi").unwrap();
        assert_eq!(read(&p, 10).unwrap(), b"two");
        keep(&p, b"three").unwrap();
        assert_eq!(read(&p, 10).unwrap(), b"three");
        // a link in its place is not read, and is replaced, never followed
        std::fs::write(d.join("other"), b"other").unwrap();
        std::fs::remove_file(&p).unwrap();
        std::os::unix::fs::symlink(d.join("other"), &p).unwrap();
        assert!(read(&p, 10).is_none());
        keep(&p, b"four").unwrap();
        assert_eq!(std::fs::read(d.join("other")).unwrap(), b"other");
        let _ = std::fs::remove_dir_all(&d);
    }

    /// Whatever keeps the new version from being written, the old one does not survive it, or it is said that it does.
    #[test]
    fn an_old_version_never_survives_a_failed_write_in_silence() {
        // something in the way of the new one
        let d = dir("way");
        let p = d.join("a.json");
        write(&p, b"old").unwrap();
        std::fs::create_dir_all(beside(&p).join("x")).unwrap();
        assert!(matches!(keep(&p, b"new"), Err(Unkept::Erased(_))));
        assert!(!p.exists());
        // (a plain write that fails leaves the old one: for what nothing is taken away from)
        std::fs::write(&p, b"old").unwrap();
        assert!(write(&p, b"new").is_err());
        assert_eq!(std::fs::read(&p).unwrap(), b"old");
        let _ = std::fs::remove_dir_all(&d);
        // SAFETY: geteuid only reads.
        if unsafe { libc::geteuid() } == 0 {
            return eprintln!("root writes anywhere: the read-only folder is not checked");
        }
        // the folder cannot be changed: the old one is emptied instead
        let d = dir("folder");
        let p = d.join("a.json");
        write(&p, b"old").unwrap();
        let mode = |p: &Path, m: u32| std::fs::set_permissions(p, std::fs::Permissions::from_mode(m)).unwrap();
        assert!(writable(&d).is_ok() && writable(&d.join("not yet")).is_ok());
        mode(&d, 0o500);
        assert!(writable(&d).is_err());
        assert!(matches!(keep(&p, b"new"), Err(Unkept::Erased(_))));
        assert_eq!(std::fs::read(&p).unwrap(), b"");
        // nor can the file: it survives, and it is said
        mode(&d, 0o700);
        write(&p, b"old").unwrap();
        mode(&p, 0o400);
        mode(&d, 0o500);
        assert!(matches!(keep(&p, b"new"), Err(Unkept::Stuck(_))));
        assert_eq!(std::fs::read(&p).unwrap(), b"old");
        mode(&d, 0o700);
        let _ = std::fs::remove_dir_all(&d);
    }
}
