//! An RTMP publisher (the live output): the handshake, the chunk stream, the commands (`connect`, `releaseStream`,
//! `FCPublish`, `createStream`, `publish`) and the FLV bodies of [`cast_mux::flv`] as messages. `rtmp://` and
//! `rtmps://` (TLS with rustls, trusting the system's certificates); the destinations' keys are never logged.

use std::io::{self, Read, Write};
use std::net::TcpStream;
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use cast_mux::flv::amf0::{self, Value};

/// The chunk size this publisher sends with (the server is told first).
const CHUNK: usize = 4096;

/// The largest message accepted from the server (its answers are small; this only bounds a broken one).
const MAX_MESSAGE: usize = 1 << 20;
/// Chunk streams a server may keep open at once.
const MAX_STREAMS: usize = 64;

/// Where to publish: `rtmp[s]://host[:port]/app` and the stream key.
#[derive(Clone, Debug, PartialEq)]
pub struct Target {
    pub host: String,
    pub port: u16,
    pub app: String,
    pub tc_url: String,
    /// `rtmps://`: TLS.
    pub tls: bool,
}

/// Reads `rtmp[s]://host[:port]/app[/more]`; the key is separate (it is a secret).
pub fn parse_url(url: &str) -> Result<Target, String> {
    use cast_core::tr;
    let (tls, rest) = match (url.strip_prefix("rtmp://"), url.strip_prefix("rtmps://")) {
        (Some(r), _) => (false, r),
        (_, Some(r)) => (true, r),
        _ => return Err(tr("the address must start with rtmp:// or rtmps://").to_string()),
    };
    let (authority, path) = rest.split_once('/').ok_or_else(|| tr("the address has no application (rtmp://host/app)").to_string())?;
    let (host, port) = match authority.rsplit_once(':') {
        Some((h, p)) => (h.to_string(), p.parse::<u16>().map_err(|_| tr("the port is not a number").to_string())?),
        None => (authority.to_string(), if tls { 443 } else { 1935 }),
    };
    if host.is_empty() || path.is_empty() || host.chars().any(|c| c.is_control() || c == '@' || c.is_whitespace()) {
        return Err(tr("the address is not valid").into());
    }
    let scheme = if tls { "rtmps" } else { "rtmp" };
    Ok(Target {
        host,
        port,
        app: path.trim_end_matches('/').to_string(),
        tc_url: format!("{scheme}://{authority}/{}", path.trim_end_matches('/')),
        tls,
    })
}

/// What the kernel knows of a TCP connection's sending side (Linux `TCP_INFO`): how much the other end acknowledged,
/// how much waits in the socket unsent, the round trip.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct TcpInfo {
    /// Bytes the other end acknowledged since the connection began (what really crossed the network).
    pub bytes_acked: u64,
    /// Bytes written by us that the kernel has not sent yet (the send queue past what is in flight).
    pub notsent: u32,
    /// Smoothed round trip, µs.
    pub rtt_us: u32,
    /// The least round trip seen, µs.
    pub min_rtt_us: u32,
    /// The kernel's estimate of the rate data is delivered at, bytes per second.
    pub delivery_bytes_s: u64,
}

/// [`TcpInfo`] of a socket; None where the kernel does not say it (another system, an old kernel). The layout is the
/// kernel's stable `struct tcp_info` (linux/tcp.h): read by offset, the fields used are all there since Linux 4.10.
pub fn tcp_info(sock: &TcpStream) -> Option<TcpInfo> {
    use std::os::fd::AsRawFd;
    let mut buf = [0u8; 256];
    let mut len = buf.len() as libc::socklen_t;
    // SAFETY: getsockopt writes at most `len` bytes into `buf` (which is that long) and the length it wrote into `len`;
    // the descriptor is the stream's own, open while it is borrowed.
    let r = unsafe { libc::getsockopt(sock.as_raw_fd(), libc::IPPROTO_TCP, libc::TCP_INFO, buf.as_mut_ptr().cast(), &mut len) };
    if r != 0 || (len as usize) < 168 {
        return None;
    }
    let u32_at = |o: usize| u32::from_ne_bytes([buf[o], buf[o + 1], buf[o + 2], buf[o + 3]]);
    let u64_at = |o: usize| u64::from_ne_bytes([buf[o], buf[o + 1], buf[o + 2], buf[o + 3], buf[o + 4], buf[o + 5], buf[o + 6], buf[o + 7]]);
    Some(TcpInfo { bytes_acked: u64_at(120), notsent: u32_at(144), rtt_us: u32_at(68), min_rtt_us: u32_at(148), delivery_bytes_s: u64_at(160) })
}

/// The bytes written into a TCP socket that the other end has not confirmed yet (unsent, and sent but not
/// acknowledged: Linux `SIOCOUTQ`); None where the system does not say it.
pub fn send_queue(sock: &TcpStream) -> Option<u64> {
    use std::os::fd::AsRawFd;
    let mut n: libc::c_int = 0;
    // SAFETY: SIOCOUTQ (TIOCOUTQ) writes one int into `n`, which lives through the call; the descriptor is the
    // stream's own, open while it is borrowed.
    let r = unsafe { libc::ioctl(sock.as_raw_fd(), libc::TIOCOUTQ, &mut n as *mut libc::c_int) };
    (r == 0 && n >= 0).then_some(n as u64)
}

