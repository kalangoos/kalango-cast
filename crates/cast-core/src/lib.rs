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
pub use formats::{Format, FormatPlaces, FormatSet};
pub use i18n::{tr, trf};
pub use types::*;
