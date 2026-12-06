//! Control by the phone (the "Controle" page's "Controle pelo celular"): a small page served by the app itself on the
//! local network, over HTTPS with a certificate made on this computer, with Record, Stop, Mark and the scenes. Off by
//! default; while on, only addresses of the local network (and this machine) are answered, never the internet.
//!
//! Pairing: the page shows nothing of the studio until a phone is paired. The window shows a QR code (the page's
//! address with a one-time secret after `#`, which the browser never sends in a request) and a 6-digit code for typing;
//! both last 2 minutes, are used once, and five wrong tries of a code make a new one. A right code is not enough: the
//! person confirms the pairing in the window. A paired phone gets a token of its own (256 random bits; only its SHA-256
//! is kept, in a private file), which it sends with every request; the window lists the phones and revokes them at
//! once. Starting (or resuming) a recording from a phone **always** asks the person in the window ([`question`]), whatever
//! the service's own consent setting: capturing is the person's decision, never a phone's alone. A question lasts
//! [`QUESTION_LASTS`] and counts only while whoever asked may still ask ([`Still`]): a yes given after the phone was
//! revoked, or the control turned off, starts nothing.
//!
//! Limits: 8 connections at once, a request whole within 5 s (8 kB of head, 4 kB of body), five failed tries (wrong
//! codes or tokens) from an address block it for 10 minutes, a paired phone's actions at most 3 a second.

use std::collections::HashMap;
use std::io::{Read, Write};
use std::net::{IpAddr, Ipv4Addr, TcpListener, TcpStream};
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{mpsc, Arc, Mutex};
use std::time::{Duration, Instant};

use base64::Engine as _;
use cast_core::{tr, trf};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};

/// The port the page is served on, by default.
pub const DEFAULT_PORT: u16 = 4460;
/// How long a pairing code lasts.
pub const PAIR_VALID: Duration = Duration::from_secs(120);
/// Wrong tries of one code (from anywhere) before it is replaced.
pub const CODE_TRIES: u32 = 5;
/// Failed tries (wrong codes, wrong tokens) from one address before it is blocked, and for how long.
pub const FAILS_ALLOWED: u32 = 5;
pub const BLOCK_FOR: Duration = Duration::from_secs(600);
/// Connections at once.
pub const MAX_CLIENTS: usize = 8;
const MAX_HEAD: usize = 8 << 10;
const MAX_BODY: usize = 4 << 10;
#[cfg(not(test))]
const READ_WITHIN: Duration = Duration::from_secs(5);
#[cfg(test)]
const READ_WITHIN: Duration = Duration::from_millis(1500);
/// How long a request waits for the person (a pairing, a recording to start) or the studio.
const ANSWER_WITHIN: Duration = Duration::from_secs(60);
/// How long the window's question stays: less than the phone waits, so no answer comes after the phone gave up.
pub const QUESTION_LASTS: Duration = Duration::from_secs(55);
/// After a "no", the same phone is not heard about recording for this long (it cannot keep the question in the way).
pub const AFTER_NO: Duration = Duration::from_secs(20);
/// A paired phone's actions: a burst of 5, then 3 a second.
const BURST: f64 = 5.0;
const PER_SECOND: f64 = 3.0;

fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// Where the control's files are: `$XDG_CONFIG_HOME/kalango/cast/celular/` (0700).
pub fn default_dir() -> PathBuf {
    gtk::glib::user_config_dir().join("kalango").join("cast").join("celular")
}

/// Writes a private file (0600, beside and renamed, never through a link), its folder made private.
fn private_write(path: &Path, body: &[u8]) -> std::io::Result<()> {
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
        let _ = std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700));
    }
    let tmp = path.with_extension("tmp");
    let _ = std::fs::remove_file(&tmp);
    let mut f = std::fs::OpenOptions::new().write(true).create_new(true).mode(0o600).custom_flags(libc::O_NOFOLLOW).open(&tmp)?;
    f.write_all(body)?;
    f.sync_all()?;
    std::fs::rename(tmp, path)
}

/// A private file's bytes: a regular file of ours, not a link, at most `max` bytes.
fn private_read(path: &Path, max: u64) -> Option<Vec<u8>> {
    let meta = std::fs::symlink_metadata(path).ok()?;
    if !meta.is_file() || meta.len() > max {
        return None;
    }
    std::fs::read(path).ok()
}

/// The person's choices: on or off (off by default), and the port.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Settings {
    #[serde(default)]
    pub enabled: bool,
    #[serde(default = "default_port")]
    pub port: u16,
}

fn default_port() -> u16 {
    DEFAULT_PORT
}

impl Default for Settings {
    fn default() -> Settings {
        Settings { enabled: false, port: DEFAULT_PORT }
    }
}

impl Settings {
    pub fn load(dir: &Path) -> Settings {
        private_read(&dir.join("ajustes.json"), 4096)
            .and_then(|b| serde_json::from_slice::<Settings>(&b).ok())
            .filter(|s| s.port >= 1024)
            .unwrap_or_default()
    }

    pub fn save(&self, dir: &Path) -> std::io::Result<()> {
        private_write(&dir.join("ajustes.json"), &serde_json::to_vec_pretty(self).map_err(std::io::Error::other)?)
    }
}

/// A paired phone: its name, the SHA-256 of its token (the token itself is only on the phone), when it was paired and
/// last used, from where.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Device {
    pub id: String,
    pub name: String,
    pub token_sha256: String,
    pub paired: i64,
    #[serde(default)]
    pub last_used: Option<i64>,
    #[serde(default)]
    pub last_ip: Option<String>,
}

fn now_s() -> i64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs() as i64).unwrap_or(0)
}

fn sha256_hex(s: &str) -> String {
    Sha256::digest(s.as_bytes()).iter().map(|b| format!("{b:02x}")).collect()
}

/// `N` random bytes as base64url (from the kernel's generator; None without it: nothing is made then).
fn random_text<const N: usize>() -> Option<String> {
    crate::obsws::random_bytes::<N>().map(|b| base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(b))
}

/// The certificate the page is served with: made here once (ECDSA P-256, self-signed, for this computer's local
/// addresses), kept private; its SHA-256 is what the person compares with what the phone's browser shows.
pub struct Identity {
    pub cert_der: Vec<u8>,
    pub key_der: Vec<u8>,
    /// "AB:CD:…" (the SHA-256 of the certificate, the first 8 bytes: what a person compares).
    pub fingerprint: String,
}

/// The fingerprint a person reads: the certificate's SHA-256, its first 8 bytes in hex pairs.
pub fn fingerprint(cert_der: &[u8]) -> String {
    Sha256::digest(cert_der).iter().take(8).map(|b| format!("{b:02X}")).collect::<Vec<_>>().join(":")
}

impl Identity {
    /// The kept certificate when it was made for these `names` (the local addresses), else a new one (kept).
    pub fn load_or_make(dir: &Path, names: &[String]) -> Result<Identity, String> {
        let kept = (|| {
            let cert_der = private_read(&dir.join("certificado.der"), 16 << 10)?;
            let key_der = private_read(&dir.join("chave.der"), 16 << 10)?;
            let kept_names: Vec<String> = serde_json::from_slice(&private_read(&dir.join("nomes.json"), 4096)?).ok()?;
            (kept_names == names).then(|| Identity { fingerprint: fingerprint(&cert_der), cert_der, key_der })
        })();
        if let Some(i) = kept {
            return Ok(i);
        }
        let key = rcgen::KeyPair::generate_for(&rcgen::PKCS_ECDSA_P256_SHA256).map_err(|e| e.to_string())?;
        let mut params = rcgen::CertificateParams::new(names.to_vec()).map_err(|e| e.to_string())?;
        params.distinguished_name.push(rcgen::DnType::CommonName, "Kalango Cast");
        let cert = params.self_signed(&key).map_err(|e| e.to_string())?;
        let (cert_der, key_der) = (cert.der().to_vec(), key.serialize_der());
        let io = |e: std::io::Error| e.to_string();
        private_write(&dir.join("chave.der"), &key_der).map_err(io)?;
        private_write(&dir.join("certificado.der"), &cert_der).map_err(io)?;
        private_write(&dir.join("nomes.json"), &serde_json::to_vec(names).map_err(|e| e.to_string())?).map_err(io)?;
        Ok(Identity { fingerprint: fingerprint(&cert_der), cert_der, key_der })
    }

