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
    assert!(cast_core::fork::output(Command::new("ffmpeg").arg("-version")).is_ok_and(|o| o.status.success()), "ffmpeg is required (package ffmpeg)");
    let port = quiet_port();
    let dir = std::path::Path::new(env!("CARGO_TARGET_TMPDIR")).join("cast-rtmp");
    std::fs::create_dir_all(&dir).unwrap();
    let out = dir.join("received.flv");
    let _ = std::fs::remove_file(&out);
    let mut server = cast_core::fork::spawn(
        Command::new("ffmpeg")
            .args(["-loglevel", "error", "-listen", "1", "-i", &format!("rtmp://127.0.0.1:{port}/live/test-key"), "-c", "copy", "-f", "flv"])
            .arg(&out)
            .stdin(Stdio::null()),
    )
    .unwrap();
    wait_listening(port);
    let target = parse_url(&format!("rtmp://127.0.0.1:{port}/live")).unwrap();
    let t0 = Instant::now();
    let mut p = loop {
        match Publisher::connect(&target, "test-key", Duration::from_secs(5)) {
            Ok(p) => break p,
            Err(_) if t0.elapsed() < Duration::from_secs(60) => std::thread::sleep(Duration::from_millis(100)),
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
    while server.try_wait().unwrap().is_none() && t0.elapsed() < Duration::from_secs(60) {
        std::thread::sleep(Duration::from_millis(100));
    }
    let _ = server.kill();
    let _ = server.wait();
    let probe =
        cast_core::fork::output(Command::new("ffprobe").args(["-v", "error", "-show_entries", "stream=codec_name", "-of", "csv=p=0"]).arg(&out))
            .unwrap();
    let streams = String::from_utf8_lossy(&probe.stdout).to_string();
    assert!(streams.contains("h264"), "streams: {streams:?}");
    assert!(streams.contains("aac"), "streams: {streams:?}");
}

/// Moves bytes both ways between a TLS stream and a plain one until either ends.
fn pump(mut tls: rustls::StreamOwned<rustls::ServerConnection, std::net::TcpStream>, mut plain: std::net::TcpStream) {
    use std::io::{ErrorKind, Read, Write};
    tls.sock.set_read_timeout(Some(Duration::from_millis(5))).unwrap();
    plain.set_read_timeout(Some(Duration::from_millis(5))).unwrap();
    let idle = |e: &std::io::Error| matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut);
    let mut buf = vec![0u8; 64 << 10];
    loop {
        match tls.read(&mut buf) {
            Ok(0) => return,
            Ok(n) => {
                if plain.write_all(&buf[..n]).is_err() {
                    return;
                }
            }
            Err(e) if idle(&e) => {}
            Err(_) => return,
        }
        match plain.read(&mut buf) {
            Ok(0) => return,
            Ok(n) => {
                if tls.write_all(&buf[..n]).and_then(|_| tls.flush()).is_err() {
                    return;
                }
            }
            Err(e) if idle(&e) => {}
            Err(_) => return,
        }
    }
}

/// A test authority and a server certificate for localhost signed by it (openssl): the server side and the roots.
fn test_tls(dir: &std::path::Path) -> (std::sync::Arc<rustls::ServerConfig>, rustls::RootCertStore) {
    use rustls_pki_types::pem::PemObject;
    // a test authority and a server certificate signed by it (a self-signed one is an authority, never a server's)
    let (ca, ca_key, cert, key, ext) = (dir.join("ca.pem"), dir.join("ca.key"), dir.join("cert.pem"), dir.join("key.pem"), dir.join("ext.cnf"));
    std::fs::write(&ext, "subjectAltName=DNS:localhost\nbasicConstraints=CA:FALSE\n").unwrap();
    let ssl =
        |args: &[&str]| cast_core::fork::status(Command::new("openssl").args(args).current_dir(dir).stderr(Stdio::null())).is_ok_and(|s| s.success());
    let ok = ssl(&[
        "req",
        "-x509",
        "-newkey",
        "rsa:2048",
        "-nodes",
        "-days",
        "1",
        "-subj",
        "/CN=Kalango Cast test CA",
        "-keyout",
        "ca.key",
        "-out",
        "ca.pem",
    ]) && ssl(&["req", "-newkey", "rsa:2048", "-nodes", "-subj", "/CN=localhost", "-keyout", "key.pem", "-out", "leaf.csr"])
        && ssl(&[
            "x509",
            "-req",
            "-in",
            "leaf.csr",
            "-CA",
            "ca.pem",
            "-CAkey",
            "ca.key",
            "-CAcreateserial",
            "-days",
            "1",
            "-extfile",
            "ext.cnf",
            "-out",
            "cert.pem",
        ]);
    assert!(ok, "openssl is required to make the test certificates");
    let _ = (&ca_key, &ext);
    let certs: Vec<_> = rustls_pki_types::CertificateDer::pem_file_iter(&cert).unwrap().map(Result::unwrap).collect();
    let mut roots = rustls::RootCertStore::empty();
    for c in rustls_pki_types::CertificateDer::pem_file_iter(&ca).unwrap() {
        roots.add(c.unwrap()).unwrap();
    }
    let key = rustls_pki_types::PrivateKeyDer::from_pem_file(&key).unwrap();
    let config = std::sync::Arc::new(
        rustls::ServerConfig::builder_with_provider(std::sync::Arc::new(rustls::crypto::ring::default_provider()))
            .with_safe_default_protocol_versions()
            .unwrap()
            .with_no_client_auth()
            .with_single_cert(certs, key)
            .unwrap(),
    );
    (config, roots)
}

