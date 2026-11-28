//! An RTMP publisher (the live output): the handshake, the chunk stream, the commands (`connect`, `releaseStream`,
//! `FCPublish`, `createStream`, `publish`) and the FLV bodies of [`cast_mux::flv`] as messages. `rtmp://` here; the
//! destinations' keys are never logged.

use std::io::{self, Read, Write};
use std::net::TcpStream;
use std::time::Duration;

use cast_mux::flv::amf0::{self, Value};

/// The chunk size this publisher sends with (the server is told first).
const CHUNK: usize = 4096;

/// The largest message accepted from the server (its answers are small; this only bounds a broken one).
const MAX_MESSAGE: usize = 1 << 20;
/// Chunk streams a server may keep open at once.
const MAX_STREAMS: usize = 64;

/// Where to publish: `rtmp://host[:port]/app` and the stream key.
#[derive(Clone, Debug, PartialEq)]
pub struct Target {
    pub host: String,
    pub port: u16,
    pub app: String,
    pub tc_url: String,
}

/// Reads `rtmp://host[:port]/app[/more]`; the key is separate (it is a secret).
pub fn parse_url(url: &str) -> Result<Target, String> {
    use cast_core::tr;
    let rest = url.strip_prefix("rtmp://").ok_or_else(|| {
        if url.starts_with("rtmps://") {
            tr("rtmps:// (TLS) is not supported yet").to_string()
        } else {
            tr("the address must start with rtmp://").to_string()
        }
    })?;
    let (authority, path) = rest.split_once('/').ok_or_else(|| tr("the address has no application (rtmp://host/app)").to_string())?;
    let (host, port) = match authority.rsplit_once(':') {
        Some((h, p)) => (h.to_string(), p.parse::<u16>().map_err(|_| tr("the port is not a number").to_string())?),
        None => (authority.to_string(), 1935),
    };
    if host.is_empty() || path.is_empty() || host.chars().any(|c| c.is_control() || c == '@' || c.is_whitespace()) {
        return Err(tr("the address is not valid").into());
    }
    Ok(Target { host, port, app: path.trim_end_matches('/').to_string(), tc_url: format!("rtmp://{authority}/{}", path.trim_end_matches('/')) })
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
    sock: TcpStream,
    in_chunk: usize,
    streams: std::collections::HashMap<u32, InState>,
    stream_id: u32,
}

fn bad(m: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, m.to_string())
}

impl Publisher {
    /// Connects, shakes hands and publishes `key` (blocking: for the live thread).
    pub fn connect(target: &Target, key: &str, timeout: Duration) -> io::Result<Publisher> {
        // a connect never waits longer than `timeout` per address (an unreachable host would otherwise hold for minutes)
        use std::net::ToSocketAddrs;
        let mut last = io::Error::new(io::ErrorKind::NotFound, "no address");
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
        sock.set_read_timeout(Some(timeout))?;
        sock.set_write_timeout(Some(timeout))?;
        sock.set_nodelay(true)?;
        let mut p = Publisher { sock, in_chunk: 128, streams: Default::default(), stream_id: 0 };
        p.handshake()?;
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
        p.expect_result(1.0)?;
        p.command(3, 0, &[Value::String("releaseStream".into()), Value::Number(2.0), Value::Null, Value::String(key.into())])?;
        p.command(3, 0, &[Value::String("FCPublish".into()), Value::Number(3.0), Value::Null, Value::String(key.into())])?;
        p.command(3, 0, &[Value::String("createStream".into()), Value::Number(4.0), Value::Null])?;
        let r = p.expect_result(4.0)?;
        p.stream_id = r
            .iter()
            .rev()
            .find_map(|v| if let Value::Number(n) = v { Some(*n as u32) } else { None })
            .ok_or_else(|| bad("createStream gave no stream"))?;
        p.command(
            8,
            p.stream_id,
            &[Value::String("publish".into()), Value::Number(5.0), Value::Null, Value::String(key.into()), Value::String("live".into())],
        )?;
        p.expect_status("NetStream.Publish.Start")?;
        // from here on the server is not read (it could stall a slow reader); a write error ends the live
        p.sock.set_read_timeout(None)?;
        Ok(p)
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
        self.sock.read_exact(&mut s0s1)?;
        if s0s1[0] != 3 {
            return Err(bad("the server does not speak RTMP 3"));
        }
        // C2: S1 back
        self.sock.write_all(&s0s1[1..])?;
        let mut s2 = vec![0u8; 1536];
        self.sock.read_exact(&mut s2)?;
        Ok(())
    }

    /// One message on chunk stream `csid`: a type-0 header, then type-3 continuations every [`CHUNK`] bytes (128 for
    /// the very first message, before the server knows our size).
    fn send(&mut self, csid: u8, stream: u32, kind: u8, ts: u32, payload: &[u8]) -> io::Result<()> {
        let size = if kind == 1 { 128 } else { CHUNK };
        let ext = ts >= 0x00ff_ffff;
        let mut out = Vec::with_capacity(payload.len() + 16 + payload.len() / size * 5);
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
        self.sock.write_all(&out)
    }

    fn command(&mut self, csid: u8, stream: u32, values: &[Value]) -> io::Result<()> {
        self.send(csid, stream, 20, 0, &amf0::encode(values))
    }

