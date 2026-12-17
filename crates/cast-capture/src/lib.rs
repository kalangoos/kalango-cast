//! Kalango Cast's capture: the screen through the compositor's `org.gnome.Mutter.ScreenCast` D-Bus API (niri
//! implements it; the KalangoOS shell uses it the same way), whose PipeWire stream is consumed with DMA-BUF and
//! explicit modifiers first (frames stay on the GPU; the fds are handed on, never mapped) and shared memory as the
//! fallback; the cameras PipeWire offers (found in its registry, captured as the screen is); and the sound (desktop
//! and microphone) as PipeWire capture streams.
//!
//! Every timestamp is `CLOCK_MONOTONIC` nanoseconds (see `cast_core::clock`).

pub mod audio;
pub mod cameras;
pub mod clip;
pub mod guard;
pub mod media;
pub mod screencast;
pub mod video;
pub mod viewer;

pub use audio::{app_sounds, audio_devices, device_kind, AppSound, AudioCapture, AudioDevice, AudioSink, AudioTarget};
pub use cameras::{Camera, CameraNode};
pub use screencast::{Monitor, ScreenCast, Sources, Stream, Window};
pub use video::{StreamFormat, VideoCapture, VideoSink};

#[derive(Debug)]
pub struct CaptureError(pub String);

impl std::fmt::Display for CaptureError {
    fn fmt(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for CaptureError {}

impl From<zbus::Error> for CaptureError {
    fn from(e: zbus::Error) -> Self {
        match &e {
            zbus::Error::InputOutput(io) if io.kind() == std::io::ErrorKind::TimedOut => {
                CaptureError(cast_core::tr("The compositor did not answer in time").into())
            }
            _ => CaptureError(format!("D-Bus: {e}")),
        }
    }
}

impl From<pipewire::Error> for CaptureError {
    fn from(e: pipewire::Error) -> Self {
        CaptureError(format!("PipeWire: {e}"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A call the compositor never answered (zbus's method timeout) is said as such; any other D-Bus error as it is.
    #[test]
    fn a_call_that_timed_out_says_the_compositor_did_not_answer() {
        let late = CaptureError::from(zbus::Error::from(std::io::Error::new(std::io::ErrorKind::TimedOut, "timed out")));
        assert_eq!(late.0, cast_core::tr("The compositor did not answer in time"));
        let other = CaptureError::from(zbus::Error::from(std::io::Error::new(std::io::ErrorKind::ConnectionRefused, "refused")));
        assert!(other.0.starts_with("D-Bus: "), "{}", other.0);
    }
}