/// A TLS front (rustls, a self-signed certificate made by openssl) to a plain RTMP server: what rtmps:// platforms are.
/// Returns its port and a root store that trusts its certificate.
fn tls_front(dir: &std::path::Path, backend: u16) -> (u16, rustls::RootCertStore) {
    let (config, roots) = test_tls(dir);
    let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = l.local_addr().unwrap().port();
    std::thread::spawn(move || {
        for mut tcp in l.incoming().flatten() {
            let mut conn = rustls::ServerConnection::new(config.clone()).unwrap();
            tcp.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
            // the handshake first: a client that refuses the certificate never reaches the server behind
            let mut shaken = true;
            while conn.is_handshaking() {
                if conn.complete_io(&mut tcp).is_err() {
                    shaken = false;
                    break;
                }
            }
            if shaken {
                let plain = std::net::TcpStream::connect(("127.0.0.1", backend)).unwrap();
                pump(rustls::StreamOwned::new(conn, tcp), plain);
            }
        }
    });
    (port, roots)
}

#[test]
fn rtmps_checks_the_certificate_and_publishes_over_tls() {
    let dir = std::path::Path::new(env!("CARGO_TARGET_TMPDIR")).join("cast-rtmps");
    std::fs::create_dir_all(&dir).unwrap();
    let out = dir.join("received.flv");
    let _ = std::fs::remove_file(&out);
    let backend = quiet_port();
    let mut server = cast_core::fork::spawn(
        Command::new("ffmpeg")
            .args(["-loglevel", "error", "-listen", "1", "-i", &format!("rtmp://127.0.0.1:{backend}/live/test-key"), "-c", "copy", "-f", "flv"])
            .arg(&out)
            .stdin(Stdio::null()),
    )
    .expect("ffmpeg");
    wait_listening(backend);
    let (front, roots) = tls_front(&dir, backend);
    let target = parse_url(&format!("rtmps://localhost:{front}/live")).unwrap();
    // the system does not trust a self-signed certificate: refused before anything is sent
    let refused = Publisher::connect(&target, "test-key", Duration::from_secs(5)).err().expect("refused").to_string();
    assert!(refused.to_lowercase().contains("certificate") || refused.contains("UnknownIssuer"), "{refused}");
    // with its root trusted, the live goes over TLS; but only to the name on the certificate
    let tls = cast_engine::rtmp::tls_with(roots).unwrap();
    let by_ip = parse_url(&format!("rtmps://127.0.0.1:{front}/live")).unwrap();
    assert!(
        Publisher::connect_with(&by_ip, "test-key", Duration::from_secs(5), Some(tls.clone())).is_err(),
        "the certificate is for localhost, not 127.0.0.1"
    );
    let t0 = Instant::now();
    let mut p = loop {
        match Publisher::connect_with(&target, "test-key", Duration::from_secs(5), Some(tls.clone())) {
            Ok(p) => break p,
            Err(_) if t0.elapsed() < Duration::from_secs(60) => std::thread::sleep(Duration::from_millis(100)),
            Err(e) => {
                let _ = server.kill();
                panic!("rtmps: {e}");
            }
        }
    };
    p.metadata(&flv::metadata(1920, 1080, 30.0, 6000.0, false)).unwrap();
    p.video(0, &flv::video_header(&avc::avcc(PARAMS).unwrap())).unwrap();
    let mut sample = Vec::new();
    for i in 0..60u32 {
        let key = i % 30 == 0;
        let au = [&[0u8, 0, 0, 1, if key { 0x65 } else { 0x41 }][..], &[i as u8; 500][..]].concat();
        avc::annexb_to_sample(VideoCodec::H264, &au, &mut sample);
        p.video(i * 1000 / 30, &flv::video_frame(&sample, key, 0)).unwrap();
        std::thread::sleep(Duration::from_millis(33));
    }
    p.close();
    let t0 = Instant::now();
    while server.try_wait().unwrap().is_none() && t0.elapsed() < Duration::from_secs(60) {
        std::thread::sleep(Duration::from_millis(100));
    }
    let _ = server.kill();
    let _ = server.wait();
    let probe = cast_core::fork::output(
        Command::new("ffprobe")
            .args(["-v", "error", "-count_packets", "-show_entries", "stream=codec_name,nb_read_packets", "-of", "csv=p=0"])
            .arg(&out),
    )
    .unwrap();
    let streams = String::from_utf8_lossy(&probe.stdout).to_string();
    assert!(streams.starts_with("h264,"), "received over TLS: {streams:?}");
}

