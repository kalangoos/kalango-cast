//! Kalango Cast's app: the studio window of the recording engine (`kalango-castd`).

/// Writes a line on stderr and ignores a failure: the terminal the app was started from may be gone (EIO), and that
/// must never panic the app (a recording is being finished).
macro_rules! say {
    ($($arg:tt)*) => {{
        use std::io::Write as _;
        // (the system's errors in plain words: never "os error N")
        let _ = writeln!(std::io::stderr(), "{}", cast_core::text::humane(&format!($($arg)*)));
    }};
}
pub(crate) use say;

mod add_source;
mod after_recording;
mod app;
mod audio;
mod client;
mod control;
mod daemon;
mod first_use;
mod iso;
mod model;
mod motion;
mod performance;
mod planned;
mod recovery;
mod studio;
mod style;
mod ui;

fn main() -> gtk::glib::ExitCode {
    // other programs of the same user must not be able to read this process (the consent secret lives in its memory)
    // SAFETY: prctl with PR_SET_DUMPABLE and a plain integer argument.
    unsafe { libc::prctl(libc::PR_SET_DUMPABLE, 0, 0, 0, 0) };
    app::run()
}
