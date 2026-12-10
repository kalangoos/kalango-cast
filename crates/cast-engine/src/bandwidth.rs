//! The bandwidth test (the "Transmissão" page's "Testar banda"): how much the connection to each destination carries,
//! measured before going live and without the person's recording. Every destination chosen gets, at the same time (they
//! share the uplink when the live goes out to all of them), a short test publication: a few seconds of a synthetic
//! picture, no sound. What crossed the network is read from the kernel (the bytes the server acknowledged, `TCP_INFO`),
//! never from what was written: a full socket buffer is not bandwidth.
//!
//! Twitch has a test mode (`?bandwidthtest=true` after the key: the stream is received and never shown); the other
//! platforms receive a short test publication (the page says so before the test starts).
//!
//! The picture needs no encoder: every macroblock is `I_PCM`, H.264's way of carrying raw samples, so any decoder
//! reads it and its size is known in advance (384 bytes a macroblock).

use std::net::TcpStream;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use cast_core::{tr, VideoCodec};
use serde::Serialize;

use crate::live::Destination;
use crate::rtmp::{self, Publisher};
use crate::stats::lock;

/// How long a test lasts, by default (the first part is not counted: TCP's start).
pub const DEFAULT_SECONDS: f64 = 6.0;
/// The most a test sends (kbit/s): a connection faster than this is reported as "at least" it.
pub const DEFAULT_CAP_KBPS: u32 = 60_000;
/// The test picture's size in macroblocks (320 × 176): 85 kB a frame.
const W_MBS: u32 = 20;
const H_MBS: u32 = 11;

/// What a test asks.
#[derive(Clone, Copy, Debug)]
pub struct Options {
    pub seconds: f64,
    /// The most it sends, kbit/s.
    pub cap_kbps: u32,
}

impl Default for Options {
    fn default() -> Options {
        Options { seconds: DEFAULT_SECONDS, cap_kbps: DEFAULT_CAP_KBPS }
    }
}

/// What one destination's test found.
#[derive(Clone, Debug, Default, Serialize, PartialEq)]
pub struct DestReport {
    pub name: String,
    /// What the server acknowledged per second once TCP was under way, kbit/s (0 when it failed).
    pub kbps: u32,
    /// The connection's round trip at the end, ms.
    pub rtt_ms: Option<u32>,
    /// The rate held steady over the test (it varied less than a fifth around its mean).
    pub stable: bool,
    /// The platform's own test mode was used (nothing was shown).
    pub test_mode: bool,
    /// The test sent as much as it may: the connection carries at least this.
    pub capped: bool,
    pub error: Option<String>,
}

/// What a test found, all destinations together.
#[derive(Clone, Debug, Default, Serialize, PartialEq)]
pub struct Report {
    pub destinations: Vec<DestReport>,
    /// The destinations' rates summed (they were tested at the same time: what the uplink carried for all of them).
    pub total_kbps: u32,
    /// The video bitrate for each destination that leaves room on this connection (see [`suggest`]).
    pub suggested_kbps: u32,
    pub seconds: f64,
}

/// The key the test publishes with, and whether it is the platform's test mode (Twitch: `?bandwidthtest=true`).
pub fn test_key(target: &rtmp::Target, key: &str) -> (String, bool) {
    let host = target.host.to_ascii_lowercase();
    if host == "twitch.tv" || host.ends_with(".twitch.tv") || host.ends_with(".contribute.live-video.net") {
        let sep = if key.contains('?') { '&' } else { '?' };
        (format!("{key}{sep}bandwidthtest=true"), true)
    } else {
        (key.to_string(), false)
    }
}

/// The video bitrate for each of `destinations` that leaves room on a connection that carried `total_kbps` for all of
/// them at once: three quarters of each one's share, less the sound and the protocol (160 kbit/s), in steps of
/// 100 kbit/s, at least 300.
pub fn suggest(total_kbps: u32, destinations: usize) -> u32 {
    let share = u64::from(total_kbps) * 3 / 4 / destinations.max(1) as u64;
    let video = share.saturating_sub(160) / 100 * 100;
    video.clamp(300, 51_000) as u32
}