/// TLS trusting the system's certificates (loaded once).
pub fn system_tls() -> Result<Arc<rustls::ClientConfig>, String> {
    static CONFIG: OnceLock<Result<Arc<rustls::ClientConfig>, String>> = OnceLock::new();
    CONFIG
        .get_or_init(|| {
            let mut roots = rustls::RootCertStore::empty();
            for c in rustls_native_certs::load_native_certs().certs {
                let _ = roots.add(c);
            }
            if roots.is_empty() {
                return Err(cast_core::tr("This system has no trusted certificates (ca-certificates) for rtmps://").to_string());
            }
            tls_with(roots)
        })
        .clone()
}

/// TLS 1.2/1.3 (ring) with these roots.
pub fn tls_with(roots: rustls::RootCertStore) -> Result<Arc<rustls::ClientConfig>, String> {
    let c = rustls::ClientConfig::builder_with_provider(Arc::new(rustls::crypto::ring::default_provider()))
        .with_safe_default_protocol_versions()
        .map_err(|e| e.to_string())?
        .with_root_certificates(roots)
        .with_no_client_auth();
    Ok(Arc::new(c))
}

/// The TCP socket with the connect's deadline: every read and write under it waits at most what is left of it,
/// however slowly the server drips its bytes, also the ones TLS reads for itself (its handshake, its records).
struct Sock {
    tcp: TcpStream,
    /// Until when the connect may go on (None once publishing).
    deadline: Option<std::time::Instant>,
}

/// The socket's own "would block" (a read or write timeout) said as what it is.
fn late(e: io::Error) -> io::Error {
    match e.kind() {
        io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut => {
            io::Error::new(io::ErrorKind::TimedOut, cast_core::tr("the server did not answer in time"))
        }
        _ => e,
    }
}

impl Sock {
    /// What is left of the deadline, set as the socket's timeout for the next read or write; an error once it is over.
    fn arm(&self, read: bool) -> io::Result<()> {
        let Some(d) = self.deadline else { return Ok(()) };
        let left = d.saturating_duration_since(std::time::Instant::now());
        if left.is_zero() {
            return Err(io::Error::new(io::ErrorKind::TimedOut, cast_core::tr("the server did not answer in time")));
        }
        if read {
            self.tcp.set_read_timeout(Some(left))
        } else {
            self.tcp.set_write_timeout(Some(left))
        }
    }
}

impl Read for Sock {
    fn read(&mut self, b: &mut [u8]) -> io::Result<usize> {
        self.arm(true)?;
        self.tcp.read(b).map_err(late)
    }
}

impl Write for Sock {
    fn write(&mut self, b: &[u8]) -> io::Result<usize> {
        self.arm(false)?;
        self.tcp.write(b).map_err(late)
    }
    fn flush(&mut self) -> io::Result<()> {
        self.tcp.flush()
    }
}

/// The connection: plain or TLS.
enum Conn {
    Plain(Sock),
    Tls(Box<rustls::StreamOwned<rustls::ClientConnection, Sock>>),
}

impl Conn {
    fn sock(&self) -> &Sock {
        match self {
            Conn::Plain(s) => s,
            Conn::Tls(t) => &t.sock,
        }
    }
    fn sock_mut(&mut self) -> &mut Sock {
        match self {
            Conn::Plain(s) => s,
            Conn::Tls(t) => &mut t.sock,
        }
    }
}

impl Read for Conn {
    fn read(&mut self, b: &mut [u8]) -> io::Result<usize> {
        match self {
            Conn::Plain(s) => s.read(b),
            Conn::Tls(t) => t.read(b),
        }
    }
}

impl Write for Conn {
    fn write(&mut self, b: &[u8]) -> io::Result<usize> {
        match self {
            Conn::Plain(s) => s.write(b),
            Conn::Tls(t) => t.write(b),
        }
    }
    fn flush(&mut self) -> io::Result<()> {
        match self {
            Conn::Plain(s) => s.flush(),
            Conn::Tls(t) => t.flush(),
        }
    }
}

/// A message as read from the server.
struct Message {
    kind: u8,
    payload: Vec<u8>,
}

/// The chunk stream reader's state for one chunk stream id.
#[derive(Clone, Default)]
struct InState {
    timestamp: u32,
    length: usize,
    kind: u8,
    stream: u32,
    partial: Vec<u8>,
}

pub struct Publisher {
    sock: Conn,
    in_chunk: usize,
    streams: std::collections::HashMap<u32, InState>,
    stream_id: u32,
    /// The chunks of the message being sent (reused: a frame costs no allocation).
    out: Vec<u8>,
}

impl Publisher {
    /// Reads all of `buf` (while connecting, never past the deadline: the socket keeps it).
    fn read_full(&mut self, buf: &mut [u8]) -> io::Result<()> {
        let mut got = 0;
        while got < buf.len() {
            match self.sock.read(&mut buf[got..]) {
                Ok(0) => return Err(io::ErrorKind::UnexpectedEof.into()),
                Ok(n) => got += n,
                Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
                Err(e) => return Err(e),
            }
        }
        Ok(())
    }
}