    fn tls(&self) -> Result<Arc<rustls::ServerConfig>, String> {
        let cert = rustls_pki_types::CertificateDer::from(self.cert_der.clone());
        let key = rustls_pki_types::PrivateKeyDer::Pkcs8(rustls_pki_types::PrivatePkcs8KeyDer::from(self.key_der.clone()));
        let c = rustls::ServerConfig::builder_with_provider(Arc::new(rustls::crypto::ring::default_provider()))
            .with_safe_default_protocol_versions()
            .map_err(|e| e.to_string())?
            .with_no_client_auth()
            .with_single_cert(vec![cert], key)
            .map_err(|e| e.to_string())?;
        Ok(Arc::new(c))
    }
}

/// This computer's addresses on the local network (private IPv4, up, not the loopback), from the kernel.
pub fn lan_addresses() -> Vec<Ipv4Addr> {
    let mut out = Vec::new();
    let mut list: *mut libc::ifaddrs = std::ptr::null_mut();
    // SAFETY: getifaddrs fills `list` with a linked list the kernel's answer made; it is walked read-only and freed once.
    unsafe {
        if libc::getifaddrs(&mut list) != 0 {
            return out;
        }
        let mut at = list;
        while !at.is_null() {
            let ifa = &*at;
            let up = ifa.ifa_flags & (libc::IFF_UP as u32) != 0 && ifa.ifa_flags & (libc::IFF_LOOPBACK as u32) == 0;
            if up && !ifa.ifa_addr.is_null() && i32::from((*ifa.ifa_addr).sa_family) == libc::AF_INET {
                let sin = &*(ifa.ifa_addr as *const libc::sockaddr_in);
                let ip = Ipv4Addr::from(u32::from_be(sin.sin_addr.s_addr));
                if ip.is_private() && !out.contains(&ip) {
                    out.push(ip);
                }
            }
            at = ifa.ifa_next;
        }
        libc::freeifaddrs(list);
    }
    // the home or office network's first (192.168/16, then 10/8), the 172.16/12 ones last (containers' bridges)
    out.sort_by_key(|ip| match ip.octets() {
        [192, 168, ..] => 0,
        [10, ..] => 1,
        _ => 2,
    });
    out
}

/// The names the certificate is made for: the local addresses, this machine's.
pub fn certificate_names(lan: &[Ipv4Addr]) -> Vec<String> {
    let mut v: Vec<String> = lan.iter().map(|ip| ip.to_string()).collect();
    v.push("127.0.0.1".into());
    v.push("localhost".into());
    v
}

/// A pairing offer: the 6-digit code typed on the phone, the secret the QR code carries, when it was made, how many
/// wrong tries it took, and whether it was used.
#[derive(Clone, Debug)]
pub struct Pairing {
    pub code: String,
    pub secret: String,
    made: Instant,
    wrong: u32,
    used: bool,
}

impl Pairing {
    /// A new offer (None without the kernel's randomness: no offer then, never a predictable one).
    pub fn new() -> Option<Pairing> {
        let b = crate::obsws::random_bytes::<8>()?;
        let n = u64::from_le_bytes(b) % 1_000_000;
        Some(Pairing { code: format!("{n:06}"), secret: random_text::<16>()?, made: Instant::now(), wrong: 0, used: false })
    }

    pub fn left(&self) -> Duration {
        PAIR_VALID.saturating_sub(self.made.elapsed())
    }

    /// Whether the offer can still be used: in time, not used, not tried too often.
    pub fn open(&self) -> bool {
        !self.used && self.wrong < CODE_TRIES && !self.left().is_zero()
    }

    /// Whether `given` is the code or the secret (spaces in a typed code do not count); constant time.
    fn matches(&self, given: &str) -> bool {
        let typed: String = given.chars().filter(|c| !c.is_whitespace()).collect();
        crate::obsws::same(&typed, &self.code) | crate::obsws::same(given, &self.secret)
    }
}

/// What the page asks the studio (the window answers on the GTK thread).
#[derive(Clone, Debug, PartialEq)]
pub enum Action {
    Status,
    Record,
    Stop,
    Mark,
    Scene(usize),
}

/// Whether who asked may still ask, looked at again when the person answers: the control still on, the phone still paired.
pub type Still = Arc<dyn Fn() -> bool + Send + Sync>;

pub enum Ask {
    /// A phone with the right code wants to be paired: the person says yes or no in the window.
    Pair { name: String, ip: IpAddr, still: Still, reply: mpsc::Sender<bool> },
    /// A paired phone (`id`; `device`, its name) asks something of the studio.
    Act { id: String, device: String, action: Action, still: Still, reply: mpsc::Sender<Result<Value, String>> },
}

/// What the person is asked before a phone's action is done.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Question {
    Start,
    Resume,
}

/// The question a phone's `action` needs first: everything that would make the studio capture (again) asks, always.
pub fn question(action: &Action, recording: bool, paused: bool) -> Option<Question> {
    match action {
        Action::Record if !recording => Some(Question::Start),
        Action::Record if paused => Some(Question::Resume),
        Action::Record | Action::Status | Action::Stop | Action::Mark | Action::Scene(_) => None,
    }
}

/// The window's questions about the phones: one at a time, and a phone told "no" waits before it may ask again.
#[derive(Default)]
pub struct Questions {
    open: std::cell::Cell<bool>,
    refused: std::cell::RefCell<HashMap<String, Instant>>,
}

impl Questions {
    /// Takes the window's one question for `who` (a phone's id, or none for a pairing); why not, when it cannot have it.
    pub fn take(&self, who: Option<&str>, now: Instant) -> Result<(), String> {
        let mut refused = self.refused.borrow_mut();
        refused.retain(|_, t| now.duration_since(*t) < AFTER_NO);
        if who.is_some_and(|w| refused.contains_key(w)) {
            return Err(tr("The person just said no: wait a little before asking again.").into());
        }
        if self.open.replace(true) {
            return Err(tr("Another question is open on the computer: answer it first.").into());
        }
        Ok(())
    }

    /// The question is over; `yes` the person's answer (anything else is a no).
    pub fn done(&self, who: Option<&str>, yes: bool, now: Instant) {
        self.open.set(false);
        if let (Some(w), false) = (who, yes) {
            self.refused.borrow_mut().insert(w.to_string(), now);
        }
    }
}

/// What the server and the window share: the paired phones (kept in `devices.json`), the pairing offer, the failed
/// tries by address, each phone's action budget.
pub struct Shared {
    dir: PathBuf,
    devices: Mutex<Vec<Device>>,
    pairing: Mutex<Option<Pairing>>,
    fails: Mutex<HashMap<IpAddr, (u32, Instant)>>,
    buckets: Mutex<HashMap<String, (f64, Instant)>>,
    /// Counts the changes the window shows (a phone paired, used, revoked; a new offer).
    pub changed: AtomicU64,
}