/// The rate (kbit/s) and whether it held steady, from samples of (seconds since the start, bytes acknowledged): the
/// first `warmup` seconds are TCP's start and do not count.
pub fn rate_of(samples: &[(f64, u64)], warmup: f64) -> Option<(u32, bool)> {
    let first = samples.iter().position(|(t, _)| *t >= warmup)?;
    let (t0, b0) = samples[first];
    let (t1, b1) = *samples.last()?;
    if t1 - t0 < 0.5 {
        return None;
    }
    let kbps = (b1.saturating_sub(b0)) as f64 * 8.0 / (t1 - t0) / 1000.0;
    // steadiness: the rate of each half second around the mean
    let mut parts = Vec::new();
    let mut at = first;
    while at < samples.len() {
        let (ta, ba) = samples[at];
        let Some(next) = samples[at..].iter().position(|(t, _)| *t >= ta + 0.5).map(|k| at + k) else { break };
        let (tb, bb) = samples[next];
        parts.push((bb.saturating_sub(ba)) as f64 * 8.0 / (tb - ta) / 1000.0);
        at = next;
    }
    let stable = if parts.len() < 2 || kbps <= 0.0 {
        false
    } else {
        let mean = parts.iter().sum::<f64>() / parts.len() as f64;
        let var = parts.iter().map(|p| (p - mean) * (p - mean)).sum::<f64>() / parts.len() as f64;
        var.sqrt() / mean.max(1e-9) < 0.2
    };
    Some((kbps.round() as u32, stable))
}

/// Tests every destination at once (each on a thread of its own) for `opts.seconds`; ends early when `stop` is set.
pub fn run(dests: &[Destination], opts: Options, stop: &Arc<AtomicBool>) -> Report {
    let started = Instant::now();
    let threads: Vec<_> = dests
        .iter()
        .cloned()
        .map(|d| {
            let stop = stop.clone();
            std::thread::Builder::new().name("cast-bandwidth".into()).spawn(move || test_one(&d, opts, &stop))
        })
        .collect();
    let mut out = Vec::new();
    for (t, d) in threads.into_iter().zip(dests) {
        let r = match t {
            Ok(h) => h.join().unwrap_or_else(|_| DestReport { error: Some("the test stopped".into()), ..DestReport::default() }),
            Err(e) => DestReport { error: Some(e.to_string()), ..DestReport::default() },
        };
        out.push(DestReport { name: d.name.clone(), ..r });
    }
    let total = out.iter().map(|r| r.kbps).sum();
    let working = out.iter().filter(|r| r.error.is_none()).count();
    Report {
        suggested_kbps: if total > 0 { suggest(total, working) } else { 0 },
        total_kbps: total,
        destinations: out,
        seconds: started.elapsed().as_secs_f64(),
    }
}

