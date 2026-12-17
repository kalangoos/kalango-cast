//! The quality governor against a real RTMP server (ffmpeg listening on this machine) behind a throttling proxy whose
//! rate changes while the live runs. Never the real network.
//!
//! The first test closes the loop without a GPU: a stand-in for the live's own encoder makes frames as big as the rung
//! the governor chose says, and the hub, the destination's TCP connection and the governor do the rest; the reaction
//! times are measured. The second records a real scene on the GPU with its own live encoder (skipped without one): the
//! live changes size mid-stream and the server's copy still decodes, while the recording keeps every frame.

#[path = "common/mod.rs"]
mod common;
#[path = "gpu/mod.rs"]
mod gpu;

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc};
use std::time::{Duration, Instant};

use cast_engine::governor::{ladder, Keep, OVERHEAD_KBPS};
use cast_engine::live::{Destination, Live, LiveIn};
use cast_engine::live_encoder::GovShared;
use common::{assert_decodes, probe, quiet_port, rtmp_server, wait_exit, Bucket, Throttle};

fn dir(name: &str) -> std::path::PathBuf {
    let d = std::path::Path::new(env!("CARGO_TARGET_TMPDIR")).join(name);
    let _ = std::fs::remove_dir_all(&d);
    std::fs::create_dir_all(&d).unwrap();
    d
}

/// A stand-in for the live's own encoder: frames of the rung's size (bits a second / frames a second), a keyframe every
/// 2 s and at each change of rung, a header at each change, at the rung's pace, until `stop`.
fn fake_encoder(gov: Arc<GovShared>, tap: mpsc::SyncSender<LiveIn>, stop: Arc<AtomicBool>) -> std::thread::JoinHandle<()> {
    std::thread::spawn(move || {
        let (recycle, back) = mpsc::sync_channel::<Vec<u8>>(64);
        let t0 = Instant::now();
        let (mut seen, mut last_key) = (0u64, None::<u64>);
        let mut next = Duration::ZERO;
        while !stop.load(Ordering::Acquire) {
            let (rung, generation) = gov.target();
            let mut key = false;
            if generation != seen {
                seen = generation;
                key = true;
                // a real SPS/PPS shape for the server's parser (its size does not matter for a copy)
                let params: &[u8] = &[
                    0, 0, 0, 1, 0x67, 0x64, 0x00, 0x28, 0xac, 0xd9, 0x40, 0x78, 0x02, 0x27, 0xe5, 0x84, 0, 0, 0, 1, 0x68, 0xeb, 0xe3, 0xcb, 0x22,
                    0xc0,
                ];
                let avcc = cast_mux::avc::avcc(params).unwrap();
                let _ = tap.try_send(LiveIn::OwnHeader {
                    avcc,
                    width: rung.width,
                    height: rung.height,
                    fps: rung.fps,
                    kbps: rung.kbps,
                    recycle: recycle.clone(),
                });
            }
            let pts = t0.elapsed().as_nanos() as u64;
            key |= last_key.is_none_or(|k| pts >= k + 2_000_000_000);
            if key {
                last_key = Some(pts);
            }
            // a keyframe is three frames' worth, the others share the rest of the second
            let per = u64::from(rung.kbps) * 1000 / 8 / u64::from(rung.fps);
            let size = if key { per * 3 } else { per * 9 / 10 } as usize;
            let mut body = back.try_recv().unwrap_or_default();
            body.clear();
            body.extend_from_slice(&[if key { 0x17 } else { 0x27 }, 1, 0, 0, 0]);
            body.extend_from_slice(&(size as u32).to_be_bytes());
            body.push(if key { 0x65 } else { 0x41 });
            body.resize(size + 10, 0x5a);
            let _ = tap.try_send(LiveIn::OwnVideo { body, pts_ns: pts, key });
            next += Duration::from_nanos(1_000_000_000 / u64::from(rung.fps));
            if let Some(wait) = next.checked_sub(t0.elapsed()) {
                std::thread::sleep(wait);
            }
        }
    })
}

