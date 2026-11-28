//! The live hub against a real RTMP server (ffmpeg listening): two sound tracks mixed into AAC, H.264 frames, and a
//! destination whose server comes up late (it reconnects).

use std::process::{Child, Command, Stdio};
use std::sync::mpsc;
use std::time::{Duration, Instant};

use cast_core::VideoCodec;
use cast_engine::live::{video_body_into, Destination, Live, LiveIn};
use cast_mux::avc;

const PARAMS: &[u8] =
    &[0, 0, 0, 1, 0x67, 0x64, 0x00, 0x28, 0xac, 0xd9, 0x40, 0x78, 0x02, 0x27, 0xe5, 0x84, 0, 0, 0, 1, 0x68, 0xeb, 0xe3, 0xcb, 0x22, 0xc0];

fn free_port() -> u16 {
    std::net::TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port()
}

fn server(port: u16, out: &std::path::Path) -> Child {
    Command::new("ffmpeg")
        .args(["-loglevel", "error", "-listen", "1", "-i", &format!("rtmp://127.0.0.1:{port}/live/test-key"), "-c", "copy", "-f", "flv", "-y"])
        .arg(out)
        .stdin(Stdio::null())
        .spawn()
        .expect("ffmpeg is required (package ffmpeg)")
}

/// Feeds `seconds` of frames (30 a second) and two sound tracks, at the pace of a live.
fn feed(tap: &mpsc::SyncSender<LiveIn>, seconds: u32) {
    tap.send(LiveIn::Header { avcc: avc::avcc(PARAMS).unwrap(), width: 1920, height: 1080, fps: 30, kbps: 6000 }).unwrap();
    let mut sample = Vec::new();
    let mut slot = 0u64;
    for i in 0..seconds * 30 {
        let key = i % 30 == 0;
        let au = [&[0u8, 0, 0, 1, if key { 0x65 } else { 0x41 }][..], &[i as u8; 400][..]].concat();
        avc::annexb_to_sample(VideoCodec::H264, &au, &mut sample);
        let mut body = Vec::new();
        video_body_into(&sample, key, &mut body);
        let _ = tap.try_send(LiveIn::Video { body, pts_ns: u64::from(i) * 1_000_000_000 / 30, key });
        // the sound up to this frame, 20 ms at a time, on both tracks
        while slot * 20 < u64::from(i) * 1000 / 30 {
            for track in 0..2 {
                let pcm: Vec<f32> = (0..960)
                    .flat_map(|k| {
                        let t = (slot * 960 + k) as f32 / 48_000.0;
                        let v = (t * if track == 0 { 440.0 } else { 660.0 } * std::f32::consts::TAU).sin() * 0.2;
                        [v, v]
                    })
                    .collect();
                let _ = tap.try_send(LiveIn::Pcm { track, pts_ns: slot * 20_000_000, pcm });
            }
            slot += 1;
        }
        std::thread::sleep(Duration::from_millis(33));
    }
}

fn wait_exit(mut child: Child) {
    let t0 = Instant::now();
    while child.try_wait().unwrap().is_none() && t0.elapsed() < Duration::from_secs(15) {
        std::thread::sleep(Duration::from_millis(100));
    }
    let _ = child.kill();
    let _ = child.wait();
}

fn streams(path: &std::path::Path) -> String {
    let o =
        Command::new("ffprobe").args(["-v", "error", "-show_entries", "stream=codec_name,channels", "-of", "csv=p=0"]).arg(path).output().unwrap();
    String::from_utf8_lossy(&o.stdout).to_string()
}

#[test]
fn the_live_reaches_its_destination_and_reconnects_when_the_server_comes_late() {
    let dir = std::path::Path::new(env!("CARGO_TARGET_TMPDIR")).join("cast-live");
    std::fs::create_dir_all(&dir).unwrap();
    let out = dir.join("received.flv");
    let _ = std::fs::remove_file(&out);
    let port = free_port();
    let (rv, recycled_video) = mpsc::channel();
    let (rp, _) = mpsc::channel();
    let dest = Destination { name: "Local".into(), url: format!("rtmp://127.0.0.1:{port}/live"), key: "test-key".into() };
    let live = Live::start(vec![dest], 2, rv, rp).unwrap();
    // nobody listens yet: the destination says so and keeps trying
    std::thread::sleep(Duration::from_millis(600));
    let st = live.status();
    assert_eq!(st[0].state, "reconnecting", "{st:?}");
    assert!(st[0].error.is_some());
    let srv = server(port, &out);
    let t0 = Instant::now();
    while live.status()[0].state != "live" && t0.elapsed() < Duration::from_secs(8) {
        std::thread::sleep(Duration::from_millis(100));
    }
    assert_eq!(live.status()[0].state, "live", "it reconnected once the server came");
    feed(&live.tap(), 3);
    std::thread::sleep(Duration::from_millis(300));
    let st = live.status();
    assert!(st[0].sent_bytes > 30 * 400, "{st:?}");
    assert!(st[0].reconnects >= 1);
    let end = live.stop();
    assert_eq!(end[0].state, "stopped");
    wait_exit(srv);
    let s = streams(&out);
    assert!(s.contains("h264"), "streams: {s:?}");
    assert!(s.contains("aac,2"), "one stereo AAC track (the two sounds mixed): {s:?}");
    assert!(recycled_video.try_iter().count() > 30, "the video buffers come back to the recorder");
}