/// One destination's test: connect and publish (the platform's test mode where it has one), send the synthetic picture
/// as fast as the connection takes it (up to `opts.cap_kbps`) for `opts.seconds`, then end the publication.
pub fn test_one(d: &Destination, opts: Options, stop: &Arc<AtomicBool>) -> DestReport {
    let fail = |e: String, test_mode: bool| DestReport {
        name: d.name.clone(),
        test_mode,
        error: Some(crate::live::redact(&e, &d.key)),
        ..DestReport::default()
    };
    let target = match rtmp::parse_url(d.url.trim()) {
        Ok(t) => t,
        Err(e) => return fail(e, false),
    };
    if d.key.is_empty() || d.key.len() > 512 || d.key.chars().any(|c| c.is_control() || c.is_whitespace()) {
        return fail(tr("the stream key is not valid").into(), false);
    }
    let (key, test_mode) = test_key(&target, &d.key);
    let tls = if target.tls {
        match rtmp::system_tls() {
            Ok(c) => Some(c),
            Err(e) => return fail(e, test_mode),
        }
    } else {
        None
    };
    let watch: Mutex<Option<TcpStream>> = Mutex::new(None);
    let mut p = match Publisher::connect_stoppable(&target, &key, Duration::from_secs(5), tls, Some(&watch), Some(&**stop)) {
        Ok(p) => p,
        Err(e) => return fail(rtmp::said(&e), test_mode),
    };
    let Some(sock) = lock(&watch).as_ref().and_then(|s| s.try_clone().ok()) else {
        return fail(tr("the connection was lost").into(), test_mode);
    };
    let opts = Options { seconds: opts.seconds.clamp(2.0, 30.0), cap_kbps: opts.cap_kbps.clamp(500, 1_000_000) };
    // the measure: the kernel's count of acknowledged bytes every 100 ms, on a thread of its own (a send blocked on a
    // slow connection does not stop it); past the end it shuts the connection (a send still blocked ends at once)
    let done = Arc::new(AtomicBool::new(false));
    let finished = Arc::new(AtomicBool::new(false));
    let measure = {
        let (done, finished, stop, sock) = (done.clone(), finished.clone(), stop.clone(), sock.try_clone());
        let seconds = opts.seconds;
        std::thread::Builder::new().name("cast-bandwidth-measure".into()).spawn(move || {
            let mut samples: Vec<(f64, u64)> = Vec::with_capacity((seconds * 10.0) as usize + 4);
            let mut rtt = None;
            let t0 = Instant::now();
            let Ok(sock) = sock else { return (samples, rtt) };
            loop {
                if stop.load(Ordering::Acquire) {
                    // the service is ending: a send blocked on a slow connection ends now
                    done.store(true, Ordering::Release);
                    let _ = sock.shutdown(std::net::Shutdown::Both);
                    return (samples, rtt);
                }
                let t = t0.elapsed().as_secs_f64();
                if let Some(i) = rtmp::tcp_info(&sock) {
                    samples.push((t, i.bytes_acked));
                    rtt = Some(i.rtt_us / 1000);
                }
                if t >= seconds || finished.load(Ordering::Acquire) {
                    done.store(true, Ordering::Release);
                    break;
                }
                std::thread::sleep(Duration::from_millis(100));
            }
            // the sender ends the publication after its current frame; one still blocked after 1.5 s is cut
            let until = Instant::now() + Duration::from_millis(1500);
            while Instant::now() < until && !finished.load(Ordering::Acquire) && !stop.load(Ordering::Acquire) {
                std::thread::sleep(Duration::from_millis(20));
            }
            if !finished.load(Ordering::Acquire) {
                let _ = sock.shutdown(std::net::Shutdown::Both);
            }
            (samples, rtt)
        })
    };
    let sent = send_test_picture(&mut p, &opts, &done, stop);
    // the measure is over (or the test failed): the publication ends, politely when it can
    done.store(true, Ordering::Release);
    if sent.is_ok() && !stop.load(Ordering::Acquire) {
        p.close();
    } else {
        drop(p);
    }
    finished.store(true, Ordering::Release);
    let (samples, rtt) = measure.ok().and_then(|h| h.join().ok()).unwrap_or_default();
    if stop.load(Ordering::Acquire) {
        return fail(tr("the test was stopped").into(), test_mode);
    }
    let warmup = (opts.seconds * 0.25).max(1.0);
    match (rate_of(&samples, warmup), sent) {
        (Some((kbps, stable)), Ok(())) => DestReport {
            name: d.name.clone(),
            kbps,
            rtt_ms: rtt,
            stable,
            test_mode,
            capped: f64::from(kbps) >= f64::from(opts.cap_kbps) * 0.9,
            error: None,
        },
        // the connection broke before the end: what it carried until then is still said, with why it broke
        (r, Err(e)) => DestReport { kbps: r.map_or(0, |(k, _)| k), rtt_ms: rtt, ..fail(e, test_mode) },
        (None, Ok(())) => fail(tr("the kernel did not say what the connection carried").into(), test_mode),
    }
}

