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
    quiet_port()
}

fn server(port: u16, out: &std::path::Path) -> Child {
    let child = cast_core::fork::spawn(
        Command::new("ffmpeg")
            .args(["-loglevel", "error", "-listen", "1", "-i", &format!("rtmp://127.0.0.1:{port}/live/test-key"), "-c", "copy", "-f", "flv", "-y"])
            .arg(out)
            .stdin(Stdio::null()),
    )
    .expect("ffmpeg is required (package ffmpeg)");
    wait_listening(port);
    child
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
    while child.try_wait().unwrap().is_none() && t0.elapsed() < Duration::from_secs(60) {
        std::thread::sleep(Duration::from_millis(100));
    }
    let _ = child.kill();
    let _ = child.wait();
}

fn streams(path: &std::path::Path) -> String {
    let o = cast_core::fork::output(
        Command::new("ffprobe").args(["-v", "error", "-show_entries", "stream=codec_name,channels", "-of", "csv=p=0"]).arg(path),
    )
    .unwrap();
    String::from_utf8_lossy(&o.stdout).to_string()
}

#[test]
fn the_live_reaches_its_destination_and_reconnects_when_the_server_comes_late() {
    let dir = std::path::Path::new(env!("CARGO_TARGET_TMPDIR")).join("cast-live");
    std::fs::create_dir_all(&dir).unwrap();
    let out = dir.join("received.flv");
    let _ = std::fs::remove_file(&out);
    let port = free_port();
    let (rv, recycled_video) = mpsc::sync_channel(64);
    let (rp, _) = mpsc::sync_channel(64);
    let dest = Destination { name: "Local".into(), url: format!("rtmp://127.0.0.1:{port}/live"), key: "test-key".into() };
    let live = Live::start(vec![dest], 2, rv, rp).unwrap();
    // nobody listens yet: the destination says so and keeps trying
    std::thread::sleep(Duration::from_millis(600));
    let st = live.status();
    assert_eq!(st[0].state, "reconnecting", "{st:?}");
    assert!(st[0].error.is_some());
    let srv = server(port, &out);
    let t0 = Instant::now();
    while live.status()[0].state != "live" && t0.elapsed() < Duration::from_secs(60) {
        std::thread::sleep(Duration::from_millis(100));
    }
    assert_eq!(live.status()[0].state, "live", "it reconnected once the server came");
    feed(&live.tap(), 3);
    std::thread::sleep(Duration::from_millis(300));
    let st = live.status();
    assert!(st[0].sent_bytes > 30 * 400, "{st:?}");
    // the connects that failed before the server came are tries, not reconnections: it was never off the air
    assert!(st[0].tries >= 1, "{st:?}");
    assert_eq!(st[0].reconnects, 0, "a failed first connect is not a reconnect: {st:?}");
    let end = live.stop();
    assert_eq!(end[0].state, "stopped");
    wait_exit(srv);
    let s = streams(&out);
    assert!(s.contains("h264"), "streams: {s:?}");
    assert!(s.contains("aac,2"), "one stereo AAC track (the two sounds mixed): {s:?}");
    assert!(recycled_video.try_iter().count() > 30, "the video buffers come back to the recorder");
}

/// A fake RTMP server: shakes hands, then does `then` with the connection.
fn fake_server(then: impl FnOnce(std::net::TcpStream) + Send + 'static) -> u16 {
    use std::io::{Read, Write};
    let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = l.local_addr().unwrap().port();
    std::thread::spawn(move || {
        let Ok((mut c, _)) = l.accept() else { return };
        let mut c0c1 = vec![0u8; 1537];
        if c.read_exact(&mut c0c1).is_err() {
            return;
        }
        let _ = c.write_all(&[3]);
        let _ = c.write_all(&[0u8; 3072]);
        let mut c2 = vec![0u8; 1536];
        if c.read_exact(&mut c2).is_err() {
            return;
        }
        then(c);
    });
    port
}

