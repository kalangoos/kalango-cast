//! AAC-LC for the live output (RTMP carries AAC, not Opus): GStreamer's `avenc_aac` (FFmpeg's encoder, a system
//! library loaded by GStreamer) in a small pipeline of its own: appsrc (float stereo 48 kHz) ! audioconvert !
//! avenc_aac ! appsink (raw AAC frames). The recording keeps Opus; this runs only while live.

use gstreamer as gst;
use gstreamer::prelude::*;
use gstreamer_app as gst_app;

use crate::EncodeError;

/// Samples per AAC frame.
pub const FRAME: usize = 1024;

pub struct AacEncoder {
    pipeline: gst::Pipeline,
    src: gst_app::AppSrc,
    sink: gst_app::AppSink,
    /// Samples pushed so far (the next buffer's time).
    pushed: u64,
    config: Option<Vec<u8>>,
}

fn err(e: impl std::fmt::Display) -> EncodeError {
    EncodeError(format!("AAC: {e}"))
}

impl AacEncoder {
    /// `bitrate` in bit/s (128000 for stereo speech and music).
    pub fn new(bitrate: i32) -> Result<AacEncoder, EncodeError> {
        gst::init().map_err(err)?;
        let src = gst_app::AppSrc::builder()
            .caps(
                &gst::Caps::builder("audio/x-raw")
                    .field("format", "F32LE")
                    .field("rate", 48_000i32)
                    .field("channels", 2i32)
                    .field("layout", "interleaved")
                    .build(),
            )
            .format(gst::Format::Time)
            .is_live(true)
            .build();
        let convert = gst::ElementFactory::make("audioconvert").build().map_err(err)?;
        let enc = gst::ElementFactory::make("avenc_aac")
            .property("bitrate", bitrate)
            .build()
            .map_err(|_| err("the avenc_aac encoder (gstreamer1.0-libav) is not installed"))?;
        let sink = gst_app::AppSink::builder()
            .caps(&gst::Caps::builder("audio/mpeg").field("mpegversion", 4i32).field("stream-format", "raw").build())
            .sync(false)
            .build();
        let pipeline = gst::Pipeline::new();
        pipeline.add_many([src.upcast_ref(), &convert, &enc, sink.upcast_ref()]).map_err(err)?;
        gst::Element::link_many([src.upcast_ref(), &convert, &enc, sink.upcast_ref()]).map_err(err)?;
        pipeline.set_state(gst::State::Playing).map_err(err)?;
        Ok(AacEncoder { pipeline, src, sink, pushed: 0, config: None })
    }

    /// Interleaved stereo samples at 48 kHz.
    pub fn push(&mut self, pcm: &[f32]) -> Result<(), EncodeError> {
        let frames = (pcm.len() / 2) as u64;
        let mut buf = gst::Buffer::with_size(pcm.len() * 4).map_err(err)?;
        {
            let b = buf.get_mut().ok_or_else(|| err("buffer"))?;
            b.set_pts(gst::ClockTime::from_nseconds(self.pushed * 1_000_000_000 / 48_000));
            b.set_duration(gst::ClockTime::from_nseconds(frames * 1_000_000_000 / 48_000));
            let mut m = b.map_writable().map_err(err)?;
            for (dst, v) in m.chunks_exact_mut(4).zip(pcm) {
                dst.copy_from_slice(&v.to_le_bytes());
            }
        }
        self.pushed += frames;
        self.src.push_buffer(buf).map(|_| ()).map_err(err)
    }

    /// The next encoded frame if one is ready: (raw AAC, pts in ns from the first sample pushed).
    pub fn pull(&mut self) -> Option<(Vec<u8>, u64)> {
        let mut data = Vec::new();
        self.pull_into(&mut data).map(|pts| (data, pts))
    }

    /// [`pull`](Self::pull) into `out` (cleared first; reused, it costs no allocation per frame): the pts.
    pub fn pull_into(&mut self, out: &mut Vec<u8>) -> Option<u64> {
        self.take_into(gst::ClockTime::ZERO, out)
    }

    fn take_into(&mut self, wait: gst::ClockTime, out: &mut Vec<u8>) -> Option<u64> {
        let sample = self.sink.try_pull_sample(wait)?;
        if self.config.is_none() {
            self.config = sample
                .caps()
                .and_then(|c| c.structure(0))
                .and_then(|s| s.get::<gst::Buffer>("codec_data").ok())
                .and_then(|b| b.map_readable().ok().map(|m| m.to_vec()));
        }
        let buf = sample.buffer()?;
        let pts = buf.pts().map(|t| t.nseconds()).unwrap_or(0);
        out.clear();
        out.extend_from_slice(&buf.map_readable().ok()?);
        Some(pts)
    }

    /// The AudioSpecificConfig, known once the first frame came out.
    pub fn config(&self) -> Option<&[u8]> {
        self.config.as_deref()
    }

    /// Ends the stream and gives the frames still inside.
    pub fn finish(&mut self) -> Vec<(Vec<u8>, u64)> {
        let _ = self.src.end_of_stream();
        let mut out = Vec::new();
        let mut data = Vec::new();
        while let Some(pts) = self.take_into(gst::ClockTime::from_mseconds(500), &mut data) {
            out.push((std::mem::take(&mut data), pts));
        }
        let _ = self.pipeline.set_state(gst::State::Null);
        out
    }
}

impl Drop for AacEncoder {
    fn drop(&mut self) {
        let _ = self.pipeline.set_state(gst::State::Null);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// One second of a tone becomes about 47 AAC-LC frames (48000 / 1024) with the 48 kHz stereo LC config.
    #[test]
    fn a_second_of_sound_becomes_aac_frames() {
        let mut enc = AacEncoder::new(128_000).expect("avenc_aac (gstreamer1.0-libav) is installed");
        let mut frames = Vec::new();
        for k in 0..50 {
            let pcm: Vec<f32> = (0..960)
                .flat_map(|i| {
                    let v = (((k * 960 + i) as f32) * 440.0 * std::f32::consts::TAU / 48_000.0).sin() * 0.3;
                    [v, v]
                })
                .collect();
            enc.push(&pcm).unwrap();
            while let Some(f) = enc.pull() {
                frames.push(f);
            }
        }
        frames.extend(enc.finish());
        let config = enc.config().map(<[u8]>::to_vec);
        assert!((44..=49).contains(&frames.len()), "{} frames", frames.len());
        assert!(frames.iter().all(|(f, _)| !f.is_empty() && f.len() < 2048));
        assert!(frames.windows(2).all(|w| w[1].1 > w[0].1), "times go forward");
        // AAC-LC, 48 kHz, stereo (FFmpeg adds the explicit "no SBR" extension after it)
        assert_eq!(config.as_deref().map(|c| &c[..2]), Some(&[0x11, 0x90][..]), "{config:?}");
    }
}
