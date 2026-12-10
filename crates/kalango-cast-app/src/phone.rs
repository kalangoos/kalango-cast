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
//! What the person takes away stays taken: a phone revoked, or the control turned off, is gone from memory and its open
//! connections are cut before anything is written, and what is on disk may not bring it back ([`crate::kept`]: a list
//! that cannot be written is erased; one that cannot even be erased keeps the control off, [`Shared::closed`]). The
//! window says so, and it is tried again until it is kept.
//!
//! Limits: 8 connections at once, a request whole within 5 s (8 kB of head, 4 kB of body), five failed tries (wrong
//! codes or tokens) from an address block it for 10 minutes, a paired phone's actions at most 3 a second.

use std::collections::HashMap;
use std::io::{Read, Write};
use std::net::{IpAddr, Ipv4Addr, TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{mpsc, Arc, Mutex, Weak};
use std::time::{Duration, Instant};

use base64::Engine as _;
use cast_core::{tr, trf};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};

use crate::kept::{self, Unkept};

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

/// The files in it: the choices and the paired phones (what may not survive being taken away), the certificate.
const SETTINGS: &str = "ajustes.json";
const DEVICES: &str = "aparelhos.json";
const NAMES: &str = "nomes.json";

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
    /// What was kept; off when there is nothing (or nothing readable): an erased file is a control turned off.
    pub fn load(dir: &Path) -> Settings {
        kept::read(&dir.join(SETTINGS), 4096).and_then(|b| serde_json::from_slice::<Settings>(&b).ok()).filter(|s| s.port >= 1024).unwrap_or_default()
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
            let cert_der = kept::read(&dir.join("certificado.der"), 16 << 10)?;
            let key_der = kept::read(&dir.join("chave.der"), 16 << 10)?;
            let kept_names: Vec<String> = serde_json::from_slice(&kept::read(&dir.join(NAMES), 4096)?).ok()?;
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
        // the names last, the old ones gone first: a set cut short (a key and a certificate that are not each other's) is
        // not taken for a whole one, it is made again
        match std::fs::remove_file(dir.join(NAMES)) {
            Err(e) if e.kind() != std::io::ErrorKind::NotFound => return Err(io(e)),
            _ => {}
        }
        kept::write(&dir.join("chave.der"), &key_der).map_err(io)?;
        kept::write(&dir.join("certificado.der"), &cert_der).map_err(io)?;
        kept::write(&dir.join(NAMES), &serde_json::to_vec(names).map_err(|e| e.to_string())?).map_err(io)?;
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

/// How long after a failure what could not be kept is tried again, at first (then twice as long, up to the last).
#[cfg(not(test))]
const RETRY: (Duration, Duration) = (Duration::from_secs(1), Duration::from_secs(30));
#[cfg(test)]
const RETRY: (Duration, Duration) = (Duration::from_millis(40), Duration::from_millis(100));

/// How long the app's end waits for the disk ([`keep_before_end`]).
const END_WAIT: Duration = Duration::from_secs(5);

/// The process's [`Shared`]s, for [`keep_before_end`].
static OPEN: Mutex<Vec<Weak<Shared>>> = Mutex::new(Vec::new());

/// What was just revoked or turned off reaches the disk before the process ends (its end joins no thread, the one
/// [`Shared::keep_soon`] started included). A disk that does not answer holds the end for [`END_WAIT`] at most.
pub fn keep_before_end() {
    let open: Vec<_> = lock(&OPEN).iter().filter_map(Weak::upgrade).collect();
    if open.is_empty() {
        return;
    }
    let (tx, rx) = mpsc::channel();
    let spawned = std::thread::Builder::new().name("cast-phone-end".into()).spawn(move || {
        let _ = tx.send(open.iter().map(|s| s.keep_now()).filter(Result::is_err).count());
    });
    if spawned.is_err() || rx.recv_timeout(END_WAIT).is_err() {
        crate::say!("{}", tr("The disk did not answer in time: look at the list of phones when you open Kalango Cast again."));
    }
}

/// Something that has to reach the disk: how many times it was changed, and the change known to be there.
#[derive(Default)]
struct Owed {
    asked: AtomicU64,
    kept: AtomicU64,
}

impl Owed {
    fn ask(&self) {
        self.asked.fetch_add(1, Ordering::AcqRel);
    }

    /// The change that has to reach the disk, if one does (looked at before what is written is).
    fn due(&self) -> Option<u64> {
        let asked = self.asked.load(Ordering::Acquire);
        (asked != self.kept.load(Ordering::Acquire)).then_some(asked)
    }
}

/// A connection being served: its socket (shut to cut it), and the phone it turned out to be.
struct Conn {
    stream: TcpStream,
    device: Option<String>,
}

/// What the server and the window share: the paired phones and the choices (kept in files), the pairing offer, the
/// connections being served, the failed tries by address, each phone's action budget.
pub struct Shared {
    dir: PathBuf,
    devices: Mutex<Vec<Device>>,
    /// Phones revoked whose token opens nothing any more, still on disk: the window lists them as being revoked until the
    /// list without them is there (the file and its folder synced), and only then says they are gone.
    revoking: Mutex<Vec<Device>>,
    settings: Mutex<Settings>,
    pairing: Mutex<Option<Pairing>>,
    fails: Mutex<HashMap<IpAddr, (u32, Instant)>>,
    buckets: Mutex<HashMap<String, (f64, Instant)>>,
    conns: Mutex<HashMap<u64, Conn>>,
    next_conn: AtomicU64,
    /// One write at a time, what is written taken from memory inside it: an older list never lands over a newer one.
    disk: Mutex<()>,
    owed_devices: Owed,
    owed_settings: Owed,
    trouble: Mutex<Option<Unkept>>,
    closed: AtomicBool,
    retrying: AtomicBool,
    /// Counts the changes the window shows (a phone paired, used, revoked; a new offer; something not kept).
    pub changed: AtomicU64,
}

/// A connection is listed ([`Shared::cut`]) while this lives.
pub struct Listed {
    shared: Arc<Shared>,
    id: u64,
}

impl Drop for Listed {
    fn drop(&mut self) {
        lock(&self.shared.conns).remove(&self.id);
    }
}

impl Shared {
    pub fn new(dir: &Path) -> Arc<Shared> {
        // a folder that cannot be changed may hold a phone that was revoked, or a switch that was turned off, and could not
        // be taken off it: neither is believed (and, once they can be, they are replaced)
        let believed = kept::writable(dir).is_ok();
        let mut devices: Vec<Device> =
            kept::read(&dir.join(DEVICES), 256 << 10).filter(|_| believed).and_then(|b| serde_json::from_slice(&b).ok()).unwrap_or_default();
        // (a name kept before names were limited is shown as a new one would be)
        for d in &mut devices {
            d.name = device_name(&d.name);
        }
        let shared = Arc::new(Shared {
            dir: dir.to_path_buf(),
            devices: Mutex::new(devices),
            revoking: Mutex::new(Vec::new()),
            settings: Mutex::new(if believed { Settings::load(dir) } else { Settings::default() }),
            // (none until the page showing it is seen)
            pairing: Mutex::new(None),
            fails: Mutex::new(HashMap::new()),
            buckets: Mutex::new(HashMap::new()),
            conns: Mutex::new(HashMap::new()),
            next_conn: AtomicU64::new(1),
            disk: Mutex::new(()),
            owed_devices: Owed::default(),
            owed_settings: Owed::default(),
            trouble: Mutex::new(None),
            closed: AtomicBool::new(false),
            retrying: AtomicBool::new(false),
            changed: AtomicU64::new(0),
        });
        if !believed {
            shared.owed_devices.ask();
            shared.owed_settings.ask();
        }
        lock(&OPEN).push(Arc::downgrade(&shared));
        // (closed from the start then; otherwise nothing is owed, and nothing is written)
        let _ = shared.keep_now();
        shared
    }

    pub fn settings(&self) -> Settings {
        lock(&self.settings).clone()
    }

    /// The person's new choices: at once (turned off, every connection is cut); on disk when [`Shared::keep_now`] is.
    pub fn choose(&self, s: Settings) {
        let off = !s.enabled;
        *lock(&self.settings) = s;
        self.owed_settings.ask();
        if off {
            self.cut(|_| true);
        }
    }

    /// Whether the control must stay off: something taken away is still on disk and could not be erased (or the folder
    /// cannot be changed, so nothing could be).
    pub fn closed(&self) -> bool {
        self.closed.load(Ordering::Acquire)
    }

    /// What could not be kept, for the window to say.
    pub fn trouble(&self) -> Option<Unkept> {
        lock(&self.trouble).clone()
    }

    /// Puts what is owed on disk: what was taken away is gone from there, or why not.
    fn settle(&self) -> Result<(), Unkept> {
        let one = lock(&self.disk);
        let mut result = Ok(());
        let mut went = |r: Result<(), Unkept>| {
            if let Err(e) = r {
                if !matches!(result, Err(Unkept::Stuck(_))) {
                    result = Err(e);
                }
            }
        };
        if let Some(asked) = self.owed_devices.due() {
            let (body, gone) = self.devices_body();
            let r = kept::keep(&self.dir.join(DEVICES), &body.unwrap_or_default());
            if r.is_ok() {
                self.owed_devices.kept.store(asked, Ordering::Release);
            }
            // (the old list erased also takes them off the disk; one that could not be erased still holds them)
            if !matches!(r, Err(Unkept::Stuck(_))) {
                self.off_the_disk(&gone);
            }
            went(r);
        }
        if let Some(asked) = self.owed_settings.due() {
            let body = serde_json::to_vec_pretty(&*lock(&self.settings)).unwrap_or_default();
            let r = kept::keep(&self.dir.join(SETTINGS), &body);
            if r.is_ok() {
                self.owed_settings.kept.store(asked, Ordering::Release);
            }
            went(r);
        }
        went(kept::writable(&self.dir).map_err(Unkept::Stuck));
        drop(one);
        let stuck = matches!(result, Err(Unkept::Stuck(_)));
        self.closed.store(stuck, Ordering::Release);
        if stuck {
            self.cut(|_| true);
        }
        let mut trouble = lock(&self.trouble);
        if *trouble != result.clone().err() {
            *trouble = result.clone().err();
            self.changed.fetch_add(1, Ordering::AcqRel);
        }
        result
    }

    /// Puts what is owed on disk now (it waits for the disk: off the GTK thread); what could not be is said, and tried
    /// again until it can.
    pub fn keep_now(self: &Arc<Self>) -> Result<(), Unkept> {
        let r = self.settle();
        if let Err(e) = &r {
            crate::say!("{}", unkept_text(e));
            self.keep_trying();
        }
        r
    }

    /// [`Shared::keep_now`] off this thread.
    pub fn keep_soon(self: &Arc<Self>) {
        let me = self.clone();
        if std::thread::Builder::new().name("cast-phone-keep".into()).spawn(move || drop(me.keep_now())).is_err() {
            let _ = self.keep_now();
        }
    }

    /// [`Shared::keep_now`] off the GTK thread; `done` runs on it once what is owed is on disk (or why not was said).
    pub fn keep_then(self: &Arc<Self>, done: impl FnOnce() + 'static) {
        let (tx, rx) = async_channel::bounded::<()>(1);
        let me = self.clone();
        let spawned = std::thread::Builder::new().name("cast-phone-keep".into()).spawn(move || {
            let _ = me.keep_now();
            let _ = tx.send_blocking(());
        });
        if spawned.is_err() {
            let _ = self.keep_now();
            done();
            return;
        }
        gtk::glib::spawn_future_local(async move {
            let _ = rx.recv().await;
            done();
        });
    }

    fn keep_trying(self: &Arc<Self>) {
        if self.retrying.swap(true, Ordering::AcqRel) {
            return;
        }
        let me = Arc::downgrade(self);
        let spawned = std::thread::Builder::new().name("cast-phone-keep".into()).spawn(move || {
            let mut wait = RETRY.0;
            loop {
                std::thread::sleep(wait);
                let Some(s) = me.upgrade() else { return };
                if s.settle().is_ok() {
                    s.retrying.store(false, Ordering::Release);
                    // (one that failed just now found this thread still here: seen to, not left)
                    if s.trouble().is_none() || s.retrying.swap(true, Ordering::AcqRel) {
                        return;
                    }
                }
                wait = (wait * 2).min(RETRY.1);
            }
        });
        if spawned.is_err() {
            self.retrying.store(false, Ordering::Release);
        }
    }

    /// Lists a connection being served, so that it can be cut; None when it cannot be (it is not served then).
    fn listed(self: &Arc<Self>, stream: &TcpStream) -> Option<Listed> {
        let stream = stream.try_clone().ok()?;
        let id = self.next_conn.fetch_add(1, Ordering::AcqRel);
        lock(&self.conns).insert(id, Conn { stream, device: None });
        Some(Listed { shared: self.clone(), id })
    }

    /// Cuts the connections `which` says (of the phone's id, for one that showed its token): at once, whatever they were
    /// waiting for.
    fn cut(&self, which: impl Fn(Option<&str>) -> bool) {
        for c in lock(&self.conns).values().filter(|c| which(c.device.as_deref())) {
            let _ = c.stream.shutdown(std::net::Shutdown::Both);
        }
    }

    pub fn devices(&self) -> Vec<Device> {
        lock(&self.devices).clone()
    }

    /// Forgets a phone at once: its token opens nothing any more, its connections are cut. It is listed as being revoked
    /// ([`Shared::revoking`]) until it is off the disk, which [`Shared::keep_now`] waits for.
    pub fn forget(&self, id: &str) {
        let mut devices = lock(&self.devices);
        if let Some(i) = devices.iter().position(|d| d.id == id) {
            lock(&self.revoking).push(devices.remove(i));
        }
        drop(devices);
        self.owed_devices.ask();
        self.cut(|d| d == Some(id));
        self.changed.fetch_add(1, Ordering::AcqRel);
    }

    /// Revokes a phone: forgotten at once, then taken off the disk (waited for); why not, when it could not be.
    #[cfg(test)]
    pub fn revoke(self: &Arc<Self>, id: &str) -> Result<(), Unkept> {
        self.forget(id);
        self.keep_now()
    }

    /// The phones revoked that are still on disk (the window says "Revoking…" for each, and that they are gone only
    /// once they are not).
    pub fn revoking(&self) -> Vec<Device> {
        lock(&self.revoking).clone()
    }

    /// The paired phones' list as it is now, and the phones revoked it no longer holds (taken together, under its lock).
    fn devices_body(&self) -> (serde_json::Result<Vec<u8>>, Vec<String>) {
        let devices = lock(&self.devices);
        let gone = lock(&self.revoking).iter().map(|d| d.id.clone()).collect();
        (serde_json::to_vec_pretty(&*devices), gone)
    }

    /// The phones `gone` are off the disk now: no longer listed as being revoked.
    fn off_the_disk(&self, gone: &[String]) {
        let mut revoking = lock(&self.revoking);
        let before = revoking.len();
        revoking.retain(|d| !gone.contains(&d.id));
        if revoking.len() != before {
            self.changed.fetch_add(1, Ordering::AcqRel);
        }
    }

    /// The paired phones as they are now, on disk (with [`Shared::disk`] held). Not for a phone taken away: a failure
    /// leaves what was there.
    fn write_devices(&self) -> std::io::Result<()> {
        let due = self.owed_devices.due();
        let (body, gone) = self.devices_body();
        kept::write(&self.dir.join(DEVICES), &body.map_err(std::io::Error::other)?)?;
        if let Some(asked) = due {
            self.owed_devices.kept.store(asked, Ordering::Release);
        }
        self.off_the_disk(&gone);
        Ok(())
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

    /// A new phone, paired: its id and token (only the token's SHA-256 is kept). One that cannot be kept is not paired.
    fn add(&self, name: &str, ip: IpAddr) -> Result<(String, String), String> {
        let (Some(token), Some(id)) = (random_text::<32>(), random_text::<6>()) else {
            return Err(tr("This computer gave no randomness: nothing was paired.").into());
        };
        // the offer was used: the next one is made when the page shows it
        *lock(&self.pairing) = None;
        lock(&self.devices).push(Device {
            id: id.clone(),
            name: name.to_string(),
            token_sha256: sha256_hex(&token),
            paired: now_s(),
            last_used: Some(now_s()),
            last_ip: Some(ip.to_string()),
        });
        let written = {
            let _one = lock(&self.disk);
            self.write_devices()
        };
        if let Err(e) = written {
            lock(&self.devices).retain(|d| d.id != id);
            return Err(trf("The phone could not be kept on disk, so it was not paired: {why}", &[("why", cast_core::text::humane(&e.to_string()))]));
        }
        self.changed.fetch_add(1, Ordering::AcqRel);
        Ok((id, token))
    }

    /// The paired phone whose token is `token` (every one compared, in constant time), marked as used now from `ip`; the
    /// connection `conn` is its own from here on (under the list's lock: one being revoked is refused here, or cut).
    fn who(&self, token: &str, ip: IpAddr, conn: u64) -> Option<Device> {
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
        if let Some(c) = lock(&self.conns).get_mut(&conn) {
            c.device = Some(out.id.clone());
        }
        drop(list);
        if save {
            // (when it was last used: not worth waiting for a write under way, nor a word when it fails)
            if let Ok(_one) = self.disk.try_lock() {
                let _ = self.write_devices();
            }
            self.changed.fetch_add(1, Ordering::AcqRel);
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

/// What the window says of something that could not be kept.
pub fn unkept_text(u: &Unkept) -> String {
    match u {
        Unkept::Erased(why) => trf(
            "Control by the phone could not be kept on disk ({why}): what was there was erased, so nothing you revoked or turned off comes back; when Kalango Cast is reopened, the phones are paired again. Trying again…",
            &[("why", why.clone())],
        ),
        Unkept::Stuck(why) => trf(
            "Control by the phone could not be kept on disk ({why}), nor what was there erased: it stays off until it can be. If you close Kalango Cast before that, look at the list of phones when you open it again. Trying again…",
            &[("why", why.clone())],
        ),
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
/// The longest name a phone gives itself that is kept.
pub const NAME_MAX: usize = 32;

/// The name a phone gives itself, as the window shows it: letters, digits, spaces and a few marks (`- _ . ' ’ + # &`),
/// at most [`NAME_MAX`] characters; anything else (quotes, parentheses, commas, control and invisible characters) is
/// left out, so a name can never close the quotes around it nor pass for the address next to it.
fn device_name(given: &str) -> String {
    let allowed =
        |c: &char| (c.is_alphanumeric() && !cast_core::text::is_unsafe_char(*c)) || matches!(c, ' ' | '-' | '_' | '.' | '\'' | '’' | '+' | '#' | '&');
    let kept: String = given.chars().map(|c| if c.is_whitespace() { ' ' } else { c }).filter(allowed).collect();
    // (runs of spaces as one)
    let n = kept.split(' ').filter(|w| !w.is_empty()).collect::<Vec<_>>().join(" ").chars().take(NAME_MAX).collect::<String>().trim_end().to_string();
    if n.is_empty() {
        tr("Phone").to_string()
    } else {
        n
    }
}

/// Answers a request from `ip` (a local address: the server checked it) on the connection `conn`. `off`: the control was
/// turned off meanwhile.
pub fn route(req: &Request, (ip, conn): (IpAddr, u64), shared: &Arc<Shared>, ask: &async_channel::Sender<Ask>, off: &Arc<AtomicBool>) -> Response {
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
    if shared.closed() || off.load(Ordering::Acquire) {
        return refused(503, tr("Control by the phone is off: see the computer."));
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
                        let (shared, off) = (shared.clone(), off.clone());
                        Arc::new(move || !off.load(Ordering::Acquire) && !shared.closed())
                    };
                    if ask.send_blocking(Ask::Pair { name: name.clone(), ip, still: still.clone(), reply: tx }).is_err() {
                        return refused(503, tr("Kalango Cast is closing."));
                    }
                    match rx.recv_timeout(ANSWER_WITHIN) {
                        // (turned off while the question was open: nothing is paired)
                        Ok(true) if still() => match shared.add(&name, ip) {
                            Ok((id, token)) => json_response(200, json!({"token": token, "id": id, "name": name})),
                            Err(why) => refused(503, &why),
                        },
                        _ => refused(403, tr("The pairing was not confirmed on the computer.")),
                    }
                }
            }
        }
        (_, "/pair") | (_, "/") => refused(405, "method"),
        (method, path @ ("/status" | "/action")) => {
            let Some(device) = req.token.as_deref().and_then(|t| shared.who(t, ip, conn)) else {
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
                Arc::new(move || !off.load(Ordering::Acquire) && !shared.closed() && shared.paired(&id))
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
    shared: Arc<Shared>,
    pub port: u16,
}

impl Drop for Server {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        if let Some(t) = self.accept.take() {
            let _ = t.join();
        }
        // the connections still open end with it, whatever they were waiting for
        self.shared.cut(|_| true);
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
    let of_server = shared.clone();
    let accept = std::thread::Builder::new()
        .name("cast-phone".into())
        .spawn(move || {
            while !s2.load(Ordering::Acquire) {
                match listener.accept() {
                    Ok((conn, peer)) => {
                        // the internet, or one too many: closed at once (no thread for it)
                        if !crate::obsws::peer_allowed(peer.ip(), true) || clients.load(Ordering::Acquire) >= MAX_CLIENTS || shared.closed() {
                            continue;
                        }
                        // (one that could not be cut is not served)
                        let Some(listed) = shared.listed(&conn) else { continue };
                        clients.fetch_add(1, Ordering::AcqRel);
                        let guard = Client(clients.clone());
                        let (tls, shared, ask, off) = (tls.clone(), shared.clone(), ask.clone(), s2.clone());
                        let _ = std::thread::Builder::new().name("cast-phone-client".into()).spawn(move || {
                            let _guard = guard;
                            // (whole: a closure that only reads its id would leave it behind, off the list at once)
                            let listed = listed;
                            let from = (peer.ip(), listed.id);
                            let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| serve(conn, from, tls, &shared, &ask, &off)));
                        });
                    }
                    Err(_) => std::thread::sleep(Duration::from_millis(50)),
                }
            }
        })
        .map_err(|e| e.to_string())?;
    Ok(Server { stop, accept: Some(accept), shared: of_server, port })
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
fn serve(
    conn: TcpStream,
    (ip, conn_id): (IpAddr, u64),
    tls: Arc<rustls::ServerConfig>,
    shared: &Arc<Shared>,
    ask: &async_channel::Sender<Ask>,
    off: &Arc<AtomicBool>,
) {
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
    let resp = route(&req, (ip, conn_id), shared, ask, off);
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
        s if s < 2 * 86_400 => tr("1 day ago").to_string(),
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
    use std::os::unix::fs::PermissionsExt;

    /// When a phone was last used: one day in the words of one, more in the words of many.
    #[test]
    fn a_day_ago_is_said_as_one() {
        let line = |ago: i64| {
            let d = Device {
                id: "a".into(),
                name: "Celular".into(),
                token_sha256: String::new(),
                paired: 0,
                last_used: Some(1_000_000 - ago),
                last_ip: None,
            };
            device_line(&d, 1_000_000)
        };
        let said = |ago: &str| trf("last used {ago}", &[("ago", ago.to_string())]);
        let days = |n: &str| trf("{n} days ago", &[("n", n.to_string())]);
        assert_eq!(line(86_400), said(tr("1 day ago")));
        assert_eq!(line(2 * 86_400 - 1), said(tr("1 day ago")), "still one day");
        assert_eq!(line(2 * 86_400), said(&days("2")));
        assert_eq!(line(9 * 86_400 + 5), said(&days("9")));
    }

    /// "482 913" (as a person may type it).
    fn code_text(code: &str) -> String {
        format!("{} {}", &code[..3], &code[3..])
    }

    fn dir(name: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("kalango-cast-phone-{name}-{}", std::process::id()));
        // (one a test that failed left read-only)
        let _ = std::fs::set_permissions(&d, std::fs::Permissions::from_mode(0o700));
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
        assert_eq!(s.who(&token, ip, 0).unwrap().name, "Celular da Marina");
        assert!(s.who("other", ip, 0).is_none());
        // kept across a restart
        assert_eq!(Shared::new(&d).who(&token, ip, 0).map(|d| d.id), Some(id.clone()));
        s.revoke(&id).unwrap();
        assert!(s.who(&token, ip, 0).is_none(), "revoked at once");
        assert!(Shared::new(&d).who(&token, ip, 0).is_none(), "and for good");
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
        assert_eq!(device_name(&"x".repeat(100)).chars().count(), NAME_MAX);
        // a name that closes its quotes and imitates an address is shown as plain words (F15)
        let forged = device_name("Celular da Maria\" (192.168.0.5, na rede local) \u{2014} confiável");
        assert_eq!(forged, "Celular da Maria 192.168.0.5 na");
        assert!(!forged.contains(['"', '(', ')', ',']));
        assert_eq!(device_name("João’s\u{202e}  Pixel\t7"), "João’s Pixel 7", "no direction marks, one space");
        assert_eq!(device_name("\"\"()"), tr("Phone"));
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
        assert_eq!(route(&evil, ("127.0.0.1".parse().unwrap(), 0), &shared2, &tx2, &Arc::default()).status, 403);
        let form = Request { origin: None, content_type: Some("text/plain".into()), ..evil };
        assert_eq!(route(&form, ("127.0.0.1".parse().unwrap(), 0), &shared2, &tx2, &Arc::default()).status, 415);
        assert_eq!(
            *asked.lock().unwrap(),
            ["pair Recusado", "pair Celular da Marina", "Celular da Marina Status", "Celular da Marina Record", "Celular da Marina Scene(1)"]
        );
        // revoked: refused at once
        let id = shared.devices()[0].id.clone();
        shared.revoke(&id).unwrap();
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
            let asked = std::thread::spawn(move || route(&req, (ip, 0), &s2, &t2, &o2));
            let Ask::Act { still, reply, action, .. } = rx.recv_blocking().unwrap() else { panic!("an action") };
            assert_eq!(action, Action::Record);
            assert!(still(), "it may ask");
            if revoke {
                shared.revoke(&id).unwrap();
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
        let asked = std::thread::spawn(move || route(&req, (ip, 0), &s2, &t2, &o2).status);
        let Ask::Pair { reply, .. } = rx.recv_blocking().unwrap() else { panic!("a pairing") };
        off.store(true, Ordering::Release);
        let _ = reply.send(true);
        assert_eq!(asked.join().unwrap(), 403);
        assert_eq!(shared.devices().len(), before, "nothing was paired");
        let _ = std::fs::remove_dir_all(&d);
    }

    fn here() -> IpAddr {
        "192.168.1.20".parse().unwrap()
    }

    /// Whether a phone with `token` is let in.
    fn lets_in(s: &Arc<Shared>, token: &str) -> bool {
        let req = Request { method: "GET".into(), path: "/status".into(), token: Some(token.into()), ..Request::default() };
        // (the studio is gone: one let in hears that, 503 with other words; one not let in, 401, or that the control is off)
        let (tx, rx) = async_channel::bounded(1);
        drop(rx);
        let r = route(&req, (here(), 0), s, &tx, &Arc::default());
        lock(&s.fails).clear();
        r.status == 503 && !s.closed()
    }

    fn until(what: &str, done: impl Fn() -> bool) {
        let t0 = Instant::now();
        while !done() {
            assert!(t0.elapsed() < Duration::from_secs(20), "{what}");
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    /// Something in the way of every new version of the file `name` (a write that fails, really): what is put back.
    fn in_the_way(d: &Path, name: &str) -> PathBuf {
        let p = kept::beside(&d.join(name));
        std::fs::create_dir_all(p.join("x")).unwrap();
        p
    }

    fn modes(changes: &[(&Path, u32)]) {
        for (p, m) in changes {
            std::fs::set_permissions(p, std::fs::Permissions::from_mode(*m)).unwrap();
        }
    }

    /// Security review (2026-12-06): a phone revoked with the disk full came back when the app was reopened. The list that
    /// cannot be written is erased: reopened, nobody on it is let in; the failure is said; and it is tried again until
    /// what is on disk is the list without that phone.
    #[test]
    fn a_phone_revoked_with_a_write_that_fails_never_comes_back() {
        let d = dir("full");
        let s = Shared::new(&d);
        let ((a, a_token), (_, b_token)) = (s.add("A", here()).unwrap(), s.add("B", here()).unwrap());
        let way = in_the_way(&d, DEVICES);
        assert!(matches!(s.revoke(&a), Err(Unkept::Erased(_))), "said");
        assert!(matches!(s.trouble(), Some(Unkept::Erased(_))), "for the window too");
        assert!(!lets_in(&s, &a_token) && lets_in(&s, &b_token), "at once, and only that one");
        let reopened = Shared::new(&d);
        assert!(!lets_in(&reopened, &a_token), "the revoked phone is not let in when the app is opened again");
        drop(reopened);
        std::fs::remove_dir_all(&way).unwrap();
        until("kept in the end", || s.trouble().is_none());
        let reopened = Shared::new(&d);
        assert!(!lets_in(&reopened, &a_token) && lets_in(&reopened, &b_token), "then the others are kept");
        let _ = std::fs::remove_dir_all(&d);
    }

    /// Not even erased (a read-only folder and file): the control stays off, for every phone, also when reopened like that;
    /// and once the folder can be changed, the revoked phone is off the disk before anyone is let in.
    #[test]
    fn a_list_that_cannot_be_erased_keeps_the_control_off() {
        // SAFETY: geteuid only reads.
        if unsafe { libc::geteuid() } == 0 {
            return eprintln!("root writes anywhere: skipped");
        }
        for reopen in [false, true] {
            let d = dir(if reopen { "stuck-reopened" } else { "stuck" });
            let s = Shared::new(&d);
            let ((a, a_token), (_, b_token)) = (s.add("A", here()).unwrap(), s.add("B", here()).unwrap());
            let file = d.join(DEVICES);
            modes(&[(&file, 0o400), (&d, 0o500)]);
            assert!(matches!(s.revoke(&a), Err(Unkept::Stuck(_))));
            assert!(s.closed() && s.trouble().is_some());
            assert!(!lets_in(&s, &a_token) && !lets_in(&s, &b_token), "off for everyone");
            let s = if reopen {
                drop(s);
                Shared::new(&d)
            } else {
                s
            };
            assert!(s.closed() && !lets_in(&s, &a_token));
            modes(&[(&d, 0o700), (&file, 0o600)]);
            until("on again by itself", || !s.closed() && s.trouble().is_none());
            assert!(!lets_in(&s, &a_token), "reopened meanwhile: {reopen}");
            assert_eq!(lets_in(&s, &b_token), !reopen, "a list that was not believed is not believed later");
            assert!(!lets_in(&Shared::new(&d), &a_token));
            let _ = std::fs::remove_dir_all(&d);
        }
    }

    /// The same for the switch: turned off with a write that fails, it is off when the app is opened again.
    #[test]
    fn a_control_turned_off_with_a_write_that_fails_stays_off() {
        let d = dir("off");
        let s = Shared::new(&d);
        s.choose(Settings { enabled: true, ..Settings::default() });
        s.keep_now().unwrap();
        assert!(Settings::load(&d).enabled);
        let way = in_the_way(&d, SETTINGS);
        s.choose(Settings::default());
        assert!(matches!(s.keep_now(), Err(Unkept::Erased(_))));
        assert!(!Settings::load(&d).enabled && !Shared::new(&d).settings().enabled);
        std::fs::remove_dir_all(way).unwrap();
        until("kept in the end", || s.trouble().is_none());
        assert!(d.join(SETTINGS).exists() && !Settings::load(&d).enabled);
        let _ = std::fs::remove_dir_all(&d);
    }

    /// Security review (2026-12-08): the switch of a folder that cannot be changed may be one that was turned off and could
    /// not be kept. It is off, like its list is empty, and stays off once the folder can be changed.
    #[test]
    fn a_switch_in_a_folder_that_cannot_be_changed_is_off() {
        // SAFETY: geteuid only reads.
        if unsafe { libc::geteuid() } == 0 {
            return eprintln!("root writes anywhere: skipped");
        }
        let d = dir("stale-on");
        let s = Shared::new(&d);
        s.choose(Settings { enabled: true, ..Settings::default() });
        s.keep_now().unwrap();
        drop(s);
        assert!(Shared::new(&d).settings().enabled, "on, in a folder that can be changed");
        modes(&[(&d, 0o500)]);
        let s = Shared::new(&d);
        let (on, closed) = (s.settings().enabled, s.closed());
        modes(&[(&d, 0o700)]);
        assert!(!on && closed);
        until("the folder changed again", || !s.closed() && s.trouble().is_none());
        assert!(!s.settings().enabled && !Settings::load(&d).enabled, "nor later, nor when reopened");
        let _ = std::fs::remove_dir_all(&d);
    }

    /// Security review (2026-12-08): the app's end joins no thread, so a phone revoked right before quitting came back.
    /// Quit at once (in a child process, with the disk busy meanwhile), the phone stays revoked and the switch off; a disk
    /// that never answers does not hold the end.
    #[test]
    fn a_phone_revoked_right_before_quitting_stays_revoked() {
        for busy_ms in ["500", "600000"] {
            let d = dir("quit");
            let s = Shared::new(&d);
            let ((_, a_token), (_, b_token)) = (s.add("A", here()).unwrap(), s.add("B", here()).unwrap());
            s.choose(Settings { enabled: true, ..Settings::default() });
            s.keep_now().unwrap();
            drop(s);
            let mut child = std::process::Command::new(std::env::current_exe().unwrap())
                .args(["--exact", "phone::tests::revokes_and_quits", "--ignored", "--test-threads=1"])
                .env_clear()
                .env("KALANGO_CAST_TEST_QUIT", &d)
                .env("KALANGO_CAST_TEST_BUSY", busy_ms)
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .spawn()
                .unwrap();
            let t0 = Instant::now();
            let status = loop {
                if let Some(status) = child.try_wait().unwrap() {
                    break status;
                }
                if t0.elapsed() > Duration::from_secs(30) {
                    let _ = child.kill();
                    let _ = child.wait();
                    panic!("the end waited for the disk for ever");
                }
                std::thread::sleep(Duration::from_millis(20));
            };
            assert_eq!(status.code(), Some(7), "{status:?}");
            if busy_ms == "500" {
                let s = Shared::new(&d);
                assert!(!lets_in(&s, &a_token), "the revoked phone came back");
                assert!(lets_in(&s, &b_token) && !s.settings().enabled);
            }
            let _ = std::fs::remove_dir_all(&d);
        }
    }

    /// The child of [`a_phone_revoked_right_before_quitting_stays_revoked`] (only there: run with the other ignored tests,
    /// it does nothing): what the window does, then the app's end at once.
    #[test]
    #[ignore]
    fn revokes_and_quits() {
        let Some(d) = std::env::var_os("KALANGO_CAST_TEST_QUIT") else { return };
        let busy = Duration::from_millis(std::env::var("KALANGO_CAST_TEST_BUSY").unwrap().parse().unwrap());
        let s = Shared::new(Path::new(&d));
        let a = s.devices().into_iter().find(|d| d.name == "A").unwrap().id;
        let (tx, rx) = mpsc::channel();
        let disk = s.clone();
        std::thread::spawn(move || {
            let _one = lock(&disk.disk);
            tx.send(()).unwrap();
            std::thread::sleep(busy);
        });
        rx.recv().unwrap();
        s.forget(&a);
        s.choose(Settings::default());
        s.keep_soon();
        drop(s);
        crate::app::end_now(gtk::glib::ExitCode::from(7));
    }

    /// Security review (2026-12-10): a phone revoked and the app killed (kill -9) right after could come back: the window
    /// said it was gone before the list without it was on disk. Killed at several instants after the click and after the
    /// window said it was gone (the app going on pairing phones, the list written again and again), a phone said gone
    /// never comes back, and the list on disk is never torn: the other phone always stays.
    #[test]
    fn a_phone_said_revoked_never_comes_back_after_a_kill() {
        // (microseconds after the word)
        let kills = [("revoking", 0u64), ("revoking", 50), ("revoking", 300), ("revoking", 1500)]
            .into_iter()
            .chain([0u64, 0, 0, 20, 100, 500, 2_000, 10_000].map(|us| ("said gone", us)));
        let mut came_back = 0;
        for (word, us) in kills {
            let d = dir("kill");
            let s = Shared::new(&d);
            let ((_, a_token), (_, b_token)) = (s.add("A", here()).unwrap(), s.add("B", here()).unwrap());
            s.choose(Settings { enabled: true, ..Settings::default() });
            s.keep_now().unwrap();
            drop(s);
            let mut child = std::process::Command::new(std::env::current_exe().unwrap())
                .args(["--exact", "phone::tests::revokes_and_is_killed", "--ignored", "--test-threads=1", "--nocapture"])
                .env_clear()
                .env("KALANGO_CAST_TEST_KILL", &d)
                .stdout(std::process::Stdio::piped())
                .stderr(std::process::Stdio::null())
                .spawn()
                .unwrap();
            let out = child.stdout.take().unwrap();
            let (tx, rx) = mpsc::channel();
            let reader = std::thread::spawn(move || {
                let mut said = Vec::new();
                for line in std::io::BufRead::lines(std::io::BufReader::new(out)).map_while(Result::ok) {
                    let _ = tx.send(line.clone());
                    said.push(line);
                }
                said
            });
            let t0 = Instant::now();
            loop {
                match rx.recv_timeout(Duration::from_secs(30).saturating_sub(t0.elapsed())) {
                    Ok(l) if l == word => break,
                    Ok(_) => {}
                    Err(_) => {
                        let _ = child.kill();
                        let _ = child.wait();
                        panic!("the child never said {word:?}");
                    }
                }
            }
            let t = Instant::now();
            while t.elapsed() < Duration::from_micros(us) {
                std::hint::spin_loop();
            }
            // (SIGKILL: nothing of the app's end runs)
            child.kill().unwrap();
            child.wait().unwrap();
            let said = reader.join().unwrap();
            let s = Shared::new(&d);
            let back = lets_in(&s, &a_token);
            assert!(!(back && said.iter().any(|l| l == "said gone")), "killed {us} µs after {word:?}: said gone, came back");
            assert!(lets_in(&s, &b_token), "killed {us} µs after {word:?}: the list on disk was torn, the other phone lost");
            came_back += usize::from(back);
            drop(s);
            let _ = std::fs::remove_dir_all(&d);
        }
        // (whether a kill landed before the list was written, at the click, is up to the machine: said only)
        eprintln!("killed before it was off the disk (and so not said gone): {came_back}");
    }

    /// The child of [`a_phone_said_revoked_never_comes_back_after_a_kill`] (only there: run with the other ignored tests,
    /// it does nothing): what the window does to revoke "A", the word when it would say it is gone, then the app going on
    /// until it is killed.
    #[test]
    #[ignore]
    fn revokes_and_is_killed() {
        let Some(d) = std::env::var_os("KALANGO_CAST_TEST_KILL") else { return };
        let s = Shared::new(Path::new(&d));
        let a = s.devices().into_iter().find(|d| d.name == "A").unwrap().id;
        // (on lines of their own: the test's name is on the first one, without its end)
        println!("\nrevoking");
        s.forget(&a);
        s.keep_soon();
        // what the window lists: gone once it is neither paired nor being revoked
        let t0 = Instant::now();
        while s.devices().iter().chain(&s.revoking()).any(|d| d.id == a) {
            assert!(t0.elapsed() < Duration::from_secs(20), "never off the disk");
            std::thread::sleep(Duration::from_micros(50));
        }
        println!("\nsaid gone");
        for i in 0..400 {
            let _ = s.add(&format!("C{i}"), here());
        }
        std::thread::sleep(Duration::from_secs(30));
    }

    /// A phone that cannot be kept is not paired (said to it), and the ones there were stay.
    #[test]
    fn a_phone_that_cannot_be_kept_is_not_paired() {
        let d = dir("not-kept");
        let s = Shared::new(&d);
        let (_, a_token) = s.add("A", here()).unwrap();
        let way = in_the_way(&d, DEVICES);
        assert!(s.add("B", here()).is_err());
        assert_eq!(s.devices().len(), 1);
        assert!(lets_in(&s, &a_token) && lets_in(&Shared::new(&d), &a_token));
        std::fs::remove_dir_all(way).unwrap();
        let _ = std::fs::remove_dir_all(&d);
    }

    /// Phones in use (each writes the list now and then) while one is revoked: a list from before never lands over the one
    /// without it.
    #[test]
    fn a_list_from_before_never_lands_over_a_revocation() {
        let d = dir("race");
        let s = Shared::new(&d);
        let (_, kept_token) = s.add("fica", here()).unwrap();
        for turn in 0..12u8 {
            let (id, token) = s.add("sai", here()).unwrap();
            let stop = Arc::new(AtomicBool::new(false));
            let users: Vec<_> = (0..4u8)
                .map(|k| {
                    let (s, stop, token) = (s.clone(), stop.clone(), kept_token.clone());
                    std::thread::spawn(move || {
                        let mut n = 0u8;
                        while !stop.load(Ordering::Acquire) {
                            // from another address every time: a write every time
                            n = n.wrapping_add(1);
                            s.who(&token, IpAddr::from([10, turn, k, n]), 0);
                        }
                    })
                })
                .collect();
            std::thread::sleep(Duration::from_millis(5));
            s.revoke(&id).unwrap();
            std::thread::sleep(Duration::from_millis(5));
            stop.store(true, Ordering::Release);
            users.into_iter().for_each(|u| u.join().unwrap());
            let on_disk = std::fs::read_to_string(d.join(DEVICES)).unwrap();
            assert!(!on_disk.contains(&sha256_hex(&token)), "turn {turn}");
        }
        let _ = std::fs::remove_dir_all(&d);
    }

    /// Revoking cuts the phone's open connections at once, whatever they wait for (here a question nobody answers), and
    /// only that phone's; turning the control off cuts all of them.
    #[test]
    fn revoking_cuts_the_phones_connections_and_turning_off_cuts_all() {
        let d = dir("cut");
        let identity = Identity::load_or_make(&d, &certificate_names(&[])).unwrap();
        let s = Shared::new(&d);
        let ((a, a_token), (_, b_token)) = (s.add("A", here()).unwrap(), s.add("B", here()).unwrap());
        let (tx, rx) = async_channel::unbounded::<Ask>();
        let server = start_on(Ipv4Addr::LOCALHOST, 0, &identity, s.clone(), tx).unwrap();
        let port = server.port;
        let waiting = |token: &str| {
            let (cert, token) = (identity.cert_der.clone(), token.to_string());
            std::thread::spawn(move || https(port, &cert, "POST", "/action", Some(&token), r#"{"action":"record"}"#).0)
        };
        let (wa, wb) = (waiting(&a_token), waiting(&b_token));
        // both questions asked, neither answered (held here)
        let held: Vec<Ask> = (0..2).map(|_| rx.recv_blocking().unwrap()).collect();
        let t0 = Instant::now();
        s.revoke(&a).unwrap();
        until("the revoked phone's connection ends", || wa.is_finished());
        let cut = t0.elapsed();
        assert!(cut < Duration::from_secs(5), "cut after {cut:?}");
        assert_eq!(wa.join().unwrap(), 0, "with no answer");
        std::thread::sleep(Duration::from_millis(200));
        assert!(!wb.is_finished(), "the other phone's goes on");
        for ask in &held {
            let Ask::Act { id, still, .. } = ask else { panic!("an action") };
            assert_eq!(still(), *id != a, "what the revoked phone had asked counts for nothing any more");
        }
        drop(server);
        until("turned off, the rest end", || wb.is_finished());
        assert_eq!(wb.join().unwrap(), 0);
        drop(held);
        until("none left listed", || lock(&s.conns).is_empty());
        let _ = std::fs::remove_dir_all(&d);
    }

    /// A certificate set cut short (its certificate could not be written after its key was) is not taken for a whole one.
    #[test]
    fn a_certificate_and_a_key_that_are_not_each_others_are_never_used() {
        let d = dir("half");
        let names = |n: u8| certificate_names(&[Ipv4Addr::new(192, 168, 0, n)]);
        Identity::load_or_make(&d, &names(1)).unwrap();
        let way = in_the_way(&d, "certificado.der");
        assert!(Identity::load_or_make(&d, &names(2)).is_err(), "said");
        std::fs::remove_dir_all(way).unwrap();
        let again = Identity::load_or_make(&d, &names(1)).unwrap();
        assert!(again.tls().is_ok(), "the key is the certificate's");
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