/// One message on chunk stream 3, split in 128-byte chunks.
fn chunk(kind: u8, payload: &[u8]) -> Vec<u8> {
    let l = (payload.len() as u32).to_be_bytes();
    let mut out = vec![3, 0, 0, 0, l[1], l[2], l[3], kind, 0, 0, 0, 0];
    for (i, part) in payload.chunks(128).enumerate() {
        if i > 0 {
            out.push(0xC3);
        }
        out.extend_from_slice(part);
    }
    out
}

/// The answers that put a publication on the air.
fn on_the_air() -> Vec<u8> {
    use cast_mux::flv::amf0::{encode, Value::*};
    let mut b = chunk(20, &encode(&[String("_result".into()), Number(1.0), Null, Null]));
    b.extend(chunk(20, &encode(&[String("_result".into()), Number(4.0), Null, Number(1.0)])));
    b.extend(chunk(
        20,
        &encode(&[
            String("onStatus".into()),
            Number(0.0),
            Null,
            Object(vec![("level".into(), String("status".into())), ("code".into(), String("NetStream.Publish.Start".into()))]),
        ]),
    ));
    b
}

fn wait_for(live: &Live, state: &str, secs: u64) {
    let t0 = Instant::now();
    while live.status()[0].state != state && t0.elapsed() < Duration::from_secs(secs) {
        std::thread::sleep(Duration::from_millis(50));
    }
    assert_eq!(live.status()[0].state, state, "{:?}", live.status());
}

/// A connection lost on the air is a reconnection (and the connects after it, while nobody answers); the failed
/// first connects before the air were not (see the late server above).
#[test]
fn a_connection_lost_on_the_air_is_a_reconnect() {
    use std::io::{Read, Write};
    // on the air, then the server goes: the connection closes and nobody listens any more
    let port = fake_server(|mut c| {
        let _ = c.write_all(&on_the_air());
        // what the live sends, for a second and a half (the publication, then frames), then the end
        c.set_read_timeout(Some(Duration::from_millis(100))).unwrap();
        let t0 = Instant::now();
        let mut b = [0u8; 65536];
        while t0.elapsed() < Duration::from_millis(1500) {
            if c.read(&mut b).is_ok_and(|n| n == 0) {
                break;
            }
        }
    });
    let (rv, _keep_v) = mpsc::sync_channel(64);
    let (rp, _keep_p) = mpsc::sync_channel(64);
    let dest = Destination { name: "Cai".into(), url: format!("rtmp://127.0.0.1:{port}/live"), key: "k".into() };
    let live = Live::start(vec![dest], 0, rv, rp).unwrap();
    wait_for(&live, "live", 10);
    assert_eq!(live.status()[0].reconnects, 0);
    let feeder = {
        let tap = live.tap();
        std::thread::spawn(move || feed(&tap, 3))
    };
    wait_for(&live, "reconnecting", 10);
    assert!(live.status()[0].reconnects >= 1, "lost on the air, counted as it is said: {:?}", live.status());
    // nobody listens any more: the connects after the air fail, each a try and a reconnection
    let t0 = Instant::now();
    while live.status()[0].tries < 2 && t0.elapsed() < Duration::from_secs(10) {
        std::thread::sleep(Duration::from_millis(50));
    }
    let end = live.stop();
    let _ = feeder.join();
    let st = &end[0];
    assert!(st.tries >= 2, "the connects after the air are tries: {st:?}");
    assert_eq!(st.reconnects, st.tries + 1, "the loss on the air and every failed connect after it: {st:?}");
}