/// The rung in use and the destination's state, every 250 ms, until `secs`: (seconds since `t0`, rung, state line).
fn watch(live: &Live, t0: Instant, until_s: f64, log: &mut Vec<(f64, usize)>) {
    while t0.elapsed().as_secs_f64() < until_s {
        let g = live.governor().unwrap();
        let at = g["at"].as_u64().unwrap() as usize;
        if log.last().is_none_or(|(_, a)| *a != at) {
            log.push((t0.elapsed().as_secs_f64(), at));
        }
        std::thread::sleep(Duration::from_millis(100));
    }
}

/// The uplink falls from 10 to 1,5 Mbit/s mid-live: the governor steps down within 2 s to a rung that fits it, the
/// destination stays on the air (never reconnects), and once the uplink is back it climbs again, one step at a time
/// after the connection held. The times are printed (docs: the governor's measures).
#[test]
fn a_governed_live_follows_a_throttled_uplink() {
    let d = dir("cast-governor-loop");
    let port = quiet_port();
    let out = d.join("got.flv");
    let server = rtmp_server(port, "g", &out);
    let bucket = Bucket::new(10_000);
    let proxy = Throttle::start(port, bucket.clone());
    let rungs = ladder(1280, 720, 30, 4000, Keep::Sharpness);
    let gov = GovShared::new(rungs.clone());
    let (rv, _bv) = mpsc::sync_channel(64);
    let (rp, _bp) = mpsc::sync_channel(64);
    let dest = Destination { name: "Local".into(), url: format!("rtmp://127.0.0.1:{}/live", proxy.port), key: "g".into() };
    let live = Live::start_governed(vec![dest], 0, rv, rp, Some(gov.clone())).unwrap();
    let stop = Arc::new(AtomicBool::new(false));
    let enc = fake_encoder(gov.clone(), live.tap(), stop.clone());
    let t0 = Instant::now();
    let mut log = Vec::new();
    watch(&live, t0, 6.0, &mut log);
    assert_eq!(log.last().map(|l| l.1), Some(0), "a good uplink keeps the top rung: {log:?}");
    assert_eq!(live.status()[0].state, "live");
    // the uplink falls
    bucket.set_kbps(1_500);
    let fell = t0.elapsed().as_secs_f64();
    watch(&live, t0, fell + 12.0, &mut log);
    let first_down = log.iter().find(|(t, a)| *t >= fell && *a > 0).map(|(t, _)| t - fell).expect("it stepped down");
    let at = log.last().unwrap().1;
    let fits = rungs[at].kbps + OVERHEAD_KBPS <= 1_500;
    let st = live.status();
    eprintln!("uplink 10 → 1,5 Mbit/s: first step down after {first_down:.2} s; rungs {log:?}; destination {:?}", st[0]);
    assert!(first_down <= 2.0, "stepped down {first_down:.2} s after the fall: {log:?}");
    assert!(fits, "the rung in use fits the uplink: {:?} {log:?}", rungs[at]);
    assert_eq!(st[0].state, "live", "never off the air: {:?}", st[0]);
    assert_eq!(st[0].reconnects, 0, "never reconnected: {:?}", st[0]);
    // the uplink comes back: one step up after the connection held (10 s)
    bucket.set_kbps(10_000);
    let back = t0.elapsed().as_secs_f64();
    watch(&live, t0, back + 16.0, &mut log);
    let up = log.iter().find(|(t, a)| *t >= back && *a < at).map(|(t, _)| t - back);
    eprintln!("uplink back to 10 Mbit/s: first step up after {up:?} s; rungs {log:?}");
    assert!(up.is_some_and(|u| u <= 13.0), "a step up once the connection held: {log:?}");
    stop.store(true, Ordering::Release);
    enc.join().unwrap();
    let ended = live.stop();
    eprintln!("{ended:?}");
    drop(proxy);
    wait_exit(server);
    // what reached the server is one stream, its timestamps in order (the headers mid-stream did not break it)
    let p = probe(&out, "stream=codec_name");
    assert!(p.contains("h264"), "{p}");
}

/// The video packets `path` holds (counted, not decoded).
fn packets(path: &std::path::Path) -> u64 {
    let o = cast_core::fork::output(
        std::process::Command::new("ffprobe")
            .args(["-v", "error", "-select_streams", "v", "-count_packets", "-show_entries", "stream=nb_read_packets", "-of", "csv=p=0"])
            .arg(path),
    )
    .unwrap();
    String::from_utf8_lossy(&o.stdout).trim().parse().unwrap_or(0)
}

