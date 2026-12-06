//! The bandwidth test against a real RTMP server (ffmpeg listening on this machine) behind a throttling proxy: what it
//! measures is the uplink's rate, the destinations tested at once share it, and what reached the server is a stream
//! any decoder reads. Never the real network.

#[path = "common/mod.rs"]
mod common;

use std::sync::atomic::AtomicBool;
use std::sync::Arc;
use std::time::{Duration, Instant};

use cast_engine::bandwidth::{self, Options};
use cast_engine::live::Destination;
use common::{assert_decodes, probe, quiet_port, rtmp_server, wait_exit, Bucket, Throttle};

fn dest(name: &str, port: u16, key: &str) -> Destination {
    Destination { name: name.into(), url: format!("rtmp://127.0.0.1:{port}/live"), key: key.into() }
}

fn dir(name: &str) -> std::path::PathBuf {
    let d = std::path::Path::new(env!("CARGO_TARGET_TMPDIR")).join(name);
    let _ = std::fs::remove_dir_all(&d);
    std::fs::create_dir_all(&d).unwrap();
    d
}

/// Through a 4 Mbit/s uplink the test says about 4 Mbit/s, and through a 12 Mbit/s one about 12 (within a sixth: TCP's
/// own bytes and the bucket's grain); the suggestion leaves room; the server got a stream it decodes.
#[test]
fn a_throttled_uplink_is_measured_as_it_is() {
    let d = dir("cast-bandwidth-one");
    for kbps in [4_000u64, 12_000] {
        let port = quiet_port();
        let out = d.join(format!("got-{kbps}.flv"));
        let server = rtmp_server(port, "test-key", &out);
        let proxy = Throttle::start(port, Bucket::new(kbps));
        let stop = Arc::new(AtomicBool::new(false));
        let t0 = Instant::now();
        let r = bandwidth::run(&[dest("Local", proxy.port, "test-key")], Options { seconds: 6.0, ..Options::default() }, &stop);
        let took = t0.elapsed();
        eprintln!("uplink {kbps} kbit/s: {r:?} in {took:?}");
        let one = &r.destinations[0];
        assert_eq!(one.error, None);
        let got = f64::from(one.kbps);
        assert!((got - kbps as f64).abs() < kbps as f64 / 6.0, "measured {got} for an uplink of {kbps}");
        assert!(!one.capped && !one.test_mode);
        assert_eq!(r.total_kbps, one.kbps);
        assert_eq!(r.suggested_kbps, bandwidth::suggest(one.kbps, 1));
        assert!(f64::from(r.suggested_kbps) < got * 0.8, "the suggestion leaves room");
        // on time: the test lasts what it said, a blocked send does not hold it
        assert!(took < Duration::from_secs(9), "{took:?}");
        drop(proxy);
        wait_exit(server);
        let p = probe(&out, "stream=codec_name,width,height");
        assert!(p.contains("h264,320,176"), "{p}");
        assert_decodes(&out);
    }
}

/// Two destinations tested at once through one 6 Mbit/s uplink share it: their sum is the uplink's rate, each about
/// half, and the suggestion is for each of the two.
#[test]
fn destinations_tested_at_once_share_the_uplink() {
    let d = dir("cast-bandwidth-two");
    let bucket = Bucket::new(6_000);
    let (p1, p2) = (quiet_port(), quiet_port());
    let (s1, s2) = (rtmp_server(p1, "a", &d.join("a.flv")), rtmp_server(p2, "b", &d.join("b.flv")));
    let (t1, t2) = (Throttle::start(p1, bucket.clone()), Throttle::start(p2, bucket));
    let stop = Arc::new(AtomicBool::new(false));
    let r = bandwidth::run(&[dest("A", t1.port, "a"), dest("B", t2.port, "b")], Options { seconds: 6.0, ..Options::default() }, &stop);
    eprintln!("{r:?}");
    assert!(r.destinations.iter().all(|x| x.error.is_none()), "{r:?}");
    let total = f64::from(r.total_kbps);
    assert!((total - 6_000.0).abs() < 1_000.0, "the two together carry the uplink: {total}");
    for x in &r.destinations {
        assert!((1_500..=4_500).contains(&x.kbps), "each about half: {x:?}");
    }
    assert_eq!(r.suggested_kbps, bandwidth::suggest(r.total_kbps, 2));
    drop((t1, t2));
    wait_exit(s1);
    wait_exit(s2);
}

/// Nobody listening: the destination says why at once, the others are still tested; a key that is no key is refused
/// before connecting.
#[test]
fn a_destination_that_fails_says_why_and_the_others_go_on() {
    let d = dir("cast-bandwidth-fail");
    let port = quiet_port();
    let server = rtmp_server(port, "ok", &d.join("ok.flv"));
    let nobody = quiet_port();
    let stop = Arc::new(AtomicBool::new(false));
    let t0 = Instant::now();
    let r = bandwidth::run(
        &[dest("Ninguém", nobody, "k"), dest("Ok", port, "ok"), dest("Chave", port, "with space")],
        Options { seconds: 3.0, ..Options::default() },
        &stop,
    );
    eprintln!("{r:?} in {:?}", t0.elapsed());
    assert!(r.destinations[0].error.is_some() && r.destinations[0].kbps == 0);
    assert!(r.destinations[1].error.is_none() && r.destinations[1].kbps > 0, "{r:?}");
    assert!(r.destinations[2].error.as_deref().is_some_and(|e| !e.contains("with space")), "{r:?}");
    assert_eq!(r.total_kbps, r.destinations[1].kbps);
    assert_eq!(r.suggested_kbps, bandwidth::suggest(r.total_kbps, 1), "the suggestion is for the destinations that work");
    wait_exit(server);
}

/// Stopping (the service ending) ends a test at once, even with its sends blocked on a crawling uplink.
#[test]
fn a_test_stops_at_once() {
    let d = dir("cast-bandwidth-stop");
    let port = quiet_port();
    let server = rtmp_server(port, "s", &d.join("s.flv"));
    let proxy = Throttle::start(port, Bucket::new(200));
    let stop = Arc::new(AtomicBool::new(false));
    let s2 = stop.clone();
    let stopper = std::thread::spawn(move || {
        std::thread::sleep(Duration::from_secs(2));
        s2.store(true, std::sync::atomic::Ordering::Release);
        Instant::now()
    });
    let r = bandwidth::run(&[dest("Lento", proxy.port, "s")], Options { seconds: 20.0, ..Options::default() }, &stop);
    let asked = stopper.join().unwrap();
    let late = asked.elapsed();
    eprintln!("{r:?}; ended {late:?} after the stop");
    assert!(late < Duration::from_millis(1800), "ended {late:?} after being stopped");
    drop(proxy);
    wait_exit(server);
}