impl Shared {
    pub fn new(dir: &Path) -> Arc<Shared> {
        let devices = private_read(&dir.join("aparelhos.json"), 256 << 10).and_then(|b| serde_json::from_slice(&b).ok()).unwrap_or_default();
        Arc::new(Shared {
            dir: dir.to_path_buf(),
            devices: Mutex::new(devices),
            // (none until the page showing it is seen)
            pairing: Mutex::new(None),
            fails: Mutex::new(HashMap::new()),
            buckets: Mutex::new(HashMap::new()),
            changed: AtomicU64::new(0),
        })
    }

    pub fn devices(&self) -> Vec<Device> {
        lock(&self.devices).clone()
    }

    fn save_devices(&self, list: &[Device]) {
        if let Ok(b) = serde_json::to_vec_pretty(list) {
            let _ = private_write(&self.dir.join("aparelhos.json"), &b);
        }
        self.changed.fetch_add(1, Ordering::AcqRel);
    }

    /// Revokes a phone at once (its next request is refused).
    pub fn revoke(&self, id: &str) {
        let mut list = lock(&self.devices);
        list.retain(|d| d.id != id);
        self.save_devices(&list);
    }

    /// The pairing offer now (a new one once it expired, was used or tried too often).
    pub fn pairing(&self) -> Option<Pairing> {
        let mut p = lock(&self.pairing);
        if p.as_ref().is_none_or(|p| !p.open()) {
            *p = Pairing::new();
            self.changed.fetch_add(1, Ordering::AcqRel);
        }
        p.clone()
    }

    /// Whether `ip` is blocked for its failed tries.
    fn blocked(&self, ip: IpAddr) -> bool {
        let mut f = lock(&self.fails);
        match f.get(&ip) {
            Some((_, since)) if since.elapsed() >= BLOCK_FOR => {
                f.remove(&ip);
                false
            }
            Some((n, _)) => *n >= FAILS_ALLOWED,
            None => false,
        }
    }

    fn failed(&self, ip: IpAddr) {
        let mut f = lock(&self.fails);
        // (an address table that cannot grow without end: the oldest go)
        if f.len() > 4096 {
            f.retain(|_, (_, since)| since.elapsed() < BLOCK_FOR);
        }
        let e = f.entry(ip).or_insert((0, Instant::now()));
        e.0 += 1;
        e.1 = Instant::now();
    }

    /// A pairing try with `given`: Ok(()) when it is the offer's code (the offer is used: no second phone with it),
    /// else why not.
    fn try_code(&self, given: &str) -> Result<(), Refusal> {
        let mut slot = lock(&self.pairing);
        let Some(p) = slot.as_mut().filter(|p| p.open()) else { return Err(Refusal::Expired) };
        if p.matches(given) {
            p.used = true;
            Ok(())
        } else {
            p.wrong += 1;
            if p.wrong >= CODE_TRIES {
                self.changed.fetch_add(1, Ordering::AcqRel);
            }
            Err(Refusal::WrongCode)
        }
    }

    /// A new phone, paired: its token (only its SHA-256 is kept).
    fn add(&self, name: &str, ip: IpAddr) -> Option<(String, String)> {
        let token = random_text::<32>()?;
        let id = random_text::<6>()?;
        let mut list = lock(&self.devices);
        list.push(Device {
            id: id.clone(),
            name: name.to_string(),
            token_sha256: sha256_hex(&token),
            paired: now_s(),
            last_used: Some(now_s()),
            last_ip: Some(ip.to_string()),
        });
        self.save_devices(&list);
        drop(list);
        // the offer was used: the next one is made when the page shows it
        *lock(&self.pairing) = None;
        Some((id, token))
    }

    /// The paired phone whose token is `token` (every one compared, in constant time), marked as used now from `ip`.
    fn who(&self, token: &str, ip: IpAddr) -> Option<Device> {
        let hash = sha256_hex(token);
        let mut list = lock(&self.devices);
        let mut found = None;
        for (i, d) in list.iter().enumerate() {
            if crate::obsws::same(&d.token_sha256, &hash) {
                found = Some(i);
            }
        }
        let i = found?;
        let now = now_s();
        let d = &mut list[i];
        let ip_s = ip.to_string();
        // kept on disk at most once a minute (the page asks every second)
        let save = d.last_used.is_none_or(|t| now - t >= 60) || d.last_ip.as_deref() != Some(ip_s.as_str());
        d.last_used = Some(now);
        d.last_ip = Some(ip_s);
        let out = d.clone();
        if save {
            self.save_devices(&list);
        }
        Some(out)
    }

    /// Whether the phone `id` is (still) paired.
    pub fn paired(&self, id: &str) -> bool {
        lock(&self.devices).iter().any(|d| d.id == id)
    }

    /// Takes one action from the phone's budget (a burst of 5, then 3 a second); false when it has none left.
    fn spend(&self, id: &str) -> bool {
        let mut b = lock(&self.buckets);
        let e = b.entry(id.to_string()).or_insert((BURST, Instant::now()));
        e.0 = (e.0 + e.1.elapsed().as_secs_f64() * PER_SECOND).min(BURST);
        e.1 = Instant::now();
        if e.0 >= 1.0 {
            e.0 -= 1.0;
            true
        } else {
            false
        }
    }
}

/// Why a request is refused.
#[derive(Debug, PartialEq)]
enum Refusal {
    Expired,
    WrongCode,
}

/// A request as read: method, path, the bearer token, the body.
#[derive(Debug, Default, PartialEq)]
pub struct Request {
    pub method: String,
    pub path: String,
    pub token: Option<String>,
    /// `Host`, `Origin` and `Content-Type`, as sent (for the checks against other sites' pages).
    pub host: Option<String>,
    pub origin: Option<String>,
    pub content_type: Option<String>,
    pub body: Vec<u8>,
}

/// Reads one HTTP/1.1 request: the head (at most 8 kB) and a body of `Content-Length` (at most 4 kB); chunked bodies,
/// missing lengths on a body, and anything malformed are refused.
pub fn read_request(r: &mut impl Read) -> Result<Request, &'static str> {
    let mut head = Vec::with_capacity(1024);
    let mut byte = [0u8; 1];
    while !head.ends_with(b"\r\n\r\n") {
        if head.len() >= MAX_HEAD {
            return Err("head too long");
        }
        match r.read(&mut byte) {
            Ok(0) => return Err("closed"),
            Ok(_) => head.push(byte[0]),
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
            Err(_) => return Err("read"),
        }
    }
    let text = std::str::from_utf8(&head).map_err(|_| "not text")?;
    let mut lines = text.split("\r\n");
    let mut first = lines.next().ok_or("no request line")?.split(' ');
    let (method, path, version) = (first.next().ok_or("method")?, first.next().ok_or("path")?, first.next().ok_or("version")?);
    if !version.starts_with("HTTP/1.") || first.next().is_some() || !path.starts_with('/') {
        return Err("bad request line");
    }
    let mut req = Request { method: method.to_string(), path: path.to_string(), ..Request::default() };
    let mut length = None;
    for l in lines.filter(|l| !l.is_empty()) {
        let (k, v) = l.split_once(':').ok_or("bad header")?;
        let (k, v) = (k.trim().to_ascii_lowercase(), v.trim());
        match k.as_str() {
            "content-length" => length = Some(v.parse::<usize>().map_err(|_| "bad length")?),
            "transfer-encoding" => return Err("chunked bodies are not taken"),
            "authorization" => req.token = v.strip_prefix("Bearer ").map(|t| t.trim().to_string()),
            "host" => req.host = Some(v.to_string()),
            "origin" => req.origin = Some(v.to_string()),
            "content-type" => req.content_type = Some(v.to_ascii_lowercase()),
            _ => {}
        }
    }
    let n = length.unwrap_or(0);
    if n > MAX_BODY {
        return Err("body too long");
    }
    req.body = vec![0; n];
    r.read_exact(&mut req.body).map_err(|_| "body cut short")?;
    Ok(req)
}