/// A live with no governor sends 2 Mbit/s into a 600 kbit/s uplink: the status says what really went out (the rate the
/// uplink carries, the bytes TCP confirmed), says the network is slower than the live, keeps the delay bounded by
/// leaving frames out from a keyframe on, and counts every frame left out. At the end, what the server got is what the
/// status said: the frames written reached it, and written + left out is every frame fed.
#[test]
fn an_ungoverned_live_on_a_slow_uplink_says_what_went_out() {
    let d = dir("cast-slow-uplink");
    let port = quiet_port();
    let out = d.join("got.flv");
    let server = rtmp_server(port, "s", &out);
    let bucket = Bucket::new(600);
    let proxy = Throttle::start(port, bucket.clone());
    let (rv, _bv) = mpsc::sync_channel(64);
    let (rp, _bp) = mpsc::sync_channel(64);
    let dest = Destination { name: "Lenta".into(), url: format!("rtmp://127.0.0.1:{}/live", proxy.port), key: "s".into() };
    let live = Live::start(vec![dest], 0, rv, rp).unwrap();
    let t0 = Instant::now();
    while live.status()[0].state != "live" && t0.elapsed() < Duration::from_secs(10) {
        std::thread::sleep(Duration::from_millis(50));
    }
    assert_eq!(live.status()[0].state, "live", "{:?}", live.status());
    // 2 Mbit/s of video, 30 frames a second, a keyframe every 2 s, for 20 s
    let tap = live.tap();
    let (fps, kbps, secs) = (30u64, 2000u64, 20u64);
    let feeder = std::thread::spawn(move || {
        let params: &[u8] =
            &[0, 0, 0, 1, 0x67, 0x64, 0x00, 0x28, 0xac, 0xd9, 0x40, 0x78, 0x02, 0x27, 0xe5, 0x84, 0, 0, 0, 1, 0x68, 0xeb, 0xe3, 0xcb, 0x22, 0xc0];
        let avcc = cast_mux::avc::avcc(params).unwrap();
        tap.send(LiveIn::Header { avcc, width: 1280, height: 720, fps: fps as u32, kbps: kbps as u32 }).unwrap();
        let (mut fed, mut refused) = (0u64, 0u64);
        let start = Instant::now();
        for i in 0..fps * secs {
            let key = i % (2 * fps) == 0;
            let size = (kbps * 1000 / 8 / fps) as usize * if key { 3 } else { 9 } / 10;
            let sample = [&(size as u32).to_be_bytes()[..], &[if key { 0x65 } else { 0x41 }], &vec![0x5a; size - 1]].concat();
            let mut body = Vec::new();
            cast_engine::live::video_body_into(&sample, key, &mut body);
            match tap.try_send(LiveIn::Video { body, pts_ns: i * 1_000_000_000 / fps, key }) {
                Ok(()) => fed += 1,
                Err(_) => refused += 1,
            }
            if let Some(wait) = Duration::from_nanos((i + 1) * 1_000_000_000 / fps).checked_sub(start.elapsed()) {
                std::thread::sleep(wait);
            }
        }
        (fed, refused)
    });
    // the status every 250 ms while the frames go in
    let (mut slow_seen, mut warning, mut max_delay, mut rates) = (false, None, 0u32, Vec::new());
    while !feeder.is_finished() {
        let s = live.status()[0].clone();
        slow_seen |= s.slow;
        if s.slow && warning.is_none() {
            warning = s.warning.clone();
        }
        max_delay = max_delay.max(s.delay_ms);
        if t0.elapsed() > Duration::from_secs(6) && s.kbps > 0 {
            rates.push(s.kbps);
        }
        std::thread::sleep(Duration::from_millis(250));
    }
    let (fed, refused) = feeder.join().unwrap();
    // nothing more goes in: the queue empties at the uplink's pace
    let t1 = Instant::now();
    while live.status()[0].delay_ms > 0 && t1.elapsed() < Duration::from_secs(15) {
        std::thread::sleep(Duration::from_millis(250));
    }
    let before_end = live.status()[0].clone();
    let ended = live.stop();
    // the proxy passes on what it still holds; the server ends when it has it all
    let mut last = (0u64, Instant::now());
    while last.1.elapsed() < Duration::from_secs(2) && t1.elapsed() < Duration::from_secs(40) {
        let len = std::fs::metadata(&out).map(|m| m.len()).unwrap_or(0);
        if len != last.0 {
            last = (len, Instant::now());
        }
        std::thread::sleep(Duration::from_millis(200));
    }
    drop(proxy);
    wait_exit(server);
    let got_bytes = std::fs::metadata(&out).map(|m| m.len()).unwrap_or(0);
    let got_frames = packets(&out);
    rates.sort_unstable();
    let median = rates.get(rates.len() / 2).copied().unwrap_or(0);
    let e = &ended[0];
    eprintln!(
        "fed {fed} (refused at the tap {refused}) · written {} · left out {} · server got {got_frames} frames, {got_bytes} bytes · \
         tries {} (last error {:?}) · status said {} bytes · rate median {median} kbit/s (uplink 600) · delay at most {max_delay} ms · warning {warning:?} · \
         before the end {before_end:?}",
        e.frames, e.dropped, e.tries, e.error, e.sent_bytes
    );
    assert!(slow_seen, "the network slower than the live is said");
    assert!(warning.as_deref().is_some_and(|w| w.contains("10 s") || w.contains(" s ")), "in words: {warning:?}");
    assert!(e.dropped > 0, "frames were left out, and counted");
    assert!(max_delay < cast_engine::live::FLUSH_MS + 3000, "the delay stays bounded: {max_delay} ms");
    assert!((450..=750).contains(&median), "the rate said is what the uplink carries: {median} kbit/s ({rates:?})");
    assert_eq!(got_frames, e.frames, "every frame written reached the server");
    assert_eq!(e.frames + e.dropped, fed, "written + left out is every frame fed");
    let ratio = e.sent_bytes as f64 / got_bytes as f64;
    assert!((0.95..=1.08).contains(&ratio), "the bytes said went out are what the server got: {} vs {got_bytes}", e.sent_bytes);
    // (a first connect that failed on a loaded runner is a try, not a reconnection: only one after going live counts)
    assert_eq!(e.reconnects, 0, "never off the air once live: {e:?}");
}