/// The chunks of one message, into `out` (cleared first; reused, it costs no allocation per frame).
fn chunks_into(out: &mut Vec<u8>, csid: u8, stream: u32, kind: u8, ts: u32, payload: &[u8]) {
    let size = if kind == 1 { 128 } else { CHUNK };
    let ext = ts >= 0x00ff_ffff;
    out.clear();
    out.reserve(payload.len() + 16 + payload.len() / size * 5);
    out.push(csid & 0x3f);
    out.extend_from_slice(&(if ext { 0x00ff_ffff } else { ts }).to_be_bytes()[1..]);
    out.extend_from_slice(&(payload.len() as u32).to_be_bytes()[1..]);
    out.push(kind);
    out.extend_from_slice(&stream.to_le_bytes());
    if ext {
        out.extend_from_slice(&ts.to_be_bytes());
    }
    for (i, part) in payload.chunks(size).enumerate() {
        if i > 0 {
            out.push(0xc0 | (csid & 0x3f));
            if ext {
                out.extend_from_slice(&ts.to_be_bytes());
            }
        }
        out.extend_from_slice(part);
    }
}

fn bad(m: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, m.to_string())
}

/// Where in the publication the server said no.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Stage {
    /// `connect` (the address's app, or an account the server checks there).
    Connect,
    /// `releaseStream`, `FCPublish`, `createStream` and `publish`: the stream key.
    Publish,
}

/// The server refused the publication itself after the handshake: trying again the same way would not help (a wrong
/// stream key, an account that may not stream). `sure` when the server said so (an error status, an `_error`
/// answer); not when it only closed the connection before taking the stream — what the big platforms do with a wrong
/// key, and what a network dropping just then looks like too: the live tries a few times before taking it for a no.
#[derive(Clone, Debug)]
pub struct Refused {
    pub stage: Stage,
    pub sure: bool,
    /// The server's own words, escaped (empty when it said nothing); the destination takes the key out.
    pub said: String,
}

impl std::fmt::Display for Refused {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let words = match (self.sure, self.stage) {
            (false, _) => cast_core::tr("the server closed the connection before taking the stream (a wrong stream key?)"),
            (true, Stage::Connect) => cast_core::tr("key refused: the server refused the connection (check the address and the stream key)"),
            (true, Stage::Publish) => cast_core::tr("key refused: the server refused the stream (check the stream key)"),
        };
        if self.said.is_empty() {
            f.write_str(words)
        } else {
            write!(f, "{words}: {}", self.said)
        }
    }
}

impl std::error::Error for Refused {}

/// The server's refusal, when that is what `e` is.
pub fn refusal(e: &io::Error) -> Option<&Refused> {
    e.get_ref().and_then(|i| i.downcast_ref::<Refused>())
}

fn refused(stage: Stage, said: String) -> io::Error {
    io::Error::new(io::ErrorKind::PermissionDenied, Refused { stage, sure: true, said })
}

/// The server's `code: description` of an answer's information object (escaped; empty when it has neither).
fn status_words(v: &[Value]) -> String {
    let info = v.iter().find_map(|x| if let Value::Object(f) = x { Some(f.clone()) } else { None }).unwrap_or_default();
    let field = |k: &str| info.iter().find(|(n, _)| n == k).and_then(|(_, v)| if let Value::String(s) = v { Some(s.clone()) } else { None });
    let said = match (field("code"), field("description")) {
        (Some(c), Some(d)) if !d.is_empty() => format!("{c}: {d}"),
        (Some(c), _) => c,
        (None, Some(d)) => d,
        (None, None) => String::new(),
    };
    // whole (the destination takes the key out, then cuts it): cut first, a key could be left half shown
    cast_core::text::escape_unsafe(&said)
}

/// What went wrong with a destination's connection, in plain words: never the TLS library's or the system's English
/// (a Twitch with a wrong key showed "peer closed connection without sending TLS close_notify: https://docs.rs/…").
/// Our own messages ([`bad`]) and anything not known here go as they are (the system's errors said plainly).
pub fn said(e: &io::Error) -> String {
    use io::ErrorKind as K;
    if let Some(r) = refusal(e) {
        return r.to_string();
    }
    let text = e.to_string();
    let tls = e.get_ref().and_then(|i| i.downcast_ref::<rustls::Error>());
    let words = match (e.kind(), tls) {
        (_, Some(rustls::Error::InvalidCertificate(_))) => {
            cast_core::tr("the server's certificate is not valid (a wrong address, or a clock out of time)")
        }
        (_, Some(_)) => cast_core::tr("the secure connection with the server failed"),
        // (a server that closes before taking the stream is a refusal, above: this is a connection that was up)
        (K::UnexpectedEof | K::ConnectionReset | K::ConnectionAborted | K::BrokenPipe, _) => cast_core::tr("the connection to the server dropped"),
        (K::ConnectionRefused, _) => cast_core::tr("the server refused the connection (a wrong address or port)"),
        (K::TimedOut | K::WouldBlock, _) => cast_core::tr("the server did not answer in time"),
        (K::HostUnreachable | K::NetworkUnreachable | K::NetworkDown, _) => cast_core::tr("there is no network to the server"),
        _ if text.contains("failed to lookup address") || text.contains("Name or service not known") => {
            cast_core::tr("the server's name was not found (no internet, or a wrong address)")
        }
        _ => return cast_core::text::humane(&text),
    };
    words.to_string()
}