/// A server that reads very slowly (but always a little): ending the live does not wait for it.
#[test]
fn a_slow_server_never_holds_the_end_of_the_live() {
    use std::io::{Read, Write};
    let port = fake_server(|mut c| {
        let _ = c.write_all(&on_the_air());
        let mut b = [0u8; 1024];
        while c.read(&mut b).is_ok_and(|n| n > 0) {
            std::thread::sleep(Duration::from_millis(500));
        }
    });
    let (rv, _keep_v) = mpsc::sync_channel(64);
    let (rp, _keep_p) = mpsc::sync_channel(64);
    let dest = Destination { name: "Lenta".into(), url: format!("rtmp://127.0.0.1:{port}/live"), key: "k-123".into() };
    let live = Live::start(vec![dest], 0, rv, rp).unwrap();
    wait_for(&live, "live", 10);
    let tap = live.tap();
    let _ = tap.try_send(LiveIn::Header { avcc: avc::avcc(PARAMS).unwrap(), width: 1920, height: 1080, fps: 30, kbps: 6000 });
    // far more than the socket's buffers hold: the destination's send blocks on the server
    for i in 0..400u64 {
        let mut body = Vec::new();
        video_body_into(&vec![i as u8; 100_000], i % 30 == 0, &mut body);
        let _ = tap.try_send(LiveIn::Video { body, pts_ns: i * 33_000_000, key: i % 30 == 0 });
    }
    std::thread::sleep(Duration::from_millis(1500));
    let t0 = Instant::now();
    let end = live.stop();
    assert!(t0.elapsed() < Duration::from_secs(3), "the end of the live waited {:?}", t0.elapsed());
    assert_eq!(end[0].state, "stopped");
}

/// A server that only sends control messages after the handshake: the connect gives up in time, and ending the live
/// meanwhile is immediate.
#[test]
fn a_server_that_never_answers_is_given_up_on() {
    use std::io::Write;
    let spam = |mut c: std::net::TcpStream| {
        // Window Acknowledgement Size, again and again, never an answer
        while c.write_all(&chunk(5, &2_500_000u32.to_be_bytes())).is_ok() {
            std::thread::sleep(Duration::from_millis(100));
        }
    };
    let port = fake_server(spam);
    let target = cast_engine::rtmp::parse_url(&format!("rtmp://127.0.0.1:{port}/live")).unwrap();
    let t0 = Instant::now();
    let e = cast_engine::rtmp::Publisher::connect(&target, "k", Duration::from_secs(1)).err().expect("given up on");
    assert!(t0.elapsed() < Duration::from_secs(5), "{:?}: {e}", t0.elapsed());
    let port = fake_server(spam);
    let (rv, _keep_v) = mpsc::sync_channel(64);
    let (rp, _keep_p) = mpsc::sync_channel(64);
    let live =
        Live::start(vec![Destination { name: "Muda".into(), url: format!("rtmp://127.0.0.1:{port}/live"), key: "k".into() }], 0, rv, rp).unwrap();
    std::thread::sleep(Duration::from_secs(1));
    assert_eq!(live.status()[0].state, "connecting");
    let t0 = Instant::now();
    live.stop();
    assert!(t0.elapsed() < Duration::from_secs(3), "the end of the live waited {:?}", t0.elapsed());
}

/// A server that drips its handshake one byte at a time: the connect gives up at its deadline, and ending the live
/// meanwhile returns at once.
#[test]
fn a_dripping_handshake_is_given_up_on() {
    use std::io::{Read, Write};
    let drip = || {
        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = l.local_addr().unwrap().port();
        std::thread::spawn(move || {
            for c in l.incoming().flatten().take(4) {
                std::thread::spawn(move || {
                    let mut c = c;
                    let mut b = [0u8; 64];
                    let _ = c.read(&mut b);
                    for _ in 0..200 {
                        if c.write_all(&[3]).is_err() {
                            return;
                        }
                        std::thread::sleep(Duration::from_millis(200));
                    }
                });
            }
        });
        port
    };
    let port = drip();
    let target = cast_engine::rtmp::parse_url(&format!("rtmp://127.0.0.1:{port}/live")).unwrap();
    let t0 = Instant::now();
    assert!(cast_engine::rtmp::Publisher::connect(&target, "k", Duration::from_secs(1)).is_err());
    assert!(t0.elapsed() < Duration::from_secs(5), "the connect took {:?}", t0.elapsed());
    let port = drip();
    let (rv, _keep_v) = mpsc::sync_channel(64);
    let (rp, _keep_p) = mpsc::sync_channel(64);
    let live =
        Live::start(vec![Destination { name: "Gotas".into(), url: format!("rtmp://127.0.0.1:{port}/live"), key: "k".into() }], 0, rv, rp).unwrap();
    std::thread::sleep(Duration::from_millis(800));
    let t0 = Instant::now();
    live.stop();
    assert!(t0.elapsed() < cast_engine::live::STOP_WAIT + Duration::from_secs(1), "the end of the live waited {:?}", t0.elapsed());
}