/// A 256 × 256 picture of noise in `d`: what an encoder cannot make small.
fn noise(d: &std::path::Path) -> std::path::PathBuf {
    let mut seed = 0x1234_5678u32;
    let noise: Vec<u8> = (0..256 * 256)
        .flat_map(|_| {
            seed ^= seed << 13;
            seed ^= seed >> 17;
            seed ^= seed << 5;
            let b = seed.to_le_bytes();
            [b[0], b[1], b[2], 255]
        })
        .collect();
    let pic = d.join("noise.kci");
    std::fs::write(&pic, cast_core::picture::encode(256, 256, &noise)).unwrap();
    std::fs::set_permissions(&pic, std::os::unix::fs::PermissionsExt::from_mode(0o600)).unwrap();
    pic
}

/// The captions track goes out with a governed live at every picture of its ladder: the uplink falls step by step, captions
/// are said at each rung the live comes to, and ffmpeg reads all of them in what the server got (its own encoder's video,
/// whose size and frames a second change on the way). The governor may step over a rung that only differs from its
/// neighbours in bitrate (it goes to the best one that fits). By hand, with a virtual microphone in the session's PipeWire:
/// `cargo test -p cast-engine --test governor -- --ignored --nocapture`.
#[test]
#[ignore = "needs a GPU, ffmpeg and a virtual microphone in the session's PipeWire"]
fn captions_go_out_at_every_rung_of_a_governed_live() {
    use cast_core::clock::{monotonic_ns, Spoken};
    use cast_core::{Rect, Source};
    use cast_engine::recorder::{AudioChoice, RecordOptions, Recorder};
    use cast_engine::scene::{Layer, Scene};
    let d = dir("cast-governor-captions");
    let pic = noise(&d);
    let mut o = RecordOptions::new(Source::Image { path: pic.clone() }, d.join("cena.mp4"));
    o.scene = Some(Scene {
        width: 1280,
        height: 720,
        layers: vec![Layer::plain(Source::Image { path: pic }, Rect { x: 0, y: 0, width: 1280, height: 720 })],
    });
    o.fps = 30;
    o.desktop_audio = None;
    o.mic = Some(AudioChoice::Default);
    let rec = Recorder::start(o).expect("a GPU");
    let (port, out) = (quiet_port(), d.join("got.flv"));
    let server = rtmp_server(port, "s", &out);
    let bucket = Bucket::new(20_000);
    let proxy = Throttle::start(port, bucket.clone());
    let view = rec.view();
    let dest = Destination { name: "Local".into(), url: format!("rtmp://127.0.0.1:{}/live", proxy.port), key: "s".into() };
    view.live_start(vec![dest], Some(cast_engine::governor::GovernorAsk { kbps: 4000, keep: Keep::Sharpness })).unwrap();
    std::thread::sleep(Duration::from_secs(4));
    let state = || view.live_governor().unwrap();
    let rungs = state()["rungs"].as_array().unwrap().clone();
    let picture = |r: &serde_json::Value| (r["height"].as_u64().unwrap(), r["fps"].as_u64().unwrap());
    let mut said: Vec<((u64, u64), String)> = Vec::new();
    for (want, rung) in rungs.iter().enumerate() {
        let kbps = rung["kbps"].as_u64().unwrap();
        // what this rung fits in (the one above does not)
        bucket.set_kbps(if want == 0 { 20_000 } else { (kbps + u64::from(OVERHEAD_KBPS)) * 100 / 85 + 40 });
        let t0 = Instant::now();
        while state()["at"].as_u64().unwrap() < want as u64 && t0.elapsed() < Duration::from_secs(40) {
            std::thread::sleep(Duration::from_millis(100));
        }
        // (the live settles at it: what it dropped to get here is gone)
        std::thread::sleep(Duration::from_secs(3));
        for turn in 0..2 {
            let (g, now) = (state(), monotonic_ns());
            let text = format!("degrau {} vez {want}{turn}", g["at"]);
            view.live_caption(&text, false, Spoken { from_ns: now - 600_000_000, to_ns: now - 100_000_000 }).unwrap();
            eprintln!("{text} (asked {want}): {}", g["applied"]);
            said.push((picture(&g["applied"]), text));
            std::thread::sleep(Duration::from_millis(3500));
        }
    }
    std::thread::sleep(Duration::from_secs(3));
    let _ = view.live_stop();
    rec.stop().unwrap();
    drop(proxy);
    wait_exit(server);
    let srt = d.join("live.srt");
    let movie = format!("movie={}[out0+subcc]", out.display());
    let ok = std::process::Command::new("ffmpeg").args(["-v", "error", "-y", "-f", "lavfi", "-i", &movie, "-map", "0:1"]).arg(&srt).status();
    assert!(ok.unwrap().success());
    let text = std::fs::read_to_string(&srt).unwrap().replace("\\h", " ");
    let flat = text.split_whitespace().collect::<Vec<_>>().join(" ");
    eprintln!("{flat}");
    for (_, t) in &said {
        assert!(flat.contains(t.as_str()), "not read: {t} ({flat})");
    }
    for r in &rungs {
        assert!(said.iter().any(|(p, _)| *p == picture(r)), "the live never came to {r}");
    }
}