/// A response: status, type, body.
pub struct Response {
    pub status: u16,
    pub kind: &'static str,
    pub body: Vec<u8>,
    /// The page's scripts and styles may run only with this (Content-Security-Policy).
    nonce: Option<String>,
}

fn json_response(status: u16, v: Value) -> Response {
    Response { status, kind: "application/json", body: v.to_string().into_bytes(), nonce: None }
}

fn reason(status: u16) -> &'static str {
    match status {
        200 => "OK",
        400 => "Bad Request",
        401 => "Unauthorized",
        403 => "Forbidden",
        404 => "Not Found",
        405 => "Method Not Allowed",
        410 => "Gone",
        415 => "Unsupported Media Type",
        429 => "Too Many Requests",
        503 => "Service Unavailable",
        _ => "Error",
    }
}

impl Response {
    pub fn bytes(&self) -> Vec<u8> {
        let csp = match &self.nonce {
            Some(n) => format!(
                "default-src 'none'; script-src 'nonce-{n}'; style-src 'nonce-{n}'; connect-src 'self'; base-uri 'none'; form-action 'none'; frame-ancestors 'none'"
            ),
            None => "default-src 'none'; frame-ancestors 'none'".to_string(),
        };
        let mut out = format!(
            "HTTP/1.1 {} {}\r\nContent-Type: {}\r\nContent-Length: {}\r\nCache-Control: no-store\r\nX-Content-Type-Options: nosniff\r\nReferrer-Policy: no-referrer\r\nX-Frame-Options: DENY\r\nContent-Security-Policy: {csp}\r\nConnection: close\r\n\r\n",
            self.status,
            reason(self.status),
            self.kind,
            self.body.len()
        )
        .into_bytes();
        out.extend_from_slice(&self.body);
        out
    }
}

/// A name for a phone: what the page sent, without control characters, at most 40 characters, or "Celular".
fn device_name(given: &str) -> String {
    let n: String = given.chars().filter(|c| !c.is_control()).take(40).collect::<String>().trim().to_string();
    if n.is_empty() {
        tr("Phone").to_string()
    } else {
        n
    }
}

/// Answers a request from `ip` (a local address: the server checked it). `off`: the control was turned off meanwhile.
pub fn route(req: &Request, ip: IpAddr, shared: &Arc<Shared>, ask: &async_channel::Sender<Ask>, off: &Arc<AtomicBool>) -> Response {
    let refused = |status: u16, why: &str| json_response(status, json!({"error": why}));
    // another site's page in a browser on this network: a request it makes carries its own Origin (refused), and a
    // POST from it without a preflight could only be a form's (not JSON: refused)
    if let Some(origin) = &req.origin {
        let from = origin.strip_prefix("https://").unwrap_or("");
        if req.host.as_deref() != Some(from) {
            return refused(403, "origin");
        }
    }
    if req.method == "POST" && !req.content_type.as_deref().is_some_and(|c| c.starts_with("application/json")) {
        return refused(415, "content type");
    }
    if shared.blocked(ip) {
        return refused(429, tr("Too many failed tries from this address: wait 10 minutes."));
    }
    match (req.method.as_str(), req.path.as_str()) {
        ("GET", "/") => page(),
        ("POST", "/pair") => {
            let v: Value = serde_json::from_slice(&req.body).unwrap_or(Value::Null);
            let code = v["code"].as_str().unwrap_or_default();
            match shared.try_code(code) {
                Err(Refusal::Expired) => refused(410, tr("This code is no longer valid: use the one on the computer now.")),
                Err(Refusal::WrongCode) => {
                    shared.failed(ip);
                    refused(403, tr("Wrong code."))
                }
                Ok(()) => {
                    let name = device_name(v["name"].as_str().unwrap_or_default());
                    let (tx, rx) = mpsc::channel();
                    let still: Still = {
                        let off = off.clone();
                        Arc::new(move || !off.load(Ordering::Acquire))
                    };
                    if ask.send_blocking(Ask::Pair { name: name.clone(), ip, still: still.clone(), reply: tx }).is_err() {
                        return refused(503, tr("Kalango Cast is closing."));
                    }
                    match rx.recv_timeout(ANSWER_WITHIN) {
                        // (turned off while the question was open: nothing is paired)
                        Ok(true) if still() => match shared.add(&name, ip) {
                            Some((id, token)) => json_response(200, json!({"token": token, "id": id, "name": name})),
                            None => refused(503, tr("This computer gave no randomness: nothing was paired.")),
                        },
                        _ => refused(403, tr("The pairing was not confirmed on the computer.")),
                    }
                }
            }
        }
        (_, "/pair") | (_, "/") => refused(405, "method"),
        (method, path @ ("/status" | "/action")) => {
            let Some(device) = req.token.as_deref().and_then(|t| shared.who(t, ip)) else {
                shared.failed(ip);
                return refused(401, tr("This phone is not paired (or was revoked): pair it again."));
            };
            if !shared.spend(&device.id) {
                return refused(429, tr("Too many requests: slow down."));
            }
            let action = match (method, path) {
                ("GET", "/status") => Action::Status,
                ("POST", "/action") => {
                    let v: Value = serde_json::from_slice(&req.body).unwrap_or(Value::Null);
                    match (v["action"].as_str(), v["index"].as_u64()) {
                        (Some("record"), _) => Action::Record,
                        (Some("stop"), _) => Action::Stop,
                        (Some("mark"), _) => Action::Mark,
                        (Some("scene"), Some(i)) if i < 64 => Action::Scene(i as usize),
                        _ => return refused(400, "action"),
                    }
                }
                _ => return refused(405, "method"),
            };
            let (tx, rx) = mpsc::channel();
            let still: Still = {
                let (shared, off, id) = (shared.clone(), off.clone(), device.id.clone());
                Arc::new(move || !off.load(Ordering::Acquire) && shared.paired(&id))
            };
            if ask.send_blocking(Ask::Act { id: device.id.clone(), device: device.name.clone(), action, still, reply: tx }).is_err() {
                return refused(503, tr("Kalango Cast is closing."));
            }
            match rx.recv_timeout(ANSWER_WITHIN) {
                Ok(Ok(v)) => json_response(200, v),
                Ok(Err(why)) => json_response(200, json!({"error": why})),
                Err(_) => refused(503, tr("The studio did not answer.")),
            }
        }
        _ => refused(404, "not found"),
    }
}