/// Nobody listens: the tries follow the growing wait (1, 2, 4 s…), never a storm of reconnections.
#[test]
fn reconnections_wait_longer_each_time() {
    let port = free_port();
    let (rv, _keep_v) = mpsc::sync_channel(64);
    let (rp, _keep_p) = mpsc::sync_channel(64);
    let live =
        Live::start(vec![Destination { name: "Fechado".into(), url: format!("rtmp://127.0.0.1:{port}/live"), key: "k".into() }], 0, rv, rp).unwrap();
    std::thread::sleep(Duration::from_millis(4500));
    let st = live.status()[0].clone();
    let tries = st.tries;
    live.stop();
    assert_eq!(st.reconnects, 0, "never on the air, never a reconnection: {st:?}");
    assert!((2..=4).contains(&tries), "{tries} tries in 4.5 s (1 + 2 s waits)");
    // a network that does not answer is not a refused key: it goes on trying
    assert_eq!(st.state, "reconnecting", "{st:?}");
}

/// A server that answers the publication with an error that repeats the stream key: the key never reaches the status.
#[test]
fn the_key_never_reaches_the_status() {
    use cast_mux::flv::amf0::{encode, Value::*};
    use std::io::Write;
    let key = "live_123456789_SECRETKEYabcdefghij";
    let port = fake_server(move |mut c| {
        let mut b = chunk(20, &encode(&[String("_result".into()), Number(1.0), Null, Null]));
        b.extend(chunk(20, &encode(&[String("_result".into()), Number(4.0), Null, Number(1.0)])));
        // the key starts just before the 300th character: cut before the key is taken out, a piece of it would show
        let filler = "x".repeat(255);
        b.extend(chunk(
            20,
            &encode(&[
                String("onStatus".into()),
                Number(0.0),
                Null,
                Object(vec![
                    ("level".into(), String("error".into())),
                    ("code".into(), String("NetStream.Publish.BadName".into())),
                    ("description".into(), String(format!("{filler} stream {key} is not allowed"))),
                ]),
            ]),
        ));
        let _ = c.write_all(&b);
        std::thread::sleep(Duration::from_secs(2));
    });
    let (rv, _keep_v) = mpsc::sync_channel(64);
    let (rp, _keep_p) = mpsc::sync_channel(64);
    let live =
        Live::start(vec![Destination { name: "Eco".into(), url: format!("rtmp://127.0.0.1:{port}/live"), key: key.into() }], 0, rv, rp).unwrap();
    let t0 = Instant::now();
    while live.status()[0].error.is_none() && t0.elapsed() < Duration::from_secs(5) {
        std::thread::sleep(Duration::from_millis(50));
    }
    let st = live.status();
    live.stop();
    let shown = format!("{st:?}");
    assert!(st[0].error.is_some(), "{shown}");
    for i in 0..=key.len() - 8 {
        assert!(!shown.contains(&key[i..i + 8]), "a piece of the key in the status: {shown}");
    }
}

/// The server's side of the RTMP handshake on `c` (false: the client went away).
fn handshake(c: &mut std::net::TcpStream) -> bool {
    use std::io::{Read, Write};
    let mut c0c1 = vec![0u8; 1537];
    if c.read_exact(&mut c0c1).is_err() || c.write_all(&[3]).is_err() || c.write_all(&[0u8; 3072]).is_err() {
        return false;
    }
    c.read_exact(&mut vec![0u8; 1536]).is_ok()
}