impl Publisher {
    /// Connects, shakes hands and publishes `key` (blocking: for the live thread). `rtmps://` trusts the system's
    /// certificates.
    pub fn connect(target: &Target, key: &str, timeout: Duration) -> io::Result<Publisher> {
        let tls = if target.tls { Some(system_tls().map_err(io::Error::other)?) } else { None };
        Self::connect_with(target, key, timeout, tls)
    }

    /// [`Publisher::connect`] with this TLS configuration for `rtmps://`.
    pub fn connect_with(target: &Target, key: &str, timeout: Duration, tls: Option<Arc<rustls::ClientConfig>>) -> io::Result<Publisher> {
        Self::connect_watched(target, key, timeout, tls, None)
    }

    /// [`Publisher::connect_with`], leaving a handle on the socket in `watch` as soon as it exists: shutting it down
    /// (from another thread) ends a connect or a send blocked on a slow or hostile server at once. The whole connect
    /// never takes longer than 3 × `timeout` (a server that only sends control messages never answers otherwise).
    pub fn connect_watched(
        target: &Target,
        key: &str,
        timeout: Duration,
        tls: Option<Arc<rustls::ClientConfig>>,
        watch: Option<&std::sync::Mutex<Option<TcpStream>>>,
    ) -> io::Result<Publisher> {
        Self::connect_stoppable(target, key, timeout, tls, watch, None)
    }

    /// [`Publisher::connect_watched`] that gives up as soon as `stop` is set (checked once the TCP connection exists,
    /// so a live that ended while the connection was still being made never goes on with it).
    pub fn connect_stoppable(
        target: &Target,
        key: &str,
        timeout: Duration,
        tls: Option<Arc<rustls::ClientConfig>>,
        watch: Option<&std::sync::Mutex<Option<TcpStream>>>,
        stop: Option<&std::sync::atomic::AtomicBool>,
    ) -> io::Result<Publisher> {
        // a connect never waits longer than `timeout` per address (an unreachable host would otherwise hold for minutes)
        use std::net::ToSocketAddrs;
        let mut last = io::Error::new(io::ErrorKind::NotFound, cast_core::tr("the server's address was not found"));
        let mut sock = None;
        for addr in (target.host.as_str(), target.port).to_socket_addrs()? {
            match TcpStream::connect_timeout(&addr, timeout) {
                Ok(s) => {
                    sock = Some(s);
                    break;
                }
                Err(e) => last = e,
            }
        }
        let sock = sock.ok_or(last)?;
        if let Some(w) = watch {
            *w.lock().unwrap_or_else(std::sync::PoisonError::into_inner) = sock.try_clone().ok();
        }
        if stop.is_some_and(|s| s.load(std::sync::atomic::Ordering::Acquire)) {
            let _ = sock.shutdown(std::net::Shutdown::Both);
            return Err(io::Error::new(io::ErrorKind::Interrupted, cast_core::tr("the live ended")));
        }
        sock.set_read_timeout(Some(timeout))?;
        sock.set_write_timeout(Some(timeout))?;
        sock.set_nodelay(true)?;
        let sock = Sock { tcp: sock, deadline: Some(std::time::Instant::now() + timeout * 3) };
        let sock = match (target.tls, tls) {
            (false, _) => Conn::Plain(sock),
            (true, Some(config)) => {
                let name = rustls_pki_types::ServerName::try_from(target.host.clone())
                    .map_err(|_| bad(cast_core::tr("the server's name is not valid for TLS")))?;
                let conn = rustls::ClientConnection::new(config, name).map_err(io::Error::other)?;
                Conn::Tls(Box::new(rustls::StreamOwned::new(conn, sock)))
            }
            (true, None) => return Err(bad(cast_core::tr("rtmps:// needs TLS"))),
        };
        let mut p = Publisher { sock, in_chunk: 128, streams: Default::default(), stream_id: 0, out: Vec::new() };
        p.handshake()?;
        // past the handshake the server speaks RTMP: one that closes the connection before taking the stream is saying
        // no (the big platforms do that with a wrong key), unless the network dropped just then (the live tries a few
        // times before taking it for a no)
        let mut stage = Stage::Connect;
        if let Err(e) = p.publish(target, key, &mut stage) {
            use io::ErrorKind as K;
            let closed = matches!(e.kind(), K::UnexpectedEof | K::ConnectionReset | K::ConnectionAborted | K::BrokenPipe);
            return Err(if closed && refusal(&e).is_none() {
                io::Error::new(e.kind(), Refused { stage, sure: false, said: String::new() })
            } else {
                e
            });
        }
        let sock = p.sock.sock_mut();
        sock.deadline = None;
        // from here on the server is not read (it could stall a slow reader); a write error ends the live (a server that
        // stops taking the stream ends it after `timeout`)
        sock.tcp.set_read_timeout(None)?;
        sock.tcp.set_write_timeout(Some(timeout))?;
        Ok(p)
    }