/// Sends the test picture as fast as the connection takes it, never above `opts.cap_kbps`, until `done`.
fn send_test_picture(p: &mut Publisher, opts: &Options, done: &AtomicBool, stop: &AtomicBool) -> Result<(), String> {
    let params = ipcm::parameter_sets(W_MBS, H_MBS);
    let avcc = cast_mux::avc::avcc(&params).ok_or_else(|| "avcC".to_string())?;
    let (w, h) = (W_MBS * 16, H_MBS * 16);
    let err = |e: std::io::Error| e.to_string();
    p.metadata(&cast_mux::flv::metadata(w, h, 30.0, f64::from(opts.cap_kbps), false)).map_err(err)?;
    p.video(0, &cast_mux::flv::video_header(&avcc)).map_err(err)?;
    let (mut rbsp, mut annexb, mut sample, mut body) = (Vec::new(), Vec::new(), Vec::new(), Vec::new());
    let t0 = Instant::now();
    let mut sent_bits = 0u64;
    let mut n = 0u32;
    let mut last_ms: Option<u32> = None;
    while !done.load(Ordering::Acquire) && !stop.load(Ordering::Acquire) {
        // the cap: never ahead of what it allows by now
        let allowed = t0.elapsed().as_secs_f64() * f64::from(opts.cap_kbps) * 1000.0;
        if sent_bits as f64 > allowed {
            std::thread::sleep(Duration::from_millis(2));
            continue;
        }
        ipcm::idr_frame(W_MBS, H_MBS, n, &mut rbsp, &mut annexb);
        cast_mux::avc::annexb_to_sample(VideoCodec::H264, &annexb, &mut sample);
        crate::live::video_body_into(&sample, true, &mut body);
        // the time of the frame: when it goes, always after the one before (frames written into an empty socket
        // buffer go within the same millisecond: a server's muxer wants their times to grow)
        let ms = (t0.elapsed().as_millis() as u32).max(last_ms.map_or(0, |l| l + 1));
        last_ms = Some(ms);
        match p.video(ms, &body) {
            Ok(()) => {}
            // the measure cut a send still blocked at the end: that is the end, not a failure
            Err(_) if done.load(Ordering::Acquire) => break,
            Err(e) => return Err(rtmp::said(&e)),
        }
        sent_bits += body.len() as u64 * 8;
        n = n.wrapping_add(1);
    }
    Ok(())
}