/// A server that takes the handshake and hangs up after the `connect` (what a service does with a wrong stream key,
/// as the lab's rtmpreject.py): the destination stops after three tries in a row and says the key was refused, instead
/// of trying again forever; a server that answers the publication with an error stops it at once.
#[test]
fn a_refused_key_stops_the_tries() {
    use cast_mux::flv::amf0::{encode, Value::*};
    use std::io::{Read, Write};
    let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = l.local_addr().unwrap().port();
    let (seen, connections) = mpsc::channel();
    std::thread::spawn(move || {
        for mut c in l.incoming().flatten().take(6) {
            if handshake(&mut c) {
                // the connect, then the end
                c.set_read_timeout(Some(Duration::from_millis(500))).unwrap();
                let _ = c.read(&mut [0u8; 4096]);
                let _ = seen.send(());
            }
        }
    });
    let (rv, _keep_v) = mpsc::sync_channel(64);
    let (rp, _keep_p) = mpsc::sync_channel(64);
    let live =
        Live::start(vec![Destination { name: "Errada".into(), url: format!("rtmp://127.0.0.1:{port}/live"), key: "k".into() }], 0, rv, rp).unwrap();
    wait_for(&live, "stopped", 15);
    let st = live.status()[0].clone();
    live.stop();
    let refused = cast_core::trf(
        "key refused: the server closed the connection {n} times before taking the stream (check the stream key)",
        &[("n", "3".into())],
    );
    assert_eq!(st.error.as_deref(), Some(refused.as_str()), "{st:?}");
    assert_eq!(connections.try_iter().count(), 3, "three tries, then no more");
    assert_eq!(st.tries, 2, "two of them again: {st:?}");
    assert_eq!(st.reconnects, 0, "never on the air: {st:?}");
    // an error answer to the publication: stopped at once, in the server's words
    let port = fake_server(|mut c| {
        let mut b = chunk(20, &encode(&[String("_result".into()), Number(1.0), Null, Null]));
        b.extend(chunk(20, &encode(&[String("_result".into()), Number(4.0), Null, Number(1.0)])));
        let status = Object(vec![
            ("level".into(), String("error".into())),
            ("code".into(), String("NetStream.Publish.BadName".into())),
            ("description".into(), String("bad key".into())),
        ]);
        b.extend(chunk(20, &encode(&[String("onStatus".into()), Number(0.0), Null, status])));
        let _ = c.write_all(&b);
        std::thread::sleep(Duration::from_secs(2));
    });
    let (rv, _keep_v) = mpsc::sync_channel(64);
    let (rp, _keep_p) = mpsc::sync_channel(64);
    let live =
        Live::start(vec![Destination { name: "Errada".into(), url: format!("rtmp://127.0.0.1:{port}/live"), key: "k".into() }], 0, rv, rp).unwrap();
    wait_for(&live, "stopped", 5);
    let st = live.status()[0].clone();
    live.stop();
    let refused = cast_core::tr("key refused: the server refused the stream (check the stream key)");
    let error = st.error.clone().unwrap_or_default();
    assert!(error.starts_with(refused) && error.contains("NetStream.Publish.BadName"), "{st:?}");
    assert_eq!(st.reconnects, 0, "at once: {st:?}");
}

