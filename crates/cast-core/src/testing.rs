//! For the tests only: the files of one test process, all under one folder of its own that goes when the process ends,
//! pass or fail (round 36: each run of the tests left 21 folders in the temporary folder).

use std::path::{Path, PathBuf};
use std::sync::OnceLock;

static ROOT: OnceLock<PathBuf> = OnceLock::new();

/// This process's folder for the tests' files (`<temp>/kalango-cast-<pid>`), removed when the process ends.
pub fn root() -> &'static Path {
    ROOT.get_or_init(|| {
        extern "C" fn clean() {
            if let Some(d) = ROOT.get() {
                let _ = std::fs::remove_dir_all(d);
            }
        }
        let d = std::env::temp_dir().join(format!("kalango-cast-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&d);
        // SAFETY: registers a plain function with no arguments, run once at the process's end
        unsafe { libc::atexit(clean) };
        d
    })
}

/// Where a test's file or folder `name` goes, under [`root`] (made by the test, as it wants it).
pub fn path(name: &str) -> PathBuf {
    root().join(name)
}
