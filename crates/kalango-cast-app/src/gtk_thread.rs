//! The one thread GTK runs on in the tests (it is initialized once per process, on one thread): every page test hands
//! its work to it, one at a time.

use std::ffi::OsString;
use std::path::{Path, PathBuf};

pub(crate) use crate::on_gtk;

/// What a page test changes of the process it shares with the others (the kalango-agente the pages use, the choices
/// kept in Ajustes), its own from its start and put back when it ends, also when it fails: the GTK thread goes on with
/// the next test. A page test that failed used to leave its stand-in kalango-agente and its choices to the tests after
/// it (the real-model Director test then asked the stand-in, and found no chapter), and one that passed left its
/// choices (a page then came back on, as that test had left it, where the next test expected a first start).
pub(crate) struct PageTest {
    dir: PathBuf,
    agente: Option<OsString>,
}

impl PageTest {
    /// A page test named `name`: a folder of its own, emptied, and its own file of choices, with nothing kept in it
    /// (a first start).
    pub(crate) fn new(name: &str) -> PageTest {
        let dir = std::env::temp_dir().join(format!("kalango-cast-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        crate::settings::keep_in(dir.join("ajustes.json"));
        PageTest { dir, agente: std::env::var_os("KALANGO_AGENTE") }
    }

    /// The test's own folder.
    pub(crate) fn dir(&self) -> &Path {
        &self.dir
    }

    /// The pages built from now on use `bin` as the system's kalango-agente.
    pub(crate) fn use_agente(&self, bin: &Path) {
        // SAFETY: the page tests run one at a time on the GTK thread (on_gtk), and set the variable before the page reads
        // it
        unsafe { std::env::set_var("KALANGO_AGENTE", bin) };
    }

    /// The pages built from now on start from the choices kept in the test's file `name` (another one: nothing kept,
    /// a first start; one used before: what was kept there).
    pub(crate) fn choices_in(&self, name: &str) {
        crate::settings::keep_in(self.dir.join(name));
    }
}

impl Drop for PageTest {
    fn drop(&mut self) {
        // SAFETY: as in use_agente
        unsafe {
            match &self.agente {
                Some(v) => std::env::set_var("KALANGO_AGENTE", v),
                None => std::env::remove_var("KALANGO_AGENTE"),
            }
        }
        // the process's own file of choices again (the tests' default)
        crate::settings::keep_in(cast_core::testing::path("ajustes.json"));
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}