    /// The commands that put the stream on the air (after the handshake); `stage` says how far it went.
    fn publish(&mut self, target: &Target, key: &str, stage: &mut Stage) -> io::Result<()> {
        let p = self;
        // our chunk size first
        p.send(2, 0, 1, 0, &(CHUNK as u32).to_be_bytes())?;
        p.command(
            3,
            0,
            &[
                Value::String("connect".into()),
                Value::Number(1.0),
                Value::Object(vec![
                    ("app".into(), Value::String(target.app.clone())),
                    ("type".into(), Value::String("nonprivate".into())),
                    ("flashVer".into(), Value::String("FMLE/3.0 (compatible; Kalango Cast)".into())),
                    ("tcUrl".into(), Value::String(target.tc_url.clone())),
                ]),
            ],
        )?;
        p.expect_result(1.0, Stage::Connect)?;
        *stage = Stage::Publish;
        p.command(3, 0, &[Value::String("releaseStream".into()), Value::Number(2.0), Value::Null, Value::String(key.into())])?;
        p.command(3, 0, &[Value::String("FCPublish".into()), Value::Number(3.0), Value::Null, Value::String(key.into())])?;
        p.command(3, 0, &[Value::String("createStream".into()), Value::Number(4.0), Value::Null])?;
        let r = p.expect_result(4.0, Stage::Publish)?;
        p.stream_id = r
            .iter()
            .rev()
            .find_map(|v| if let Value::Number(n) = v { Some(*n as u32) } else { None })
            .ok_or_else(|| bad(cast_core::tr("createStream gave no stream")))?;
        p.command(
            8,
            p.stream_id,
            &[Value::String("publish".into()), Value::Number(5.0), Value::Null, Value::String(key.into()), Value::String("live".into())],
        )?;
        p.expect_status("NetStream.Publish.Start")
    }

    fn handshake(&mut self) -> io::Result<()> {
        let mut c1 = vec![0u8; 1536];
        // time 0, zero, then bytes that only need to come back as they are
        for (i, b) in c1.iter_mut().enumerate().skip(8) {
            *b = (i * 31 % 251) as u8;
        }
        self.sock.write_all(&[3])?;
        self.sock.write_all(&c1)?;
        let mut s0s1 = vec![0u8; 1 + 1536];
        self.read_full(&mut s0s1)?;
        if s0s1[0] != 3 {
            return Err(bad(cast_core::tr("the server does not speak RTMP 3")));
        }
        // C2: S1 back
        self.sock.write_all(&s0s1[1..])?;
        let mut s2 = vec![0u8; 1536];
        self.read_full(&mut s2)?;
        Ok(())
    }

    /// One message on chunk stream `csid`: a type-0 header, then type-3 continuations every [`CHUNK`] bytes (128 for
    /// the very first message, before the server knows our size).
    fn send(&mut self, csid: u8, stream: u32, kind: u8, ts: u32, payload: &[u8]) -> io::Result<()> {
        chunks_into(&mut self.out, csid, stream, kind, ts, payload);
        self.sock.write_all(&self.out)
    }

    fn command(&mut self, csid: u8, stream: u32, values: &[Value]) -> io::Result<()> {
        self.send(csid, stream, 20, 0, &amf0::encode(values))
    }