/// The live's frames came out at the rung's frames a second (the capture's pace gate), and the governor's state says
/// what the encoder made: the GPU test, skipped without a GPU or encoder.
#[test]
fn a_governed_scene_live_changes_size_and_the_server_decodes_it() {
    use cast_core::{Rect, Source};
    use cast_engine::recorder::{RecordOptions, Recorder};
    use cast_engine::scene::{Layer, Scene};
    let d = dir("cast-governor-gpu");
    // (the live has something to step down from)
    let pic = noise(&d);
    let scene = Scene {
        width: 1920,
        height: 1080,
        layers: vec![Layer::plain(Source::Image { path: pic.clone() }, Rect { x: 0, y: 0, width: 1920, height: 1080 })],
    };
    let mut o = RecordOptions::new(Source::Image { path: pic }, d.join("cena.mp4"));
    o.scene = Some(scene);
    o.fps = 30;
    o.desktop_audio = None;
    o.mic = None;
    let rec = match Recorder::start(o) {
        Ok(r) => r,
        Err(e) => return gpu::could_not_start("governor", &e.to_string()),
    };
    let port = quiet_port();
    let out = d.join("got.flv");
    let server = rtmp_server(port, "s", &out);
    let bucket = Bucket::new(20_000);
    let proxy = Throttle::start(port, bucket.clone());
    let view = rec.view();
    let dest = Destination { name: "Local".into(), url: format!("rtmp://127.0.0.1:{}/live", proxy.port), key: "s".into() };
    view.live_start(vec![dest], Some(cast_engine::governor::GovernorAsk { kbps: 6000, keep: Keep::Sharpness })).unwrap();
    std::thread::sleep(Duration::from_secs(4));
    let g = view.live_governor().unwrap();
    eprintln!("governor at the start: {g}");
    // (the recording's session opened and the live's own one did not: skipped only with the GPU full by others)
    if let Some(e) = g["error"].as_str() {
        let _ = view.live_stop();
        let _ = rec.stop();
        let mut server = server;
        let _ = server.kill();
        let _ = server.wait();
        let _ = std::fs::remove_dir_all(&d);
        return gpu::failed_running("governor", e);
    }
    assert!(g["error"].is_null(), "the live's own encoder runs: {g}");
    assert!(g["frames"].as_u64().unwrap() > 60, "frames came from the live's own encoder: {g}");
    // the uplink falls to a trickle: the live steps down to a smaller picture
    let before = rec.status();
    bucket.set_kbps(700);
    let t0 = Instant::now();
    let mut smaller = None;
    while t0.elapsed() < Duration::from_secs(40) {
        let g = view.live_governor().unwrap();
        let h = g["applied"]["height"].as_u64().unwrap_or(1080);
        if h < 1080 {
            smaller = Some((t0.elapsed(), g));
            break;
        }
        std::thread::sleep(Duration::from_millis(200));
    }
    let (took, g) = smaller.expect("the live stepped down to a smaller picture");
    if g["encoder"] == "nvenc" {
        assert_eq!(g["opened"], 1, "the same encoder all along: opening one holds the recording back: {g}");
    }
    eprintln!("a smaller picture {took:?} after the fall: {g}");
    std::thread::sleep(Duration::from_secs(3));
    let st = rec.status();
    // the uplink back, for the server to get what is still on the way (at that trickle, one keyframe of noise takes seconds)
    bucket.set_kbps(20_000);
    std::thread::sleep(Duration::from_secs(4));
    let _ = view.live_stop();
    drop(proxy);
    wait_exit(server);
    let (_, status) = rec.stop().unwrap();
    eprintln!("recording: {} frames, {} dropped", status.frames, status.dropped);
    // while the live steps down the recording goes on. (That no encoder is opened meanwhile, which is what made its frames
    // late, is the `opened` above; a machine busy with other work loses the odd frame with no live at all, 1.7 % of them
    // late at a load of three per core: here, a stall, anything that held the recording for more than a moment.)
    let (frames, lost) = (st.frames - before.frames, st.dropped - before.dropped);
    eprintln!("the recording while the live stepped down: {frames} frames, {lost} lost");
    assert!(frames > 100 && lost * 20 <= frames, "the recording never stalls: {frames} frames, {lost} lost");
    // the server's copy: every frame decodes, and it holds both sizes
    let sizes = probe(&out, "frame=width,height");
    let mut seen: Vec<&str> = sizes.lines().filter(|l| !l.is_empty()).collect();
    seen.dedup();
    eprintln!("sizes the server got, in order: {seen:?}");
    assert!(seen.len() >= 2 && seen[0].starts_with("1920,1080"), "{seen:?}");
    assert_decodes(&out);
    // the recording is the recording's: its own size, every frame
    let rp = probe(&d.join("cena.mp4"), "stream=width,height");
    assert!(rp.contains("1920,1080"), "{rp}");
}

