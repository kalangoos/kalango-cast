//! The capacity test: how many encoder sessions of a size this machine sustains at a frame rate. Each session encodes
//! synthetic frames as fast as it can, all at the same time; the slowest session's rate is the answer. The frames are
//! sent from the CPU (the real capture path, DMA-BUF, is lighter), so the result is on the safe side.

use std::sync::{Arc, Barrier};
use std::time::Instant;

use cast_core::{fourcc, EncoderKind, ShmFrame, VideoCodec, VideoFrame};

use crate::{open, EncodeError, EncodedFrame, GlContext, Settings};

/// How a size and number of sessions fared against the frame rate.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Verdict {
    /// At least 30 % over the rate.
    Ample,
    /// Holds the rate, without room.
    AtLimit,
    /// Below the rate.
    No,
}

/// The verdict for a session rate measured against the target rate.
pub fn verdict(per_session_fps: f64, target_fps: u32) -> Verdict {
    let target = target_fps as f64;
    if per_session_fps >= target * 1.3 {
        Verdict::Ample
    } else if per_session_fps >= target * 0.98 {
        Verdict::AtLimit
    } else {
        Verdict::No
    }
}

/// Synthetic XRGB frames that change between frames (moving bars), so the encoder does real work.
fn frames(width: u32, height: u32, count: usize) -> Vec<Vec<u8>> {
    let (w, h) = (width as usize, height as usize);
    (0..count)
        .map(|n| {
            let mut buf = vec![0u8; w * h * 4];
            for y in 0..h {
                let row = &mut buf[y * w * 4..(y + 1) * w * 4];
                for x in 0..w {
                    let v = ((x + y + n * 37) % 256) as u8;
                    let band = ((x / 64 + n) % 3) as u8;
                    row[x * 4] = v;
                    row[x * 4 + 1] = v.wrapping_mul(band + 1);
                    row[x * 4 + 2] = 255 - v;
                }
            }
            buf
        })
        .collect()
}

/// Runs `sessions` sessions of `kind` at the same time, each encoding `count` frames of `width`×`height`; returns the
/// slowest session's frames per second.
pub fn measure(kind: EncoderKind, width: u32, height: u32, fps: u32, sessions: u32, count: u32) -> Result<f64, EncodeError> {
    let settings = Settings { codec: VideoCodec::H264, width, height, fps, bitrate_kbps: 0, keyframe_interval_s: 2 };
    let pictures = Arc::new(frames(width, height, 4));
    let start = Arc::new(Barrier::new(sessions as usize));
    let threads: Vec<_> = (0..sessions)
        .map(|_| {
            let (settings, pictures, start) = (settings.clone(), pictures.clone(), start.clone());
            std::thread::spawn(move || -> Result<f64, EncodeError> {
                let opened = (|| {
                    let gl = if kind == EncoderKind::Nvenc { Some(GlContext::new(None)?) } else { None };
                    open(kind, &settings, gl)
                })();
                // every session waits for the others, opened or not (a failed one must not leave them waiting)
                start.wait();
                let mut enc = opened?;
                let mut out = EncodedFrame::default();
                let began = Instant::now();
                for n in 0..count as usize {
                    let data = &pictures[n % pictures.len()];
                    let frame = VideoFrame::Shm(ShmFrame { width, height, stride: width * 4, fourcc: fourcc::XRGB8888, data });
                    enc.encode(&frame, None, n as u64 * 1_000_000_000 / fps.max(1) as u64, &mut out)?;
                }
                Ok(count as f64 / began.elapsed().as_secs_f64().max(1e-6))
            })
        })
        .collect();
    let mut slowest = f64::INFINITY;
    for t in threads {
        let rate = t.join().map_err(|_| EncodeError("an encoder session stopped".into()))??;
        slowest = slowest.min(rate);
    }
    Ok(slowest)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn verdicts_leave_room_before_saying_ample() {
        assert_eq!(verdict(90.0, 60), Verdict::Ample);
        assert_eq!(verdict(70.0, 60), Verdict::AtLimit);
        assert_eq!(verdict(59.0, 60), Verdict::AtLimit);
        assert_eq!(verdict(40.0, 60), Verdict::No);
    }

    /// On the machine's GPU: `cargo test -p cast-encode capacity -- --ignored --nocapture`.
    #[test]
    #[ignore = "needs an NVIDIA GPU"]
    fn nvenc_capacity_on_this_gpu() {
        for sessions in [1, 3, 5] {
            let fps = measure(EncoderKind::Nvenc, 1920, 1080, 60, sessions, 90).unwrap();
            println!("1080p60 × {sessions}: {fps:.0} fps per session → {:?}", verdict(fps, 60));
            assert!(fps > 30.0);
        }
    }

    #[test]
    fn synthetic_frames_change_and_have_the_size() {
        let f = frames(64, 8, 2);
        assert_eq!(f[0].len(), 64 * 8 * 4);
        assert_ne!(f[0], f[1]);
    }
}