/// H.264 pictures made of `I_PCM` macroblocks (the samples as they are): Constrained Baseline, one IDR slice a
/// picture, no encoder needed. Their size is fixed: what a bandwidth test needs.
pub mod ipcm {
    /// Bits into bytes, most significant first.
    struct Bits<'a> {
        out: &'a mut Vec<u8>,
        cur: u8,
        n: u8,
    }

    impl Bits<'_> {
        fn new(out: &mut Vec<u8>) -> Bits<'_> {
            out.clear();
            Bits { out, cur: 0, n: 0 }
        }
        fn u(&mut self, bits: u32, v: u32) {
            for i in (0..bits).rev() {
                self.cur = self.cur << 1 | ((v >> i) & 1) as u8;
                self.n += 1;
                if self.n == 8 {
                    self.out.push(self.cur);
                    (self.cur, self.n) = (0, 0);
                }
            }
        }
        /// Exp-Golomb, unsigned.
        fn ue(&mut self, v: u32) {
            let x = v + 1;
            let len = 32 - x.leading_zeros();
            self.u(len - 1, 0);
            self.u(len, x);
        }
        /// Exp-Golomb, signed.
        fn se(&mut self, v: i32) {
            self.ue(if v > 0 { (2 * v - 1) as u32 } else { (-2 * v) as u32 });
        }
        fn align_zero(&mut self) {
            while self.n != 0 {
                self.u(1, 0);
            }
        }
        /// `rbsp_trailing_bits`: a one, then zeroes to the byte.
        fn trailing(mut self) {
            self.u(1, 1);
            self.align_zero();
        }
    }

    /// A NAL unit with its start code, the emulation prevention bytes put in (no 00 00 0x in the payload).
    fn nal(kind: u8, rbsp: &[u8], out: &mut Vec<u8>) {
        out.extend_from_slice(&[0, 0, 0, 1, 0x60 | kind]);
        let mut zeros = 0;
        for &b in rbsp {
            if zeros >= 2 && b <= 3 {
                out.push(3);
                zeros = 0;
            }
            out.push(b);
            zeros = if b == 0 { zeros + 1 } else { 0 };
        }
    }

    /// The SPS and PPS (Annex B) of a `w_mbs` × `h_mbs` picture.
    pub fn parameter_sets(w_mbs: u32, h_mbs: u32) -> Vec<u8> {
        let (mut out, mut rbsp) = (Vec::new(), Vec::new());
        let mut s = Bits::new(&mut rbsp);
        // profile 66 (Baseline), constraint_set0 and 1 (Constrained Baseline), level 5.1
        s.u(8, 66);
        s.u(8, 0xc0);
        s.u(8, 51);
        s.ue(0); // seq_parameter_set_id
        s.ue(0); // log2_max_frame_num_minus4
        s.ue(2); // pic_order_cnt_type
        s.ue(1); // max_num_ref_frames
        s.u(1, 0); // gaps_in_frame_num_value_allowed_flag
        s.ue(w_mbs - 1);
        s.ue(h_mbs - 1);
        s.u(1, 1); // frame_mbs_only_flag
        s.u(1, 1); // direct_8x8_inference_flag
        s.u(1, 0); // frame_cropping_flag
        s.u(1, 0); // vui_parameters_present_flag
        s.trailing();
        nal(7, &rbsp, &mut out);
        let mut p = Bits::new(&mut rbsp);
        p.ue(0); // pic_parameter_set_id
        p.ue(0); // seq_parameter_set_id
        p.u(1, 0); // entropy_coding_mode_flag (CAVLC)
        p.u(1, 0); // bottom_field_pic_order_in_frame_present_flag
        p.ue(0); // num_slice_groups_minus1
        p.ue(0); // num_ref_idx_l0_default_active_minus1
        p.ue(0); // num_ref_idx_l1_default_active_minus1
        p.u(1, 0); // weighted_pred_flag
        p.u(2, 0); // weighted_bipred_idc
        p.se(0); // pic_init_qp_minus26
        p.se(0); // pic_init_qs_minus26
        p.se(0); // chroma_qp_index_offset
        p.u(1, 1); // deblocking_filter_control_present_flag
        p.u(1, 0); // constrained_intra_pred_flag
        p.u(1, 0); // redundant_pic_cnt_present_flag
        p.trailing();
        nal(8, &rbsp, &mut out);
        out
    }

    /// Picture `n` (Annex B, one IDR slice) into `out`, `rbsp` its scratch (both cleared; reused, a picture costs no
    /// allocation once they grew): a test card whose bands move with `n`. Samples stay in 40..=208: the payload never
    /// holds a byte the emulation prevention would have to touch.
    pub fn idr_frame(w_mbs: u32, h_mbs: u32, n: u32, rbsp: &mut Vec<u8>, out: &mut Vec<u8>) {
        let mut s = Bits::new(rbsp);
        s.ue(0); // first_mb_in_slice
        s.ue(7); // slice_type: I, every slice of the picture
        s.ue(0); // pic_parameter_set_id
        s.u(4, 0); // frame_num
        s.ue(n & 1); // idr_pic_id: two IDR pictures in a row differ
        s.u(1, 0); // no_output_of_prior_pics_flag
        s.u(1, 0); // long_term_reference_flag
        s.se(0); // slice_qp_delta
        s.ue(1); // disable_deblocking_filter_idc: off
        for mb in 0..w_mbs * h_mbs {
            s.ue(25); // mb_type: I_PCM
            s.align_zero();
            let (mx, my) = (mb % w_mbs, mb / w_mbs);
            for y in 0..16u32 {
                for x in 0..16u32 {
                    let band = ((mx * 16 + x + (my * 16 + y) / 2 + n * 4) / 24) % 8;
                    s.out.push(40 + band as u8 * 24);
                }
            }
            s.out.extend_from_slice(&[128u8; 128]);
        }
        s.trailing();
        out.clear();
        nal(5, rbsp, out);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn twitch_gets_its_test_mode_and_others_their_key() {
        let t = rtmp::parse_url("rtmps://live.twitch.tv:443/app").unwrap();
        assert_eq!(test_key(&t, "live_123"), ("live_123?bandwidthtest=true".into(), true));
        assert_eq!(test_key(&t, "live_123?a=b"), ("live_123?a=b&bandwidthtest=true".into(), true));
        let y = rtmp::parse_url("rtmps://a.rtmps.youtube.com:443/live2").unwrap();
        assert_eq!(test_key(&y, "abcd"), ("abcd".into(), false));
        let evil = rtmp::parse_url("rtmp://twitch.tv.example.net/app").unwrap();
        assert!(!test_key(&evil, "k").1, "a host that only starts like Twitch's is not Twitch");
    }

    #[test]
    fn the_suggestion_leaves_room_for_every_destination() {
        assert_eq!(suggest(10_000, 1), 7_300);
        assert_eq!(suggest(10_000, 2), 3_500);
        assert_eq!(suggest(1_000, 3), 300, "never under 300");
        assert_eq!(suggest(0, 0), 300);
        assert_eq!(suggest(1_000_000, 1), 51_000, "never above what the live takes");
    }

    #[test]
    fn the_rate_skips_the_start_and_says_whether_it_held() {
        // 1 MB/s (8000 kbit/s) after a slow first second
        let steady: Vec<(f64, u64)> =
            (0..=60u32).map(|i| (f64::from(i) / 10.0, if i < 10 { u64::from(i) * 1000 } else { 10_000 + u64::from(i - 10) * 100_000 })).collect();
        let (kbps, stable) = rate_of(&steady, 1.0).unwrap();
        assert!((7_900..=8_100).contains(&kbps), "{kbps}");
        assert!(stable);
        // stop and go: the same mean, not steady
        let mut b = 0u64;
        let jerky: Vec<(f64, u64)> = (0..=60u32)
            .map(|i| {
                if (i / 5) % 2 == 0 {
                    b += 200_000;
                }
                (f64::from(i) / 10.0, b)
            })
            .collect();
        assert!(!rate_of(&jerky, 1.0).unwrap().1);
        assert!(rate_of(&steady[..12], 1.0).is_none(), "too short a measure says nothing");
    }

    /// The test picture is valid H.264 that ffmpeg decodes (when ffmpeg is here), of the size it says, and frames of it
    /// cost no allocation once the buffer grew.
    #[test]
    fn the_test_picture_is_h264_any_decoder_reads() {
        let mut stream = ipcm::parameter_sets(W_MBS, H_MBS);
        let (mut rbsp, mut f) = (Vec::new(), Vec::new());
        for n in 0..5 {
            ipcm::idr_frame(W_MBS, H_MBS, n, &mut rbsp, &mut f);
            assert!(f.len() > (W_MBS * H_MBS * 384) as usize);
            stream.extend_from_slice(&f);
        }
        // once its buffers grew, a picture costs no allocation
        let before = crate::counting::allocations();
        for n in 0..50 {
            ipcm::idr_frame(W_MBS, H_MBS, n, &mut rbsp, &mut f);
        }
        assert_eq!(crate::counting::allocations() - before, 0, "allocations in 50 pictures");
        // an AVC configuration comes out of the parameter sets
        assert!(cast_mux::avc::avcc(&ipcm::parameter_sets(W_MBS, H_MBS)).is_some());
        let dir = cast_core::testing::path("cast-ipcm");
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("t.h264");
        std::fs::write(&file, &stream).unwrap();
        match std::process::Command::new("ffprobe")
            .args(["-v", "error", "-count_frames", "-show_entries", "stream=width,height,nb_read_frames", "-of", "csv=p=0"])
            .arg(&file)
            .output()
        {
            Ok(o) => {
                let text = String::from_utf8_lossy(&o.stdout).trim().to_string();
                assert_eq!(text, "320,176,5", "{}", String::from_utf8_lossy(&o.stderr));
                let dec = std::process::Command::new("ffmpeg").args(["-v", "error", "-i"]).arg(&file).args(["-f", "null", "-"]).output().unwrap();
                assert!(dec.status.success() && dec.stderr.is_empty(), "{}", String::from_utf8_lossy(&dec.stderr));
            }
            Err(e) => eprintln!("ffprobe is not here ({e}): the stream's decoding is not checked"),
        }
        let _ = std::fs::remove_dir_all(&dir);
    }
}
