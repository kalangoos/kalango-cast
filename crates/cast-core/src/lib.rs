//! Kalango Cast's shared core: the one media clock every stream is placed on, the types the capture, encode, mux and
//! engine crates exchange, and the UI/log translations (`tr`).

pub mod burned;
pub mod clock;
pub mod fork;
pub mod formats;
pub mod i18n;
pub mod markers;
pub mod picture;
pub mod preview;
pub mod rate;
#[doc(hidden)]
pub mod testing;
pub mod text;
pub mod types;

pub use clock::{monotonic_ns, AudioTimeline, MediaClock, Pauses, Placement};

/// A write past the process's file size limit (`ulimit -f`) then fails with EFBIG, which the writers tell (the recording
/// stops with what to do), instead of SIGXFSZ killing the process without a word (F7). Called first thing in each of
/// our programs that writes recordings.
pub fn no_death_by_file_size() {
    // SAFETY: SIG_IGN for SIGXFSZ, set before any thread starts; ignored signals stay ignored across exec, which is what
    // the programs we start (ffmpeg for an export) get too: their own write fails instead.
    unsafe { libc::signal(libc::SIGXFSZ, libc::SIG_IGN) };
}
pub use formats::{Format, FormatPlaces, FormatSet};
pub use i18n::{tr, trf};
pub use types::*;
