//! Kalango Cast's shared core: the one media clock every stream is placed on, the types the capture, encode, mux and
//! engine crates exchange, and the UI/log translations (`tr`).

pub mod clock;
pub mod fork;
pub mod i18n;
pub mod markers;
pub mod rate;
#[doc(hidden)]
pub mod testing;
pub mod text;
pub mod types;

pub use clock::{monotonic_ns, AudioTimeline, MediaClock, Pauses, Placement};
pub use i18n::{tr, trf};
pub use types::*;
