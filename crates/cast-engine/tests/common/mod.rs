//! What the live's network tests share: an RTMP server (ffmpeg listening, on this machine only) and a throttling proxy
//! that makes a slow uplink of a local connection (its rate changes while it runs).
#![allow(dead_code)]

use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::os::fd::AsRawFd;
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// A free port below the system's range for the ports it hands out (see tests/live.rs): never given to another socket
/// between being picked and ffmpeg listening on it.
pub fn quiet_port() -> u16 {
    static NEXT: std::sync::atomic::AtomicU16 = std::sync::atomic::AtomicU16::new(0);
    let range = std::fs::read_to_string("/proc/sys/net/ipv4/ip_local_port_range").unwrap_or_default();
    let low: u16 = range.split_whitespace().next().and_then(|p| p.parse().ok()).unwrap_or(32768);
    // (another place than tests/live.rs's, so the two binaries running at once do not pick the same)
    let base = low.saturating_sub(9000) + (std::process::id() % 1000) as u16;
    (0..1000).map(|_| base + NEXT.fetch_add(1, Ordering::Relaxed) % 1000).find(|p| TcpListener::bind(("127.0.0.1", *p)).is_ok()).expect("a free port")
}

/// Waits until something listens on `port` (or took its one connection), from /proc/net/tcp, up to a minute.
pub fn wait_listening(port: u16) {
    let hex = format!(":{port:04X}");
    let listening = || {
        ["/proc/net/tcp", "/proc/net/tcp6"].iter().filter_map(|f| std::fs::read_to_string(f).ok()).any(|t| {
            t.lines().any(|l| {
                let f: Vec<&str> = l.split_whitespace().collect();
                f.get(1).is_some_and(|a| a.ends_with(&hex)) && matches!(f.get(3), Some(&"0A" | &"01"))
            })
        })
    };
    let t0 = Instant::now();
    while !listening() {
        assert!(t0.elapsed() < Duration::from_secs(60), "nothing listens on {port} after a minute");
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// ffmpeg receiving one publication on `rtmp://127.0.0.1:port/live/<key>` into `out` (FLV, as it came).
pub fn rtmp_server(port: u16, key: &str, out: &std::path::Path) -> Child {
    let child = cast_core::fork::spawn(
        Command::new("ffmpeg")
            .args(["-loglevel", "error", "-listen", "1", "-i", &format!("rtmp://127.0.0.1:{port}/live/{key}"), "-c", "copy", "-f", "flv", "-y"])
            .arg(out)
            .stdin(Stdio::null()),
    )
    .expect("ffmpeg is required (package ffmpeg)");
    wait_listening(port);
    child
}

/// Waits for a child to end (up to a minute), then makes sure it did.
pub fn wait_exit(mut child: Child) {
    let t0 = Instant::now();
    while child.try_wait().ok().flatten().is_none() && t0.elapsed() < Duration::from_secs(60) {
        std::thread::sleep(Duration::from_millis(100));
    }
    let _ = child.kill();
    let _ = child.wait();
}

/// `ffprobe -show_entries <entries>` of a file, as CSV.
pub fn probe(path: &std::path::Path, entries: &str) -> String {
    let o = cast_core::fork::output(Command::new("ffprobe").args(["-v", "error", "-show_entries", entries, "-of", "csv=p=0"]).arg(path)).unwrap();
    String::from_utf8_lossy(&o.stdout).to_string()
}

/// Every picture of the video `path` holds decodes, and their times only grow. (Not `ffmpeg -f null`: it puts the frames on
/// a grid of the stream's nominal rate first, and complains of two that fall on one point of it, which says nothing of
/// what was received.)
pub fn assert_decodes(path: &std::path::Path) {
    let o = cast_core::fork::output(
        Command::new("ffprobe")
            .args([
                "-v",
                "error",
                "-select_streams",
                "v",
                "-count_frames",
                "-show_entries",
                "stream=nb_read_frames,nb_read_packets",
                "-count_packets",
            ])
            .args(["-of", "csv=p=0"])
            .arg(path),
    )
    .unwrap();
    let (counts, errors) = (String::from_utf8_lossy(&o.stdout).trim().to_string(), String::from_utf8_lossy(&o.stderr).to_string());
    assert!(errors.trim().is_empty(), "{path:?} decodes: {errors}");
    let n: Vec<u64> = counts.split(',').filter_map(|c| c.trim().parse().ok()).collect();
    assert!(n.len() == 2 && n[0] > 10 && n[0] == n[1], "every packet is a picture: {counts}");
    let o = cast_core::fork::output(
        Command::new("ffprobe").args(["-v", "error", "-select_streams", "v", "-show_entries", "packet=dts_time", "-of", "csv=p=0"]).arg(path),
    )
    .unwrap();
    let times: Vec<f64> = String::from_utf8_lossy(&o.stdout).lines().filter_map(|l| l.trim().trim_end_matches(',').parse().ok()).collect();
    assert!(times.len() as u64 == n[0], "a time for each: {} of {}", times.len(), n[0]);
    assert!(times.windows(2).all(|w| w[1] > w[0]), "their times only grow: {times:?}");
}

/// A token bucket in bytes: what an uplink of a given rate lets through. Shared by several proxies, it is one uplink
/// for all of them.
pub struct Bucket {
    rate: AtomicU64,
    state: Mutex<(f64, Instant)>,
}

impl Bucket {
    pub fn new(kbps: u64) -> Arc<Bucket> {
        Arc::new(Bucket { rate: AtomicU64::new(kbps * 1000 / 8), state: Mutex::new((0.0, Instant::now())) })
    }

    /// The rate from now on (kbit/s).
    pub fn set_kbps(&self, kbps: u64) {
        let mut s = self.state.lock().unwrap();
        self.refill(&mut s);
        self.rate.store(kbps * 1000 / 8, Ordering::Release);
    }

    fn refill(&self, s: &mut (f64, Instant)) {
        let rate = self.rate.load(Ordering::Acquire) as f64;
        let now = Instant::now();
        // at most 50 ms of burst (an uplink has little buffer of its own), and always room for one read
        s.0 = (s.0 + rate * now.duration_since(s.1).as_secs_f64()).min((rate * 0.05).max(CHUNK as f64));
        s.1 = now;
    }

    /// Waits until `n` bytes (at most [`CHUNK`]) may go, and takes them; false when the proxy stops meanwhile.
    fn take(&self, n: usize, stop: &AtomicBool) -> bool {
        loop {
            if stop.load(Ordering::Acquire) {
                return false;
            }
            {
                let mut s = self.state.lock().unwrap();
                self.refill(&mut s);
                if s.0 >= n as f64 {
                    s.0 -= n as f64;
                    return true;
                }
            }
            std::thread::sleep(Duration::from_millis(1));
        }
    }
}

/// The most a proxy reads at once.
const CHUNK: usize = 8 << 10;

/// A proxy on this machine that passes one direction (client → server) through a [`Bucket`] and the other freely:
/// a slow uplink. Its receive buffer is small, so a client sending faster than the rate sees it at once (the
/// kernel's acknowledgements follow the rate).
pub struct Throttle {
    pub port: u16,
    pub bucket: Arc<Bucket>,
    stop: Arc<AtomicBool>,
    accept: Option<std::thread::JoinHandle<()>>,
}

/// SO_RCVBUF (or SO_SNDBUF) of a socket.
fn set_buf(fd: i32, opt: i32, bytes: i32) {
    // SAFETY: a plain int option on a socket the caller owns.
    unsafe { libc::setsockopt(fd, libc::SOL_SOCKET, opt, (&bytes as *const i32).cast(), std::mem::size_of::<i32>() as libc::socklen_t) };
}

impl Throttle {
    /// Forwards connections on a new local port to `upstream` through `bucket`.
    pub fn start(upstream: u16, bucket: Arc<Bucket>) -> Throttle {
        let l = TcpListener::bind("127.0.0.1:0").unwrap();
        // before any connection: the accepted ones inherit it (and the window scale is made for it)
        set_buf(l.as_raw_fd(), libc::SO_RCVBUF, 32 << 10);
        l.set_nonblocking(true).unwrap();
        let port = l.local_addr().unwrap().port();
        let stop = Arc::new(AtomicBool::new(false));
        let (b, s) = (bucket.clone(), stop.clone());
        let accept = std::thread::spawn(move || {
            while !s.load(Ordering::Acquire) {
                match l.accept() {
                    Ok((c, _)) => {
                        let _ = c.set_nonblocking(false);
                        let Ok(up) = TcpStream::connect(("127.0.0.1", upstream)) else { continue };
                        let _ = up.set_nodelay(true);
                        set_buf(up.as_raw_fd(), libc::SO_SNDBUF, 32 << 10);
                        let (c2, up2) = (c.try_clone().unwrap(), up.try_clone().unwrap());
                        let (b, s1, s2) = (b.clone(), s.clone(), s.clone());
                        std::thread::spawn(move || pump(c, up, Some(b), &s1));
                        std::thread::spawn(move || pump(up2, c2, None, &s2));
                    }
                    Err(_) => std::thread::sleep(Duration::from_millis(10)),
                }
            }
        });
        Throttle { port, bucket, stop, accept: Some(accept) }
    }
}

impl Drop for Throttle {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        if let Some(t) = self.accept.take() {
            let _ = t.join();
        }
    }
}

/// Copies `from` into `to` (through `bucket` when given: what was read goes on once the bucket lets it) until either end
/// closes or the proxy stops.
fn pump(mut from: TcpStream, mut to: TcpStream, bucket: Option<Arc<Bucket>>, stop: &AtomicBool) {
    let _ = from.set_read_timeout(Some(Duration::from_millis(200)));
    let mut buf = vec![0u8; CHUNK];
    while !stop.load(Ordering::Acquire) {
        match from.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => {
                if bucket.as_ref().is_some_and(|b| !b.take(n, stop)) || to.write_all(&buf[..n]).is_err() {
                    break;
                }
            }
            Err(e) if matches!(e.kind(), std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut) => continue,
            Err(_) => break,
        }
    }
    let _ = to.shutdown(std::net::Shutdown::Write);
    let _ = from.shutdown(std::net::Shutdown::Read);
}