/// What the live's own encoder costs the capture's thread, measured (by hand: `-- --ignored --nocapture measure`): a
/// 1080p60 NVENC recording loop alone, with a steady live encoder beside it, and with the rung (the size, so a new
/// encoder each time) changing every second. The three take turns, so whatever else the machine does falls on all alike.
#[test]
#[ignore = "a measure: it takes the GPU for a minute"]
fn measure_what_the_lives_encoder_costs_the_capture() {
    use cast_core::{EncoderKind, TextureFrame, VideoCodec, VideoFrame};
    use cast_encode::{EncodedFrame, GlContext, Settings};
    use cast_engine::live_encoder::{Feed, FeedRequest};
    const FRAME: Duration = Duration::from_nanos(16_666_667);
    let (w, h) = (1920u32, 1080u32);
    let gl = match GlContext::new(None) {
        Ok(g) => g,
        Err(e) => return eprintln!("no GPU here ({e}): skipped"),
    };
    let mut seed = 0x9e37_79b9u32;
    let rgba: Vec<u8> = (0..w * h)
        .flat_map(|_| {
            seed ^= seed << 13;
            seed ^= seed >> 17;
            seed ^= seed << 5;
            let b = seed.to_le_bytes();
            [b[0], b[1], b[2], 255]
        })
        .collect();
    let tex = gl.picture_texture(w, h, &rgba).unwrap();
    let settings = Settings { codec: VideoCodec::H264, width: w, height: h, fps: 60, bitrate_kbps: 12_000, keyframe_interval_s: 2 };
    let mut enc = match cast_encode::open(EncoderKind::Nvenc, &settings, Some(gl)) {
        Ok(e) => e,
        Err(e) => return eprintln!("no NVENC here ({e}): skipped"),
    };
    let rungs = ladder(w, h, 60, 6000, Keep::Sharpness);
    let mut out = EncodedFrame::default();
    let mut all: [Vec<f64>; 5] = Default::default();
    let mut changes = 0;
    for turn in 0..24 {
        let kind = turn % 3;
        let gov = GovShared::new(rungs.clone());
        let (tap, frames) = mpsc::sync_channel::<LiveIn>(1024);
        let drain = std::thread::spawn(move || frames.into_iter().count());
        let mut feed = (kind > 0).then(|| {
            let request = Arc::new(FeedRequest { gov: gov.clone(), tap: tap.clone(), from_ns: 0 });
            Feed::start(enc.gl().unwrap(), request, vec![EncoderKind::Nvenc], VideoCodec::H264)
        });
        drop(tap);
        let (t0, mut at) = (Instant::now(), 0usize);
        for k in 0..300u32 {
            let due = t0 + FRAME * k;
            if let Some(wait) = due.checked_duration_since(Instant::now()) {
                std::thread::sleep(wait);
            }
            // a size of its own every second: rungs 0 and 4 (1080p, 720p), so every change opens an encoder
            if kind == 2 && k % 60 == 59 {
                let to = if at == 0 { 4 } else { 0 };
                gov.set(to, at);
                at = to;
                changes += 1;
            }
            let began = Instant::now();
            let pts = u64::from(k) * 16_666_667;
            let frame = VideoFrame::Texture(TextureFrame { id: tex, width: w, height: h });
            enc.encode(&frame, None, pts, &mut out).unwrap();
            let input = enc.input_texture().unwrap();
            if let Some(f) = feed.as_mut() {
                f.offer(enc.gl().unwrap(), input, None, pts);
            }
            // apart: the first third of a second of a live (its encoder opens), and the tenth after a change of size
            let part = match kind {
                0 => 0,
                _ if k < 20 => 1,
                1 => 2,
                _ if k % 60 == 59 || k % 60 < 5 => 3,
                _ => 4,
            };
            all[part].push(began.elapsed().as_secs_f64() * 1000.0);
        }
        if let Some(f) = feed.take() {
            f.finish(enc.gl().unwrap());
        }
        drop(gov);
        let _ = drain.join();
    }
    for (name, v) in
        ["the recording alone", "as a live starts", "with a live", "as the live changes size", "between changes"].iter().zip(all.iter_mut())
    {
        v.sort_by(f64::total_cmp);
        let at = |q: f64| v[((v.len() - 1) as f64 * q) as usize];
        let over = v.iter().filter(|t| **t > 16.67).count() as f64 * 100.0 / v.len() as f64;
        eprintln!(
            "{name}: {} frames, p50 {:.2} ms, p99 {:.2} ms, p99.9 {:.2} ms, max {:.2} ms, {over:.1} % over a frame's time",
            v.len(),
            at(0.5),
            at(0.99),
            at(0.999),
            at(1.0)
        );
    }
    eprintln!("{changes} changes of size");
}