/// An rtmps:// server that shakes hands and then drips its answer one TLS record at a time, each well inside the
/// per-read timeout: the connect still gives up at its deadline (3 × the timeout), with words a person reads, instead of
/// waiting as long as the server keeps dripping (TLS reads its records for itself, past any check of ours).
#[test]
fn a_dripping_tls_server_does_not_hold_the_connect() {
    use std::io::Write as _;
    let dir = std::path::Path::new(env!("CARGO_TARGET_TMPDIR")).join("cast-rtmps-drip");
    std::fs::create_dir_all(&dir).unwrap();
    let (config, roots) = test_tls(&dir);
    let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = l.local_addr().unwrap().port();
    let dripped = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let d2 = dripped.clone();
    std::thread::spawn(move || {
        let Ok((mut tcp, _)) = l.accept() else { return };
        let mut conn = rustls::ServerConnection::new(config).unwrap();
        tcp.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        while conn.is_handshaking() {
            if conn.complete_io(&mut tcp).is_err() {
                return;
            }
        }
        let mut tls = rustls::StreamOwned::new(conn, tcp);
        // S0 and S1 of the RTMP handshake, one byte per record, one record every 150 ms (for 8 s)
        for _ in 0..53 {
            if tls.write_all(&[3]).and_then(|()| tls.flush()).is_err() {
                return;
            }
            d2.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            std::thread::sleep(Duration::from_millis(150));
        }
    });
    let target = parse_url(&format!("rtmps://localhost:{port}/live")).unwrap();
    let tls = cast_engine::rtmp::tls_with(roots).unwrap();
    let t0 = Instant::now();
    let e = Publisher::connect_with(&target, "k", Duration::from_millis(400), Some(tls)).err().expect("it gives up");
    let took = t0.elapsed();
    assert!(took < Duration::from_millis(2500), "the connect gave up at its deadline, not after {took:?}");
    assert!(dripped.load(std::sync::atomic::Ordering::SeqCst) >= 3, "the server was dripping over TLS");
    assert_eq!(e.kind(), std::io::ErrorKind::TimedOut);
    assert_eq!(e.to_string(), cast_core::tr("the server did not answer in time"), "said in words, not \"os error 11\"");
}

/// A server that takes the connection and never says a word: the connect gives up at its deadline inside the socket's own
/// wait, and says so in words ("os error 11" is the socket's, not a person's).
#[test]
fn a_silent_server_is_given_up_on_in_words() {
    let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = l.local_addr().unwrap().port();
    let _hold = std::thread::spawn(move || {
        let c = l.accept();
        std::thread::sleep(Duration::from_secs(4));
        drop(c);
    });
    let target = parse_url(&format!("rtmp://127.0.0.1:{port}/live")).unwrap();
    let t0 = Instant::now();
    let e = Publisher::connect(&target, "k", Duration::from_millis(300)).err().expect("it gives up");
    assert!(t0.elapsed() < Duration::from_secs(2), "{:?}", t0.elapsed());
    assert_eq!(e.kind(), std::io::ErrorKind::TimedOut);
    assert_eq!(e.to_string(), cast_core::tr("the server did not answer in time"));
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