/// The page (texts in the person's language, put in as JSON: never as markup).
fn page() -> Response {
    let nonce = random_text::<16>().unwrap_or_default();
    let texts = json!({
        "title": tr("Kalango Cast · control"),
        "pair": tr("Pair this phone"),
        "code": tr("The 6 digits on the computer"),
        "name": tr("Name of this phone"),
        "pairing": tr("Confirm on the computer…"),
        "record": tr("Record"),
        "stop": tr("Stop"),
        "mark": tr("Mark"),
        "scenes": tr("Scenes"),
        "recording": tr("Recording"),
        "paused": tr("Paused"),
        "idle": tr("Not recording"),
        "offline": tr("No answer from the computer"),
        "unpaired": tr("This phone is not paired (or was revoked): pair it again."),
        "asked": tr("Asked: confirm on the computer"),
    });
    // (a "<" in a text could end the script: JSON's own escape for it)
    let texts = texts.to_string().replace('<', "\\u003c");
    let html = format!(
        r#"<!DOCTYPE html><html lang="pt-BR"><head><meta charset="utf-8"><meta name="viewport" content="width=device-width,initial-scale=1"><title>Kalango Cast</title>
<style nonce="{nonce}">
body{{margin:0;font:16px system-ui,sans-serif;background:#16171B;color:#E8E6E3}} main{{max-width:420px;margin:0 auto;padding:20px}}
h1{{font-size:18px;margin:0 0 12px}} #state{{font-size:22px;font-weight:600;margin:8px 0 16px}} .rec{{color:#E06C75}}
button{{font:inherit;width:100%;min-height:56px;margin:6px 0;border-radius:10px;border:1px solid #26272F;background:#22232B;color:#E8E6E3}}
button.primary{{background:#A5A1E2;color:#16171B;border-color:#A5A1E2}} button.stop{{background:#E06C75;color:#16171B;border-color:#E06C75}}
input{{font:inherit;width:100%;box-sizing:border-box;min-height:48px;margin:6px 0;padding:0 12px;border-radius:10px;border:1px solid #26272F;background:#1C1D22;color:#E8E6E3}}
#msg{{min-height:22px;color:#9A9AA6;font-size:14px}} h2{{font-size:14px;color:#9A9AA6;margin:18px 0 4px}} .hidden{{display:none}} button.on{{border-color:#E5C98C}}
</style></head><body><main><h1 id="t"></h1><div id="pairing" class="hidden"><input id="code" inputmode="numeric" autocomplete="one-time-code"><input id="name"><button id="pair" class="primary"></button></div>
<div id="control" class="hidden"><div id="state"></div><button id="rec" class="primary"></button><button id="mark"></button><h2 id="sh"></h2><div id="scenes"></div></div><div id="msg"></div></main>
<script nonce="{nonce}">
const T={texts};const $=id=>document.getElementById(id);let token=localStorage.getItem("kc-token");let st=null;
$("t").textContent=T.title;$("code").placeholder=T.code;$("name").placeholder=T.name;$("pair").textContent=T.pair;$("mark").textContent=T.mark;$("sh").textContent=T.scenes;
$("name").value=/iPhone/.test(navigator.userAgent)?"iPhone":(/Android/.test(navigator.userAgent)?"Android":"");
const secret=location.hash.slice(1);if(secret){{history.replaceState(null,"",location.pathname)}}
function say(t){{$("msg").textContent=t||""}}
function show(paired){{$("pairing").classList.toggle("hidden",paired);$("control").classList.toggle("hidden",!paired)}}
async function call(method,path,body){{const h={{"Content-Type":"application/json"}};if(token)h.Authorization="Bearer "+token;
const r=await fetch(path,{{method,headers:h,body:body?JSON.stringify(body):undefined,cache:"no-store"}});const v=await r.json().catch(()=>({{}}));
if(r.status===401){{localStorage.removeItem("kc-token");token=null;show(false);}}return [r.status,v]}}
async function pair(code){{say(T.pairing);const [s,v]=await call("POST","/pair",{{code,name:$("name").value}});
if(s===200&&v.token){{token=v.token;localStorage.setItem("kc-token",token);say("");show(true);poll()}}else{{say(v.error||String(s))}}}}
$("pair").onclick=()=>pair($("code").value);
function render(v){{st=v;const s=$("state");s.className=v.recording?"rec":"";
s.textContent=v.recording?((v.paused?T.paused:T.recording)+" · "+clock(v.duration_s||0)):T.idle;
$("rec").textContent=v.recording?T.stop:T.record;$("rec").className=v.recording?"stop":"primary";$("mark").disabled=!v.recording;
const box=$("scenes");box.textContent="";(v.scenes||[]).forEach((n,i)=>{{const b=document.createElement("button");b.textContent=(i+1)+" · "+n;
if(v.scene===i)b.className="on";b.onclick=()=>act("scene",i);box.appendChild(b)}})}}
function clock(t){{t=Math.floor(t);const h=Math.floor(t/3600),m=Math.floor(t/60)%60,s=t%60;return (h?h+":":"")+String(m).padStart(2,"0")+":"+String(s).padStart(2,"0")}}
async function act(action,index){{const [s,v]=await call("POST","/action",{{action,index}});say(v.error||(action==="record"&&!(st&&st.recording)?T.asked:""));poll()}}
$("rec").onclick=()=>act(st&&st.recording?"stop":"record");$("mark").onclick=()=>act("mark");
let polling=false;
async function poll(){{if(!token||polling)return;polling=true;try{{const [s,v]=await call("GET","/status");if(s===200&&!v.error){{render(v)}}else if(s!==401){{say(v.error||String(s))}}}}catch(e){{say(T.offline)}}finally{{polling=false}}}}
if(token){{show(true);poll()}}else{{show(false);if(secret)pair(secret)}}
setInterval(poll,1000);
</script></body></html>"#
    );
    Response { status: 200, kind: "text/html; charset=utf-8", body: html.into_bytes(), nonce: Some(nonce) }
}

/// A running server; dropping it ends it.
pub struct Server {
    stop: Arc<AtomicBool>,
    accept: Option<std::thread::JoinHandle<()>>,
    pub port: u16,
}

impl Drop for Server {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        if let Some(t) = self.accept.take() {
            let _ = t.join();
        }
    }
}

/// Counts a connection while it is served.
struct Client(Arc<AtomicUsize>);

impl Drop for Client {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::AcqRel);
    }
}

/// Starts serving the page on `port` of every address (the local network's; others are refused as they connect), or only
/// of the address in `$KALANGO_CAST_CELULAR_ENDERECO` (one network card; 127.0.0.1 for a check on this machine).
pub fn start(port: u16, identity: &Identity, shared: Arc<Shared>, ask: async_channel::Sender<Ask>) -> Result<Server, String> {
    let only = std::env::var("KALANGO_CAST_CELULAR_ENDERECO").ok().and_then(|a| a.parse::<Ipv4Addr>().ok());
    start_on(only.unwrap_or(Ipv4Addr::UNSPECIFIED), port, identity, shared, ask)
}

/// [`start`] on one address.
pub fn start_on(address: Ipv4Addr, port: u16, identity: &Identity, shared: Arc<Shared>, ask: async_channel::Sender<Ask>) -> Result<Server, String> {
    let tls = identity.tls()?;
    let listener = TcpListener::bind((address, port)).map_err(|e| e.to_string())?;
    let port = listener.local_addr().map_err(|e| e.to_string())?.port();
    listener.set_nonblocking(true).map_err(|e| e.to_string())?;
    let stop = Arc::new(AtomicBool::new(false));
    let s2 = stop.clone();
    let clients = Arc::new(AtomicUsize::new(0));
    let accept = std::thread::Builder::new()
        .name("cast-phone".into())
        .spawn(move || {
            while !s2.load(Ordering::Acquire) {
                match listener.accept() {
                    Ok((conn, peer)) => {
                        // the internet, or one too many: closed at once (no thread for it)
                        if !crate::obsws::peer_allowed(peer.ip(), true) || clients.load(Ordering::Acquire) >= MAX_CLIENTS {
                            continue;
                        }
                        clients.fetch_add(1, Ordering::AcqRel);
                        let guard = Client(clients.clone());
                        let (tls, shared, ask, off) = (tls.clone(), shared.clone(), ask.clone(), s2.clone());
                        let _ = std::thread::Builder::new().name("cast-phone-client".into()).spawn(move || {
                            let _guard = guard;
                            let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| serve(conn, peer.ip(), tls, &shared, &ask, &off)));
                        });
                    }
                    Err(_) => std::thread::sleep(Duration::from_millis(50)),
                }
            }
        })
        .map_err(|e| e.to_string())?;
    Ok(Server { stop, accept: Some(accept), port })
}

/// The connection's reads end at a deadline (the TLS handshake and the request must come whole within it).
struct Deadlined {
    s: TcpStream,
    until: Instant,
}

impl Read for Deadlined {
    fn read(&mut self, b: &mut [u8]) -> std::io::Result<usize> {
        let left = self.until.saturating_duration_since(Instant::now());
        if left.is_zero() {
            return Err(std::io::ErrorKind::TimedOut.into());
        }
        self.s.set_read_timeout(Some(left))?;
        self.s.read(b)
    }
}

impl Write for Deadlined {
    fn write(&mut self, b: &[u8]) -> std::io::Result<usize> {
        self.s.write(b)
    }
    fn flush(&mut self) -> std::io::Result<()> {
        self.s.flush()
    }
}

/// One connection: TLS, one request, its answer, closed.
fn serve(conn: TcpStream, ip: IpAddr, tls: Arc<rustls::ServerConfig>, shared: &Arc<Shared>, ask: &async_channel::Sender<Ask>, off: &Arc<AtomicBool>) {
    let _ = conn.set_nonblocking(false);
    let _ = conn.set_write_timeout(Some(Duration::from_secs(10)));
    let Ok(server) = rustls::ServerConnection::new(tls) else { return };
    let mut s = rustls::StreamOwned::new(server, Deadlined { s: conn, until: Instant::now() + READ_WITHIN });
    let req = match read_request(&mut s) {
        Ok(r) => r,
        Err(why) => {
            if why != "closed" && why != "read" {
                let _ = s.write_all(&json_response(400, json!({"error": why})).bytes());
            }
            return;
        }
    };
    let resp = route(&req, ip, shared, ask, off);
    let _ = s.write_all(&resp.bytes());
    let _ = s.flush();
    s.conn.send_close_notify();
    let _ = s.flush();
}

/// A QR code's modules: how many on a side, and each one (dark or not), row by row.
pub type Modules = (usize, Vec<bool>);

/// The QR code of `text` (medium error correction): its modules, row by row.
pub fn qr(text: &str) -> Option<Modules> {
    let q = qrcodegen::QrCode::encode_text(text, qrcodegen::QrCodeEcc::Medium).ok()?;
    let n = q.size();
    Some((n as usize, (0..n).flat_map(|y| (0..n).map(move |x| (x, y))).map(|(x, y)| q.get_module(x, y)).collect()))
}

/// The address a phone opens (the QR code's): the page on this computer's first local address, the offer's secret after
/// `#` (the browser never sends it in a request).
pub fn pair_url(ip: Ipv4Addr, port: u16, secret: &str) -> String {
    format!("https://{ip}:{port}/#{secret}")
}

/// What the window says of a phone: its name, when it was last used, from where.
pub fn device_line(d: &Device, now: i64) -> String {
    let ago = d.last_used.map(|t| (now - t).max(0)).map(|s| match s {
        s if s < 60 => tr("just now").to_string(),
        s if s < 3600 => trf("{n} min ago", &[("n", (s / 60).to_string())]),
        s if s < 86_400 => trf("{n} h ago", &[("n", (s / 3600).to_string())]),
        s => trf("{n} days ago", &[("n", (s / 86_400).to_string())]),
    });
    match (ago, &d.last_ip) {
        (Some(a), Some(ip)) => trf("last used {ago} · {ip}", &[("ago", a), ("ip", ip.clone())]),
        (Some(a), None) => trf("last used {ago}", &[("ago", a)]),
        _ => tr("never used").to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// "482 913" (as a person may type it).
    fn code_text(code: &str) -> String {
        format!("{} {}", &code[..3], &code[3..])
    }

    fn dir(name: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("kalango-cast-phone-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        d
    }

    #[test]
    fn requests_are_read_whole_within_their_limits() {
        let ok = b"POST /pair HTTP/1.1\r\nHost: x\r\nContent-Length: 15\r\nAuthorization: Bearer abc\r\n\r\n{\"code\":\"123\"}X";
        let r = read_request(&mut &ok[..]).unwrap();
        assert_eq!((r.method.as_str(), r.path.as_str(), r.token.as_deref()), ("POST", "/pair", Some("abc")));
        assert_eq!(r.body, b"{\"code\":\"123\"}X");
        for bad in [
            &b"GET / HTTP/1.1\r\nTransfer-Encoding: chunked\r\n\r\n"[..],
            b"GET / HTTP/1.1\r\nContent-Length: 999999\r\n\r\n",
            b"GET / HTTP/1.1\r\nContent-Length: 10\r\n\r\nshort",
            b"GET x HTTP/1.1\r\n\r\n",
            b"GET / FTP/1.0\r\n\r\n",
            b"GET / HTTP/1.1\r\nno colon\r\n\r\n",
        ] {
            assert!(read_request(&mut &bad[..]).is_err(), "{}", String::from_utf8_lossy(bad));
        }
        let long = [&b"GET / HTTP/1.1\r\nX: "[..], &vec![b'a'; MAX_HEAD][..], b"\r\n\r\n"].concat();
        assert_eq!(read_request(&mut &long[..]), Err("head too long"));
    }

    #[test]
    fn a_pairing_code_is_used_once_and_lasts_while_it_should() {
        let d = dir("pair");
        let s = Shared::new(&d);
        let p = s.pairing().unwrap();
        assert_eq!(p.code.len(), 6);
        assert!(p.code.chars().all(|c| c.is_ascii_digit()));
        assert_ne!(p.secret, Pairing::new().unwrap().secret, "random");
        assert_eq!(s.try_code("000000x"), Err(Refusal::WrongCode));
        // a typed code with its space is the code
        assert_eq!(s.try_code(&code_text(&p.code)), Ok(()));
        assert_eq!(s.try_code(&p.code), Err(Refusal::Expired), "used once");
        // a new offer; five wrong tries end it
        let p = s.pairing().unwrap();
        for _ in 0..CODE_TRIES {
            assert_eq!(s.try_code("nope"), Err(Refusal::WrongCode));
        }
        assert_eq!(s.try_code(&p.secret), Err(Refusal::Expired), "tried too often: the right one no longer works");
        assert!(s.pairing().unwrap().open(), "a new offer");
        // an expired offer
        {
            let mut slot = lock(&s.pairing);
            slot.as_mut().unwrap().made = Instant::now() - PAIR_VALID;
        }
        let old = lock(&s.pairing).clone().unwrap();
        assert_eq!(s.try_code(&old.code), Err(Refusal::Expired));
        assert!(s.pairing().unwrap().open(), "a new one comes when asked");
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn tokens_are_kept_hashed_and_revoked_at_once() {
        let d = dir("tokens");
        let s = Shared::new(&d);
        let ip: IpAddr = "192.168.1.20".parse().unwrap();
        let (id, token) = s.add("Celular da Marina", ip).unwrap();
        let kept = std::fs::read_to_string(d.join("aparelhos.json")).unwrap();
        assert!(!kept.contains(&token), "the token itself is never kept");
        assert!(kept.contains(&sha256_hex(&token)));
        assert_eq!(std::fs::metadata(d.join("aparelhos.json")).unwrap().permissions().mode() & 0o777, 0o600);
        assert_eq!(std::fs::metadata(&d).unwrap().permissions().mode() & 0o777, 0o700);
        assert_eq!(s.who(&token, ip).unwrap().name, "Celular da Marina");
        assert!(s.who("other", ip).is_none());
        // kept across a restart
        assert_eq!(Shared::new(&d).who(&token, ip).map(|d| d.id), Some(id.clone()));
        s.revoke(&id);
        assert!(s.who(&token, ip).is_none(), "revoked at once");
        assert!(Shared::new(&d).who(&token, ip).is_none(), "and for good");
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn failed_tries_block_an_address_and_actions_have_a_budget() {
        let d = dir("limits");
        let s = Shared::new(&d);
        let ip: IpAddr = "10.0.0.7".parse().unwrap();
        for _ in 0..FAILS_ALLOWED {
            assert!(!s.blocked(ip));
            s.failed(ip);
        }
        assert!(s.blocked(ip));
        assert!(!s.blocked("10.0.0.8".parse().unwrap()), "only that address");
        let spent = (0..20).filter(|_| s.spend("a")).count();
        assert_eq!(spent, BURST as usize, "a burst, then wait");
        std::thread::sleep(Duration::from_millis(400));
        assert!(s.spend("a"), "the budget comes back");
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn names_codes_and_the_qr_code() {
        assert_eq!(device_name("  iPhone\u{7}  "), "iPhone");
        assert_eq!(device_name(""), tr("Phone"));
        assert_eq!(device_name(&"x".repeat(100)).chars().count(), 40);
        assert_eq!(code_text("482913"), "482 913");
        let url = pair_url(Ipv4Addr::new(192, 168, 0, 10), 4460, "abc_DEF-123");
        assert_eq!(url, "https://192.168.0.10:4460/#abc_DEF-123");
        let (n, m) = qr(&url).unwrap();
        assert!(n >= 21 && m.len() == n * n);
        // the finder pattern's corner
        assert!(m[0] && m[6] && !m[n + 1]);
        assert!(fingerprint(b"x").len() == 8 * 3 - 1);
    }

    #[test]
    fn the_certificate_is_made_once_for_its_addresses() {
        let d = dir("cert");
        let names = certificate_names(&[Ipv4Addr::new(192, 168, 0, 10)]);
        let a = Identity::load_or_make(&d, &names).unwrap();
        let b = Identity::load_or_make(&d, &names).unwrap();
        assert_eq!(a.cert_der, b.cert_der, "kept");
        assert_eq!(std::fs::metadata(d.join("chave.der")).unwrap().permissions().mode() & 0o777, 0o600);
        let c = Identity::load_or_make(&d, &certificate_names(&[Ipv4Addr::new(10, 0, 0, 3)])).unwrap();
        assert_ne!(a.cert_der, c.cert_der, "a new one for other addresses");
        assert!(a.tls().is_ok());
        let _ = std::fs::remove_dir_all(&d);
    }

    /// A client of this machine over real TLS, trusting only the server's own certificate (as a phone that accepted it):
    /// one request, its status and body.
    fn https(port: u16, cert: &[u8], method: &str, path: &str, token: Option<&str>, body: &str) -> (u16, Value) {
        let mut roots = rustls::RootCertStore::empty();
        roots.add(rustls_pki_types::CertificateDer::from(cert.to_vec())).unwrap();
        let config = rustls::ClientConfig::builder_with_provider(Arc::new(rustls::crypto::ring::default_provider()))
            .with_safe_default_protocol_versions()
            .unwrap()
            .with_root_certificates(roots)
            .with_no_client_auth();
        let name = rustls_pki_types::ServerName::try_from("127.0.0.1").unwrap();
        let conn = rustls::ClientConnection::new(Arc::new(config), name).unwrap();
        let tcp = TcpStream::connect(("127.0.0.1", port)).unwrap();
        tcp.set_read_timeout(Some(Duration::from_secs(20))).unwrap();
        let mut s = rustls::StreamOwned::new(conn, tcp);
        let auth = token.map(|t| format!("Authorization: Bearer {t}\r\n")).unwrap_or_default();
        let req = format!(
            "{method} {path} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nContent-Type: application/json\r\n{auth}Content-Length: {}\r\n\r\n{body}",
            body.len()
        );
        s.write_all(req.as_bytes()).unwrap();
        let mut out = Vec::new();
        let _ = s.read_to_end(&mut out);
        let text = String::from_utf8_lossy(&out).to_string();
        let status = text.get(9..12).and_then(|c| c.parse().ok()).unwrap_or(0);
        let body = text.split_once("\r\n\r\n").map(|(_, b)| b).unwrap_or("");
        (status, serde_json::from_str(body).unwrap_or(Value::String(body.chars().take(200).collect())))
    }

    /// The whole way, over TLS on this machine: the page is served; nothing of the studio without a token; a wrong code
    /// is refused, five failures block the address; the right code asks the person (here: a stand-in studio says yes)
    /// and gives a token; with it the status and the actions reach the studio, which answers; a revoked phone is
    /// refused at once; a connection that sends nothing is closed.
    #[test]
    fn a_phone_pairs_and_controls_over_tls() {
        let d = dir("tls");
        let identity = Identity::load_or_make(&d, &certificate_names(&[])).unwrap();
        let shared = Shared::new(&d);
        let (tx, rx) = async_channel::unbounded::<Ask>();
        let server = start_on(Ipv4Addr::LOCALHOST, 0, &identity, shared.clone(), tx).unwrap();
        let port = server.port;
        // the stand-in studio: yes to pairing, a status, and records what it was asked
        let asked = Arc::new(Mutex::new(Vec::<String>::new()));
        let a2 = asked.clone();
        std::thread::spawn(move || {
            while let Ok(ask) = rx.recv_blocking() {
                match ask {
                    Ask::Pair { name, reply, .. } => {
                        a2.lock().unwrap().push(format!("pair {name}"));
                        let _ = reply.send(name != "Recusado");
                    }
                    Ask::Act { device, action, reply, .. } => {
                        a2.lock().unwrap().push(format!("{device} {action:?}"));
                        if action == Action::Record {
                            // the person takes longer than a request may take to come: the answer still arrives
                            std::thread::sleep(READ_WITHIN + Duration::from_millis(700));
                        }
                        let _ = reply.send(Ok(json!({"recording": false, "scenes": ["Tela", "Câmera"], "scene": 0})));
                    }
                }
            }
        });
        let cert = identity.cert_der.clone();
        let (s, _) = https(port, &cert, "GET", "/", None, "");
        assert_eq!(s, 200, "the page");
        assert_eq!(https(port, &cert, "GET", "/status", None, "").0, 401, "nothing without a token");
        let p = shared.pairing().unwrap();
        assert_eq!(https(port, &cert, "POST", "/pair", None, r#"{"code":"999999x"}"#).0, 403);
        // the person refuses: no token
        let (s, v) = https(port, &cert, "POST", "/pair", None, &json!({"code": p.code, "name": "Recusado"}).to_string());
        assert_eq!(s, 403, "{v}");
        // the code was used by that try: a new one
        let p = shared.pairing().unwrap();
        let (s, v) = https(port, &cert, "POST", "/pair", None, &json!({"code": p.secret, "name": "Celular da Marina"}).to_string());
        assert_eq!(s, 200, "{v}");
        let token = v["token"].as_str().unwrap().to_string();
        let (s, v) = https(port, &cert, "GET", "/status", Some(&token), "");
        assert_eq!((s, v["scenes"][1].as_str()), (200, Some("Câmera")));
        assert_eq!(https(port, &cert, "POST", "/action", Some(&token), r#"{"action":"record"}"#).0, 200);
        assert_eq!(https(port, &cert, "POST", "/action", Some(&token), r#"{"action":"scene","index":1}"#).0, 200);
        assert_eq!(https(port, &cert, "POST", "/action", Some(&token), r#"{"action":"format-disk"}"#).0, 400);
        // another site's page: its Origin, or a form's body type, is refused before anything is done
        let shared2 = Shared::new(&dir("tls-other"));
        let (tx2, _rx2) = async_channel::unbounded::<Ask>();
        let evil = Request {
            method: "POST".into(),
            path: "/action".into(),
            token: Some(token.clone()),
            host: Some("127.0.0.1:1".into()),
            origin: Some("https://evil.example".into()),
            content_type: Some("application/json".into()),
            body: br#"{"action":"stop"}"#.to_vec(),
        };
        assert_eq!(route(&evil, "127.0.0.1".parse().unwrap(), &shared2, &tx2, &Arc::default()).status, 403);
        let form = Request { origin: None, content_type: Some("text/plain".into()), ..evil };
        assert_eq!(route(&form, "127.0.0.1".parse().unwrap(), &shared2, &tx2, &Arc::default()).status, 415);
        assert_eq!(
            *asked.lock().unwrap(),
            ["pair Recusado", "pair Celular da Marina", "Celular da Marina Status", "Celular da Marina Record", "Celular da Marina Scene(1)"]
        );
        // revoked: refused at once
        let id = shared.devices()[0].id.clone();
        shared.revoke(&id);
        assert_eq!(https(port, &cert, "GET", "/status", Some(&token), "").0, 401);
        // five failures (the wrong code, the revoked token, a wrong token…) block the address, also for the right code
        for _ in 0..FAILS_ALLOWED {
            https(port, &cert, "GET", "/status", Some("wrong"), "");
        }
        let p = shared.pairing().unwrap();
        assert_eq!(https(port, &cert, "POST", "/pair", None, &json!({"code": p.code}).to_string()).0, 429);
        // a connection that sends nothing is closed (it holds no place for long)
        let t0 = Instant::now();
        let mut idle = TcpStream::connect(("127.0.0.1", port)).unwrap();
        idle.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
        let mut b = [0u8; 16];
        let _ = idle.read(&mut b);
        assert!(t0.elapsed() < Duration::from_secs(4), "closed after {:?}", t0.elapsed());
        drop(server);
        let _ = std::fs::remove_dir_all(&d);
    }

    /// Whatever a phone asks and whatever the studio is doing, nothing starts capturing (again) without a question: in
    /// every state where Record would start or resume there is one; nothing else ever needs one.
    #[test]
    fn whatever_makes_the_studio_capture_asks_first() {
        let all = [Action::Status, Action::Record, Action::Stop, Action::Mark, Action::Scene(0), Action::Scene(63)];
        for action in &all {
            for (recording, paused) in [(false, false), (false, true), (true, false), (true, true)] {
                let captures = *action == Action::Record && (!recording || paused);
                let q = question(action, recording, paused);
                assert_eq!(q.is_some(), captures, "{action:?} recording={recording} paused={paused}");
                if captures {
                    assert_eq!(q, Some(if recording { Question::Resume } else { Question::Start }));
                }
            }
        }
    }

    /// One question in the window at a time; a phone told no waits, the others do not; a yes leaves nothing behind. A
    /// question ends before the phone stops waiting.
    #[test]
    fn one_question_at_a_time_and_a_no_is_heard() {
        let (q, t) = (Questions::default(), Instant::now());
        q.take(Some("a"), t).unwrap();
        assert!(q.take(Some("b"), t).is_err(), "one at a time");
        assert!(q.take(None, t).is_err(), "nor a pairing");
        q.done(Some("a"), false, t);
        assert!(q.take(Some("a"), t + Duration::from_secs(5)).is_err(), "just told no");
        q.take(Some("b"), t + Duration::from_secs(5)).expect("another phone may ask");
        q.done(Some("b"), true, t + Duration::from_secs(6));
        q.take(Some("b"), t + Duration::from_secs(7)).expect("a yes leaves nothing behind");
        q.done(Some("b"), true, t + Duration::from_secs(8));
        q.take(Some("a"), t + AFTER_NO + Duration::from_secs(1)).expect("later, it may ask again");
        assert!(QUESTION_LASTS < ANSWER_WITHIN);
    }

    /// The right to ask ends with the pairing and with the control: a phone revoked while the person reads its question,
    /// or the control turned off, makes the answer count for nothing; a pairing said yes to after it was turned off adds
    /// no phone.
    #[test]
    fn a_yes_after_the_phone_lost_its_right_counts_for_nothing() {
        let d = dir("still");
        let shared = Shared::new(&d);
        let ip: IpAddr = "192.168.1.20".parse().unwrap();
        let (tx, rx) = async_channel::unbounded::<Ask>();
        let post = |path: &str, token: Option<String>, body: Value| Request {
            method: "POST".into(),
            path: path.into(),
            token,
            content_type: Some("application/json".into()),
            body: body.to_string().into_bytes(),
            ..Request::default()
        };
        let (id, token) = shared.add("Celular", ip).unwrap();
        for revoke in [true, false] {
            let (id, token) = if revoke { (id.clone(), token.clone()) } else { shared.add("Outro", ip).unwrap() };
            let off = Arc::new(AtomicBool::new(false));
            let req = post("/action", Some(token), json!({"action": "record"}));
            let (s2, t2, o2) = (shared.clone(), tx.clone(), off.clone());
            let asked = std::thread::spawn(move || route(&req, ip, &s2, &t2, &o2));
            let Ask::Act { still, reply, action, .. } = rx.recv_blocking().unwrap() else { panic!("an action") };
            assert_eq!(action, Action::Record);
            assert!(still(), "it may ask");
            if revoke {
                shared.revoke(&id);
            } else {
                off.store(true, Ordering::Release);
            }
            assert!(!still(), "no longer (revoked: {revoke})");
            let _ = reply.send(Err("no".into()));
            asked.join().unwrap();
        }
        let before = shared.devices().len();
        let off = Arc::new(AtomicBool::new(false));
        let req = post("/pair", None, json!({"code": shared.pairing().unwrap().secret, "name": "Tarde"}));
        let (s2, t2, o2) = (shared.clone(), tx.clone(), off.clone());
        let asked = std::thread::spawn(move || route(&req, ip, &s2, &t2, &o2).status);
        let Ask::Pair { reply, .. } = rx.recv_blocking().unwrap() else { panic!("a pairing") };
        off.store(true, Ordering::Release);
        let _ = reply.send(true);
        assert_eq!(asked.join().unwrap(), 403);
        assert_eq!(shared.devices().len(), before, "nothing was paired");
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn the_page_is_text_only_and_locked_down() {
        let r = page();
        let bytes = String::from_utf8(r.bytes()).unwrap();
        assert!(bytes.contains("Content-Security-Policy: default-src 'none'; script-src 'nonce-"));
        assert!(
            bytes.contains("X-Frame-Options: DENY") && bytes.contains("Cache-Control: no-store") && bytes.contains("Referrer-Policy: no-referrer")
        );
        let nonce = r.nonce.clone().unwrap();
        assert!(nonce.len() >= 20);
        assert_eq!(bytes.matches(&format!("nonce=\"{nonce}\"")).count(), 2, "the one style and the one script");
        assert!(!bytes.contains("innerHTML"), "texts are set as text, never as markup");
    }
}
