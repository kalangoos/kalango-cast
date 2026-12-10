//! Cisco's OpenH264 (never in the repository: downloaded on demand) records files that decode (F27: every file it
//! recorded had 0 frames that decoded, "non-existing PPS 1 referenced").
//!
//! Ignored by default; run with
//! `KALANGO_CAST_OPENH264=<libopenh264-2.6.0-linux64.8.so> cargo test -p cast-engine --test openh264 -- --ignored`.
//! With `ffmpeg` on the PATH, the file is also decoded frame by frame.

use cast_core::{fourcc, EncoderKind, ShmFrame, VideoCodec, VideoFrame};
use cast_encode::{EncodedFrame, Settings};
use cast_mux::avc;

/// The H.264 NAL units of an Annex B buffer: (type, the id it names or is: SPS → its id, PPS → its id, slice → the PPS).
fn ids(annexb: &[u8]) -> Vec<(u8, u32)> {
    struct Bits<'a>(&'a [u8], usize);
    impl Bits<'_> {
        fn bit(&mut self) -> u32 {
            let b = self.0.get(self.1 / 8).map_or(0, |b| (b >> (7 - self.1 % 8)) & 1);
            self.1 += 1;
            u32::from(b)
        }
        fn ue(&mut self) -> u32 {
            let mut zeros = 0;
            while self.bit() == 0 && zeros < 32 {
                zeros += 1;
            }
            let mut v = 0;
            for _ in 0..zeros {
                v = v << 1 | self.bit();
            }
            (1 << zeros) - 1 + v
        }
    }
    avc::nal_units(annexb)
        .filter(|n| !n.is_empty())
        .filter_map(|n| {
            let t = n[0] & 0x1f;
            let mut b = Bits(&n[1..], 0);
            match t {
                7 => {
                    b.1 = 24;
                    Some((t, b.ue()))
                }
                8 | 1 | 5 => {
                    if t != 8 {
                        b.ue(); // first_mb_in_slice
                        b.ue(); // slice_type
                    }
                    Some((t, b.ue()))
                }
                _ => None,
            }
        })
        .collect()
}

#[test]
#[ignore = "needs Cisco's OpenH264 2.6.0: set KALANGO_CAST_OPENH264 to it and pass --ignored"]
fn openh264_records_a_file_that_decodes() {
    assert!(std::env::var_os("KALANGO_CAST_OPENH264").is_some(), "set KALANGO_CAST_OPENH264");
    let cap = cast_encode::openh264::probe();
    assert!(cap.available, "{:?}", cap.reason);
    let (w, h, frames) = (320u32, 192u32, 150u64);
    let settings = Settings { codec: VideoCodec::H264, width: w, height: h, fps: 30, bitrate_kbps: 0, keyframe_interval_s: 2 };
    let mut enc = cast_encode::open(EncoderKind::Openh264, &settings, None).expect("OpenH264");
    let described = enc.parameter_sets().to_vec();
    let pps: Vec<u32> = ids(&described).iter().filter(|(t, _)| *t == 8).map(|(_, id)| *id).collect();
    assert!(!pps.is_empty(), "the description has a PPS");
    let dir = cast_core::testing::path("cast-openh264");
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("openh264.mp4");
    let config = avc::codec_config(VideoCodec::H264, &described).expect("avcC");
    let video = cast_mux::VideoTrack { codec: VideoCodec::H264, width: w, height: h, config };
    let mut writer =
        cast_mux::Writer::create(&path, &cast_mux::Config { video: Some(video), audio: vec![], fragment_ns: 2_000_000_000, sync: false }, false)
            .unwrap();
    let mut buf = vec![0u8; (w * h * 4) as usize];
    let (mut out, mut sample) = (EncodedFrame::default(), Vec::new());
    let mut written = 0;
    for n in 0..frames {
        // a moving gradient (some frames change little: P-frames), a keyframe forced every second as the engine does
        for (i, px) in buf.chunks_exact_mut(4).enumerate() {
            let (x, y) = (i as u64 % u64::from(w), i as u64 / u64::from(w));
            px.copy_from_slice(&[((x + n * 3) % 256) as u8, ((y + n) % 256) as u8, ((x ^ y) % 256) as u8, 255]);
        }
        if n % 30 == 0 && n > 0 {
            enc.force_keyframe();
        }
        let frame = VideoFrame::Shm(ShmFrame { width: w, height: h, stride: w * 4, fourcc: fourcc::XRGB8888, data: &buf });
        enc.encode(&frame, None, n * 33_333_333, &mut out).expect("encode");
        if out.data.is_empty() {
            continue;
        }
        for (t, id) in ids(&out.data) {
            // every slice names a PPS of the description; every set in the stream is one of the description's
            if t == 1 || t == 5 {
                assert!(pps.contains(&id), "frame {n}: a slice names PPS {id}, the description has {pps:?}");
            }
        }
        for nal in avc::nal_units(&out.data).filter(|n| matches!(n.first().map(|b| b & 0x1f), Some(7 | 8))) {
            assert!(avc::nal_units(&described).any(|d| d == nal), "frame {n}: a parameter set that is not the description's");
        }
        let key = avc::annexb_to_sample_described(VideoCodec::H264, &out.data, &described, &mut sample) || out.keyframe;
        assert!(n > 0 || key, "the first frame is a keyframe");
        writer.write_video(&sample, n * 33_333_333, key).unwrap();
        written += 1;
    }
    writer.end_at(frames * 33_333_333);
    writer.finish().unwrap();
    assert!(written >= frames - 2, "{written} frames written of {frames}");
    // the file decodes, every frame of it (when ffmpeg is there to say so)
    let decoded = std::process::Command::new("ffmpeg").args(["-v", "error", "-i"]).arg(&path).args(["-map", "0:v:0", "-f", "framemd5", "-"]).output();
    if let Ok(o) = decoded {
        let text = String::from_utf8_lossy(&o.stdout);
        let count = text.lines().filter(|l| !l.starts_with('#')).count() as u64;
        assert!(o.status.success() && o.stderr.is_empty(), "ffmpeg: {}", String::from_utf8_lossy(&o.stderr));
        assert_eq!(count, written, "every frame written decodes");
        eprintln!("OpenH264 {w}×{h}: {written} frames written, {count} decoded");
    }
    let _ = std::fs::remove_dir_all(&dir);
}