    /// Reads one whole message (control messages are handled on the way).
    fn read_message(&mut self) -> io::Result<Message> {
        loop {
            if self.sock.sock().deadline.is_some_and(|d| std::time::Instant::now() > d) {
                return Err(io::Error::new(io::ErrorKind::TimedOut, cast_core::tr("the server did not answer in time")));
            }
            let mut b = [0u8; 1];
            self.read_full(&mut b)?;
            let fmt = b[0] >> 6;
            let csid = match b[0] & 0x3f {
                0 => {
                    let mut x = [0u8; 1];
                    self.read_full(&mut x)?;
                    64 + u32::from(x[0])
                }
                1 => {
                    let mut x = [0u8; 2];
                    self.read_full(&mut x)?;
                    64 + u32::from(x[0]) + 256 * u32::from(x[1])
                }
                n => u32::from(n),
            };
            if !self.streams.contains_key(&csid) && self.streams.len() >= MAX_STREAMS {
                return Err(bad(cast_core::tr("the server opened too many chunk streams")));
            }
            let mut st = self.streams.remove(&csid).unwrap_or_default();
            let header_len = [11usize, 7, 3, 0][fmt as usize];
            let mut h = [0u8; 11];
            self.read_full(&mut h[..header_len])?;
            if header_len >= 3 {
                st.timestamp = u32::from_be_bytes([0, h[0], h[1], h[2]]);
            }
            if header_len >= 7 {
                // a new message: never inside an unfinished one
                if !st.partial.is_empty() {
                    return Err(bad(cast_core::tr("the server began a message inside another")));
                }
                st.length = u32::from_be_bytes([0, h[3], h[4], h[5]]) as usize;
                st.kind = h[6];
            }
            if header_len == 11 {
                st.stream = u32::from_le_bytes([h[7], h[8], h[9], h[10]]);
            }
            if st.timestamp == 0x00ff_ffff {
                let mut x = [0u8; 4];
                self.read_full(&mut x)?;
            }
            if st.length > MAX_MESSAGE {
                return Err(bad(cast_core::tr("a message from the server is too big")));
            }
            // everything the server left unfinished, over all its chunk streams, stays under one message's size
            let held: usize = self.streams.values().map(|s| s.partial.len()).sum::<usize>() + st.partial.len();
            if held > MAX_MESSAGE {
                return Err(bad(cast_core::tr("the server sent too much unfinished data")));
            }
            let want =
                st.length.checked_sub(st.partial.len()).ok_or_else(|| bad(cast_core::tr("a chunk does not fit its message")))?.min(self.in_chunk);
            let mut part = vec![0u8; want];
            self.read_full(&mut part)?;
            st.partial.extend_from_slice(&part);
            if st.partial.len() < st.length {
                self.streams.insert(csid, st);
                continue;
            }
            let payload = std::mem::take(&mut st.partial);
            let kind = st.kind;
            self.streams.insert(csid, st);
            match kind {
                // Set Chunk Size
                1 if payload.len() >= 4 => {
                    self.in_chunk = (u32::from_be_bytes(payload[..4].try_into().unwrap_or_default()) & 0x7fff_ffff).clamp(1, 16 << 20) as usize
                }
                // acknowledgements, window sizes, user control: nothing to answer for a publisher
                2..=6 => {}
                _ => return Ok(Message { kind, payload }),
            }
        }
    }

    /// Waits for `_result` of transaction `id` (an `_error` is an error).
    /// Waits for the answer to command `id`; an `_error` is the server's no ([`Refused`], at `stage`).
    fn expect_result(&mut self, id: f64, stage: Stage) -> io::Result<Vec<Value>> {
        for _ in 0..64 {
            let m = self.read_message()?;
            if m.kind != 20 {
                continue;
            }
            let v = amf0::decode(&m.payload);
            match (v.first(), v.get(1)) {
                (Some(Value::String(name)), Some(Value::Number(n))) if *n == id && name == "_result" => return Ok(v),
                (Some(Value::String(name)), Some(Value::Number(n))) if *n == id && name == "_error" => {
                    return Err(refused(stage, status_words(&v)));
                }
                _ => {}
            }
        }
        Err(bad(cast_core::tr("the server did not answer")))
    }

    /// Waits for `onStatus` with `code` (another error code is an error, with the server's description).
    fn expect_status(&mut self, code: &str) -> io::Result<()> {
        for _ in 0..64 {
            let m = self.read_message()?;
            if m.kind != 20 {
                continue;
            }
            let v = amf0::decode(&m.payload);
            if v.first() != Some(&Value::String("onStatus".into())) {
                continue;
            }
            let info = v.iter().find_map(|x| if let Value::Object(f) = x { Some(f.clone()) } else { None }).unwrap_or_default();
            let field = |k: &str| info.iter().find(|(n, _)| n == k).and_then(|(_, v)| if let Value::String(s) = v { Some(s.clone()) } else { None });
            match field("code") {
                Some(c) if c == code => return Ok(()),
                // the publication refused (NetStream.Publish.BadName, .Denied…): the key, said with the server's words
                Some(_) if field("level").as_deref() == Some("error") => return Err(refused(Stage::Publish, status_words(&v))),
                _ => {}
            }
        }
        Err(bad(cast_core::tr("the server did not start the publication")))
    }

    /// `@setDataFrame onMetaData` (the bytes of [`cast_mux::flv::metadata`]).
    pub fn metadata(&mut self, body: &[u8]) -> io::Result<()> {
        let mut b = amf0::encode(&[Value::String("@setDataFrame".into())]);
        b.extend_from_slice(body);
        let s = self.stream_id;
        self.send(4, s, cast_mux::flv::TAG_SCRIPT, 0, &b)
    }

    pub fn video(&mut self, ms: u32, body: &[u8]) -> io::Result<()> {
        let s = self.stream_id;
        self.send(6, s, cast_mux::flv::TAG_VIDEO, ms, body)
    }

    pub fn audio(&mut self, ms: u32, body: &[u8]) -> io::Result<()> {
        let s = self.stream_id;
        self.send(4, s, cast_mux::flv::TAG_AUDIO, ms, body)
    }

