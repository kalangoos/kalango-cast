//! The RTMP publisher against a real RTMP server (ffmpeg listening): the publication is accepted and what the server
//! recorded has our H.264 video and AAC audio.

use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use cast_core::VideoCodec;
use cast_engine::rtmp::{parse_url, Publisher};
use cast_mux::{avc, flv};

const PARAMS: &[u8] =
    &[0, 0, 0, 1, 0x67, 0x64, 0x00, 0x28, 0xac, 0xd9, 0x40, 0x78, 0x02, 0x27, 0xe5, 0x84, 0, 0, 0, 1, 0x68, 0xeb, 0xe3, 0xcb, 0x22, 0xc0];

#[test]
fn a_publication_reaches_an_rtmp_server_with_video_and_audio() {
    assert!(Command::new("ffmpeg").arg("-version").output().is_ok_and(|o| o.status.success()), "ffmpeg is required (package ffmpeg)");
    let port = std::net::TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port();
    let dir = std::path::Path::new(env!("CARGO_TARGET_TMPDIR")).join("cast-rtmp");
    std::fs::create_dir_all(&dir).unwrap();
    let out = dir.join("received.flv");
    let _ = std::fs::remove_file(&out);
    let mut server = Command::new("ffmpeg")
        .args(["-loglevel", "error", "-listen", "1", "-i", &format!("rtmp://127.0.0.1:{port}/live/test-key"), "-c", "copy", "-f", "flv"])
        .arg(&out)
        .stdin(Stdio::null())
        .spawn()
        .unwrap();
    let target = parse_url(&format!("rtmp://127.0.0.1:{port}/live")).unwrap();
    let t0 = Instant::now();
    let mut p = loop {
        match Publisher::connect(&target, "test-key", Duration::from_secs(5)) {
            Ok(p) => break p,
            Err(_) if t0.elapsed() < Duration::from_secs(10) => std::thread::sleep(Duration::from_millis(100)),
            Err(e) => {
                let _ = server.kill();
                panic!("the server did not take the publication: {e}");
            }
        }
    };
    p.metadata(&flv::metadata(1920, 1080, 30.0, 6000.0, true)).unwrap();
    p.video(0, &flv::video_header(&avc::avcc(PARAMS).unwrap())).unwrap();
    // the audio's sequence header goes at the start (AAC-LC 48 kHz stereo is known before the first frame)
    p.audio(0, &flv::audio_header(&flv::aac_lc_config(48_000, 2))).unwrap();
    let mut aac = cast_encode::aac::AacEncoder::new(128_000).unwrap();
    let mut sample = Vec::new();
    for i in 0..60u32 {
        let ms = i * 1000 / 30;
        let key = i % 30 == 0;
        let au = [&[0u8, 0, 0, 1, if key { 0x65 } else { 0x41 }][..], &[i as u8; 500][..]].concat();
        avc::annexb_to_sample(VideoCodec::H264, &au, &mut sample);
        p.video(ms, &flv::video_frame(&sample, key, 0)).unwrap();
        // 1/30 s of sound per frame (1600 samples)
        let pcm: Vec<f32> = (0..1600)
            .flat_map(|k| {
                let v = (((i * 1600 + k) as f32) * 440.0 * std::f32::consts::TAU / 48_000.0).sin() * 0.2;
                [v, v]
            })
            .collect();
        aac.push(&pcm).unwrap();
        while let Some((frame, pts)) = aac.pull() {
            p.audio((pts / 1_000_000) as u32, &flv::audio_frame(&frame)).unwrap();
        }
        // at the pace of a live (30 frames a second)
        std::thread::sleep(Duration::from_millis(33));
    }
    for (frame, pts) in aac.finish() {
        p.audio((pts / 1_000_000) as u32, &flv::audio_frame(&frame)).unwrap();
    }
    p.close();
    // the server ends when the publication does
    let t0 = Instant::now();
    while server.try_wait().unwrap().is_none() && t0.elapsed() < Duration::from_secs(15) {
        std::thread::sleep(Duration::from_millis(100));
    }
    let _ = server.kill();
    let _ = server.wait();
    let probe = Command::new("ffprobe").args(["-v", "error", "-show_entries", "stream=codec_name", "-of", "csv=p=0"]).arg(&out).output().unwrap();
    let streams = String::from_utf8_lossy(&probe.stdout).to_string();
    assert!(streams.contains("h264"), "streams: {streams:?}");
    assert!(streams.contains("aac"), "streams: {streams:?}");
}