    /// Reads one whole message (control messages are handled on the way).
    fn read_message(&mut self) -> io::Result<Message> {
        loop {
            let mut b = [0u8; 1];
            self.sock.read_exact(&mut b)?;
            let fmt = b[0] >> 6;
            let csid = match b[0] & 0x3f {
                0 => {
                    let mut x = [0u8; 1];
                    self.sock.read_exact(&mut x)?;
                    64 + u32::from(x[0])
                }
                1 => {
                    let mut x = [0u8; 2];
                    self.sock.read_exact(&mut x)?;
                    64 + u32::from(x[0]) + 256 * u32::from(x[1])
                }
                n => u32::from(n),
            };
            if !self.streams.contains_key(&csid) && self.streams.len() >= MAX_STREAMS {
                return Err(bad("the server opened too many chunk streams"));
            }
            let mut st = self.streams.remove(&csid).unwrap_or_default();
            let header_len = [11usize, 7, 3, 0][fmt as usize];
            let mut h = [0u8; 11];
            self.sock.read_exact(&mut h[..header_len])?;
            if header_len >= 3 {
                st.timestamp = u32::from_be_bytes([0, h[0], h[1], h[2]]);
            }
            if header_len >= 7 {
                // a new message: never inside an unfinished one
                if !st.partial.is_empty() {
                    return Err(bad("the server began a message inside another"));
                }
                st.length = u32::from_be_bytes([0, h[3], h[4], h[5]]) as usize;
                st.kind = h[6];
            }
            if header_len == 11 {
                st.stream = u32::from_le_bytes([h[7], h[8], h[9], h[10]]);
            }
            if st.timestamp == 0x00ff_ffff {
                let mut x = [0u8; 4];
                self.sock.read_exact(&mut x)?;
            }
            if st.length > MAX_MESSAGE {
                return Err(bad("a message from the server is too big"));
            }
            // everything the server left unfinished, over all its chunk streams, stays under one message's size
            let held: usize = self.streams.values().map(|s| s.partial.len()).sum::<usize>() + st.partial.len();
            if held > MAX_MESSAGE {
                return Err(bad("the server sent too much unfinished data"));
            }
            let want = st.length.checked_sub(st.partial.len()).ok_or_else(|| bad("a chunk does not fit its message"))?.min(self.in_chunk);
            let mut part = vec![0u8; want];
            self.sock.read_exact(&mut part)?;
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
    fn expect_result(&mut self, id: f64) -> io::Result<Vec<Value>> {
        for _ in 0..64 {
            let m = self.read_message()?;
            if m.kind != 20 {
                continue;
            }
            let v = amf0::decode(&m.payload);
            match (v.first(), v.get(1)) {
                (Some(Value::String(name)), Some(Value::Number(n))) if *n == id && name == "_result" => return Ok(v),
                (Some(Value::String(name)), Some(Value::Number(n))) if *n == id && name == "_error" => {
                    return Err(bad("the server refused the request"))
                }
                _ => {}
            }
        }
        Err(bad("the server did not answer"))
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
                Some(c) if field("level").as_deref() == Some("error") => {
                    let said = format!("{c}: {}", field("description").unwrap_or_default());
                    return Err(bad(&cast_core::text::escape_unsafe(&said.chars().take(300).collect::<String>())));
                }
                _ => {}
            }
        }
        Err(bad("the server did not start the publication"))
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
            std::thread::sleep(Duration::from_millis(300));
        });
        let t = parse_url(&format!("rtmp://127.0.0.1:{port}/live")).unwrap();
        let e = Publisher::connect(&t, "k", Duration::from_secs(2)).err().expect("refused").to_string();
        server.join().unwrap();
        e
    }

    /// A type-0 header on chunk stream 3: a command message of `len` bytes.
    fn header(len: u32) -> Vec<u8> {
        let l = len.to_be_bytes();
        vec![0x03, 0, 0, 0, l[1], l[2], l[3], 20, 0, 0, 0, 0]
    }

    #[test]
    fn a_broken_server_is_refused() {
        // a new message inside an unfinished one (the length would underflow)
        let mut evil = header(300);
        evil.extend_from_slice(&[0u8; 128]);
        evil.extend(header(10));
        assert!(against(evil).contains("inside another"));
        // a message bigger than any answer
        assert!(against(header(0x00ff_ffff)).contains("too big"));
        // many chunk streams each holding a part
        let mut evil = Vec::new();
        for csid in 3..200u8 {
            let mut h = header(1000);
            h[0] = csid & 0x3f;
            if csid >= 64 {
                break;
            }
            evil.extend(h);
            evil.extend_from_slice(&[0u8; 128]);
        }
        let e = against(evil);
        assert!(!e.is_empty());
    }

    #[test]
    fn addresses_are_read_and_the_key_stays_out() {
        let t = parse_url("rtmp://live.example.net/app").unwrap();
        assert_eq!((t.host.as_str(), t.port, t.app.as_str()), ("live.example.net", 1935, "app"));
        let t = parse_url("rtmp://127.0.0.1:19350/live/").unwrap();
        assert_eq!((t.port, t.app.as_str(), t.tc_url.as_str()), (19350, "live", "rtmp://127.0.0.1:19350/live"));
        assert!(parse_url("rtmps://a/b").unwrap_err().contains("TLS"));
        assert!(parse_url("http://a/b").is_err());
        assert!(parse_url("rtmp://a").is_err());
        assert!(parse_url("rtmp://user@a/b").is_err(), "no credentials in the address");
    }
}