    /// Ends the publication politely (best effort).
    pub fn close(mut self) {
        let s = self.stream_id;
        let _ = self.send(3, 0, 20, 0, &amf0::encode(&[Value::String("FCUnpublish".into()), Value::Number(6.0), Value::Null]));
        let _ = self.send(
            3,
            s,
            20,
            0,
            &amf0::encode(&[Value::String("deleteStream".into()), Value::Number(7.0), Value::Null, Value::Number(f64::from(s))]),
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A destination's connection error is said plainly: never the TLS library's English with its link.
    #[test]
    fn a_connections_error_is_said_plainly() {
        let theirs = io::Error::new(io::ErrorKind::UnexpectedEof, "peer closed connection without sending TLS close_notify: https://docs.rs/rustls/");
        let s = said(&theirs);
        assert!(!s.contains("close_notify") && !s.contains("https://"), "{s}");
        assert_eq!(s, cast_core::tr("the connection to the server dropped"));
        // closed before the stream was taken: a probable no, said as one; the server's own no names the key
        let closed = io::Error::new(io::ErrorKind::UnexpectedEof, Refused { stage: Stage::Connect, sure: false, said: String::new() });
        assert_eq!(said(&closed), cast_core::tr("the server closed the connection before taking the stream (a wrong stream key?)"));
        let no = refused(Stage::Publish, "NetStream.Publish.BadName: no".into());
        assert_eq!(
            said(&no),
            format!("{}: NetStream.Publish.BadName: no", cast_core::tr("key refused: the server refused the stream (check the stream key)"))
        );
        let cert = io::Error::new(io::ErrorKind::InvalidData, rustls::Error::InvalidCertificate(rustls::CertificateError::UnknownIssuer));
        assert_eq!(said(&cert), cast_core::tr("the server's certificate is not valid (a wrong address, or a clock out of time)"));
        assert_eq!(
            said(&io::Error::from(io::ErrorKind::ConnectionRefused)),
            cast_core::tr("the server refused the connection (a wrong address or port)")
        );
        assert_eq!(said(&io::Error::from(io::ErrorKind::TimedOut)), cast_core::tr("the server did not answer in time"));
        // ours go as they are
        assert_eq!(said(&bad("rtmps:// needs TLS")), "rtmps:// needs TLS");
    }

    /// A message's chunks go into a reused buffer: once it grew, a frame costs no allocation; the chunks are right (a
    /// basic header between each 4096 bytes, the extended time when it is past 24 bits).
    #[test]
    fn a_message_is_chunked_into_a_reused_buffer() {
        let mut out = Vec::new();
        let payload = vec![7u8; 30_000];
        chunks_into(&mut out, 6, 1, 9, 1000, &payload);
        let before = crate::counting::allocations();
        for k in 0..1000u32 {
            chunks_into(&mut out, 6, 1, 9, k * 16, &payload[..20_000 + (k as usize % 10_000)]);
        }
        assert_eq!(crate::counting::allocations() - before, 0, "allocations in 1000 messages");
        chunks_into(&mut out, 6, 1, 9, 1000, &[1, 2, 3]);
        assert_eq!(out, [6, 0, 0x03, 0xe8, 0, 0, 3, 9, 1, 0, 0, 0, 1, 2, 3]);
        chunks_into(&mut out, 4, 1, 8, 0x0100_0000, &vec![5u8; CHUNK + 1]);
        assert_eq!(&out[1..4], &[0xff, 0xff, 0xff], "the extended time");
        assert_eq!(&out[12..16], &0x0100_0000u32.to_be_bytes());
        assert_eq!(out[16 + CHUNK], 0xc0 | 4, "the next chunk's header");
        assert_eq!(&out[17 + CHUNK..21 + CHUNK], &0x0100_0000u32.to_be_bytes());
        assert_eq!(out.len(), 16 + CHUNK + 5 + 1);
    }

    /// A server that shakes hands and then sends `evil`: the publisher refuses with an error, never panics or grows.
    fn against(evil: Vec<u8>) -> String {
        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = l.local_addr().unwrap().port();
        let server = std::thread::spawn(move || {
            let (mut c, _) = l.accept().unwrap();
            let mut c0c1 = vec![0u8; 1537];
            c.read_exact(&mut c0c1).unwrap();
            c.write_all(&[3]).unwrap();
            c.write_all(&[0u8; 3072]).unwrap();
            let mut c2 = vec![0u8; 1536];
            c.read_exact(&mut c2).unwrap();
            let _ = c.write_all(&evil);
            // open until the client hangs up (it refuses what it read): never closed under it while it still reads,
            // however slow a loaded machine makes it
            let _ = c.set_read_timeout(Some(Duration::from_secs(60)));
            let _ = c.read_to_end(&mut Vec::new());
        });
        let t = parse_url(&format!("rtmp://127.0.0.1:{port}/live")).unwrap();
        // (the refusal comes from what the server sent, not from a time: the wait is only a bound)
        let e = Publisher::connect(&t, "k", Duration::from_secs(60)).err().expect("refused").to_string();
        server.join().unwrap();
        e
    }

    /// A type-0 header on chunk stream 3: a command message of `len` bytes.
    fn header(len: u32) -> Vec<u8> {
        let l = len.to_be_bytes();
        vec![0x03, 0, 0, 0, l[1], l[2], l[3], 20, 0, 0, 0, 0]
    }

    /// A server that shakes hands (all of it with `full`, else only reads C0C1 and hangs up), sends `answer`, reads a
    /// moment and closes: the connect's error.
    fn closing(full: bool, answer: Vec<u8>) -> io::Error {
        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = l.local_addr().unwrap().port();
        let server = std::thread::spawn(move || {
            let (mut c, _) = l.accept().unwrap();
            let mut c0c1 = vec![0u8; 1537];
            c.read_exact(&mut c0c1).unwrap();
            if full {
                c.write_all(&[3]).unwrap();
                c.write_all(&[0u8; 3072]).unwrap();
                let mut c2 = vec![0u8; 1536];
                c.read_exact(&mut c2).unwrap();
                let _ = c.write_all(&answer);
                let _ = c.set_read_timeout(Some(Duration::from_millis(300)));
                let _ = c.read(&mut [0u8; 4096]);
            }
        });
        let t = parse_url(&format!("rtmp://127.0.0.1:{port}/live")).unwrap();
        let e = Publisher::connect(&t, "k", Duration::from_secs(20)).err().expect("not on the air");
        server.join().unwrap();
        e
    }

    /// The server's no is told apart from a network that dropped: an `_error` answer or an error status is a sure no
    /// (at the stage it came), a connection closed after the handshake and before the stream was taken a probable one,
    /// a connection closed during the handshake none at all (the network, or not an RTMP server).
    #[test]
    fn a_server_that_says_no_is_told_from_a_network_that_drops() {
        let answer = |values: &[Value]| {
            let b = amf0::encode(values);
            let mut m = header(b.len() as u32);
            m.extend(b);
            m
        };
        let info = |code: &str| Value::Object(vec![("level".into(), Value::String("error".into())), ("code".into(), Value::String(code.into()))]);
        let e = closing(true, answer(&[Value::String("_error".into()), Value::Number(1.0), Value::Null, info("NetConnection.Connect.Rejected")]));
        let r = refusal(&e).expect("a refusal");
        assert!(r.sure && r.stage == Stage::Connect && r.said == "NetConnection.Connect.Rejected", "{r:?}");
        assert!(said(&e).starts_with(cast_core::tr("key refused: the server refused the connection (check the address and the stream key)")));
        let e = closing(true, Vec::new());
        let r = refusal(&e).expect("a probable refusal");
        assert!(!r.sure && r.stage == Stage::Connect, "{r:?}");
        let e = closing(false, Vec::new());
        assert!(refusal(&e).is_none(), "a handshake cut short is the network's: {e}");
    }

    #[test]
    fn a_broken_server_is_refused() {
        // a new message inside an unfinished one (the length would underflow)
        let mut evil = header(300);
        evil.extend_from_slice(&[0u8; 128]);
        evil.extend(header(10));
        let e = against(evil);
        assert!(e.contains(cast_core::tr("the server began a message inside another")), "{e}");
        // a message bigger than any answer
        let e = against(header(0x00ff_ffff));
        assert!(e.contains(cast_core::tr("a message from the server is too big")), "{e}");
        // more chunk streams than allowed, each holding a part (ids from 64 up take the two-byte form)
        let mut evil = Vec::new();
        for id in 0..(MAX_STREAMS as u32 + 5) {
            let mut h = header(1000);
            h[0] = 0x00;
            h.insert(1, id as u8);
            evil.extend(h);
            evil.extend_from_slice(&[0u8; 128]);
        }
        let e = against(evil);
        assert!(e.contains(cast_core::tr("the server opened too many chunk streams")), "{e}");
        // within the streams allowed, more unfinished data than one message's worth
        let mut evil = Vec::new();
        for id in 0..40u32 {
            let mut h = header(60_000);
            h[0] = 0x00;
            h.insert(1, id as u8);
            evil.extend(h);
            evil.extend_from_slice(&[0u8; 128]);
        }
        for _ in 0..240 {
            for id in 0..40u32 {
                evil.extend([0xC0, id as u8]);
                evil.extend_from_slice(&[0u8; 128]);
            }
        }
        let e = against(evil);
        assert!(e.contains(cast_core::tr("the server sent too much unfinished data")), "{e}");
    }

    #[test]
    fn addresses_are_read_and_the_key_stays_out() {
        let t = parse_url("rtmp://live.example.net/app").unwrap();
        assert_eq!((t.host.as_str(), t.port, t.app.as_str()), ("live.example.net", 1935, "app"));
        let t = parse_url("rtmp://127.0.0.1:19350/live/").unwrap();
        assert_eq!((t.port, t.app.as_str(), t.tc_url.as_str()), (19350, "live", "rtmp://127.0.0.1:19350/live"));
        let t = parse_url("rtmps://live-api-s.facebook.com:443/rtmp/").unwrap();
        assert!(t.tls);
        assert_eq!((t.port, t.app.as_str(), t.tc_url.as_str()), (443, "rtmp", "rtmps://live-api-s.facebook.com:443/rtmp"));
        assert_eq!(parse_url("rtmps://a/b").unwrap().port, 443);
        assert!(parse_url("http://a/b").is_err());
        assert!(parse_url("rtmp://a").is_err());
        assert!(parse_url("rtmp://user@a/b").is_err(), "no credentials in the address");
    }
}
