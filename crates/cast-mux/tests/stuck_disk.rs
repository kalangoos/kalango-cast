//! A disk that does not finish what was written (its syncs never return): a writer given up after a failure is dropped
//! at once (round 32: the drop waited for the disk, and the person was told only after it); its publisher ends on its
//! own when the disk comes back; and past 16 such publishers still waiting no new file is begun, so the threads never
//! pile up. Alone in its own test binary: the count is the process's.

use std::path::Path;
use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};

use cast_core::VideoCodec;
use cast_mux::{avc, Config, VideoTrack, Writer};

const PARAMS: &[u8] =
    &[0, 0, 0, 1, 0x67, 0x64, 0x00, 0x28, 0xac, 0xd9, 0x40, 0x78, 0x02, 0x27, 0xe5, 0x84, 0, 0, 0, 1, 0x68, 0xeb, 0xe3, 0xcb, 0x22, 0xc0];

fn wait_until(what: &str, f: impl Fn() -> bool) {
    let end = Instant::now() + Duration::from_secs(20);
    while !f() {
        assert!(Instant::now() < end, "timed out: {what}");
        std::thread::sleep(Duration::from_millis(5));
    }
}

#[test]
fn a_stuck_disk_never_holds_anyone_and_never_piles_up_threads() {
    let d = Path::new(env!("CARGO_TARGET_TMPDIR")).join("cast-mux-stuck-disk");
    let _ = std::fs::remove_dir_all(&d);
    std::fs::create_dir_all(&d).unwrap();
    let config = Config {
        video: Some(VideoTrack { codec: VideoCodec::H264, width: 640, height: 360, config: avc::avcc(PARAMS).unwrap() }),
        audio: vec![],
        fragment_ns: 2_000_000_000,
        sync: true,
    };
    let mut sample = Vec::new();
    let mut flags: Vec<std::sync::Arc<std::sync::atomic::AtomicBool>> = Vec::new();
    // (a drop that waits for the disk would wait forever here: a watchdog lets the disk come back after 5 s, so such a
    // drop fails the test below instead of hanging it)
    let all: std::sync::Arc<std::sync::Mutex<Vec<std::sync::Arc<std::sync::atomic::AtomicBool>>>> = Default::default();
    {
        let all = all.clone();
        std::thread::spawn(move || loop {
            std::thread::sleep(Duration::from_secs(5));
            for f in all.lock().unwrap().iter() {
                f.store(false, Ordering::Release);
            }
        });
    }
    for k in 0..16 {
        let mut w = Writer::create(&d.join(format!("{k}.mp4")), &config, true).unwrap();
        let stuck = w.stuck_disk();
        stuck.store(true, Ordering::Release);
        all.lock().unwrap().push(stuck.clone());
        // a fragment for its publisher, whose sync never returns
        for (ms, key) in [(0u64, true), (2_100, true)] {
            let au = [&[0u8, 0, 0, 1, if key { 0x65 } else { 0x41 }][..], &[3u8; 40][..]].concat();
            avc::annexb_to_sample(VideoCodec::H264, &au, &mut sample);
            w.write_video(&sample, ms * 1_000_000, key).unwrap();
        }
        let t = Instant::now();
        drop(w);
        assert!(t.elapsed() < Duration::from_millis(100), "the drop waited {:?} for the disk", t.elapsed());
        flags.push(stuck);
    }
    wait_until("16 publishers given up and waiting", || cast_mux::abandoned_publishers() == 16);
    let Err(e) = Writer::create(&d.join("17.mp4"), &config, true) else { panic!("a 17th file begun on a stuck disk") };
    assert!(!e.to_string().is_empty());
    // the disk comes back: each ends on its own, and new files are begun again
    for f in &flags {
        f.store(false, Ordering::Release);
    }
    wait_until("the publishers ended", || cast_mux::abandoned_publishers() == 0);
    Writer::create(&d.join("18.mp4"), &config, true).unwrap().finish().unwrap();
    let _ = std::fs::remove_dir_all(&d);
}