/// A connect whose TCP connection is made after the live ended does not go on with it: it gives up at once and closes
/// the connection (the server sees its end).
#[test]
fn a_connect_made_after_the_end_does_not_go_on() {
    use std::io::Read;
    let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = l.local_addr().unwrap().port();
    let target = cast_engine::rtmp::parse_url(&format!("rtmp://127.0.0.1:{port}/live")).unwrap();
    let stop = std::sync::atomic::AtomicBool::new(true);
    let t0 = Instant::now();
    let e = cast_engine::rtmp::Publisher::connect_stoppable(&target, "k", Duration::from_secs(2), None, None, Some(&stop))
        .err()
        .expect("it does not go on");
    assert!(t0.elapsed() < Duration::from_millis(500), "at once, not after the handshake's wait: {:?}", t0.elapsed());
    assert_eq!(e.kind(), std::io::ErrorKind::Interrupted);
    let (mut c, _) = l.accept().unwrap();
    c.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
    assert!(matches!(c.read(&mut [0u8; 16]), Ok(0)), "the connection was closed, nothing was sent");
}

/// The socket of an attempt that failed goes at once: the server sees the end then, not at the next try (a second or
/// more later).
#[test]
fn a_failed_attempt_lets_go_of_its_socket_at_once() {
    use std::io::Read;
    let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = l.local_addr().unwrap().port();
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || {
        let Ok((mut c, _)) = l.accept() else { return };
        let mut c0c1 = vec![0u8; 1537];
        if c.read_exact(&mut c0c1).is_err() {
            return;
        }
        // the server hangs up its side: the handshake fails on ours at once
        let _ = c.shutdown(std::net::Shutdown::Write);
        let t0 = Instant::now();
        c.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        let closed = matches!(c.read(&mut [0u8; 16]), Ok(0) | Err(_));
        let _ = tx.send((closed, t0.elapsed()));
    });
    let (rv, _keep_v) = mpsc::sync_channel(64);
    let (rp, _keep_p) = mpsc::sync_channel(64);
    let live =
        Live::start(vec![Destination { name: "Errada".into(), url: format!("rtmp://127.0.0.1:{port}/live"), key: "k".into() }], 0, rv, rp).unwrap();
    let (closed, after) = rx.recv_timeout(Duration::from_secs(8)).expect("the server saw the end");
    assert!(closed && after < Duration::from_millis(500), "the failed attempt's socket went at once, not at the next try: {after:?}");
    live.stop();
}

/// A free port below the system's range for the ports it hands out (a bind to port 0, a connection's own end): picked
/// here and then listened on by ffmpeg, it is never given to another socket in between, as one from that range can be.
fn quiet_port() -> u16 {
    static NEXT: std::sync::atomic::AtomicU16 = std::sync::atomic::AtomicU16::new(0);
    let range = std::fs::read_to_string("/proc/sys/net/ipv4/ip_local_port_range").unwrap_or_default();
    let low: u16 = range.split_whitespace().next().and_then(|p| p.parse().ok()).unwrap_or(32768);
    let base = low.saturating_sub(6000) + (std::process::id() % 1000) as u16;
    (0..1000)
        .map(|_| base + NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed) % 1000)
        .find(|p| std::net::TcpListener::bind(("127.0.0.1", *p)).is_ok())
        .expect("a free port")
}

/// Waits until something listens (or has taken its connection) on `port` on this machine (from /proc/net/tcp, never by connecting: ffmpeg's
/// `-listen 1` takes one connection only), for up to a minute (a busy machine starts ffmpeg slowly).
fn wait_listening(port: u16) {
    let hex = format!(":{port:04X}");
    let listening = || {
        ["/proc/net/tcp", "/proc/net/tcp6"].iter().filter_map(|f| std::fs::read_to_string(f).ok()).any(|t| {
            t.lines().any(|l| {
                let f: Vec<&str> = l.split_whitespace().collect();
                // listening (0A), or already connected on its side (01: `-listen 1` stops listening once it took the
                // one connection, which a client retrying can make at once)
                f.get(1).is_some_and(|a| a.ends_with(&hex)) && matches!(f.get(3), Some(&"0A" | &"01"))
            })
        })
    };
    let t0 = std::time::Instant::now();
    while !listening() {
        assert!(t0.elapsed() < Duration::from_secs(60), "nothing listens on {port} after a minute");
        std::thread::sleep(Duration::from_millis(20));
    }
}
