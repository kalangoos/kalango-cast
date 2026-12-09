//! What the recordings, the live and the previews cover: the windows the person marked as private, and password managers
//! known by name. While one of them is open on a screen, everything captured of that screen is covered (a plain dark
//! picture in its place) before it is encoded; a captured window that is one of them is covered itself. And, at once and
//! whatever is open, every screen and window while the person says so ([`Covers::set_now`]: Ctrl+Shift+H).
//!
//! The whole screen, never only the window's rectangle: its menus and tooltips come out of its rectangle, it moves while
//! it opens, closes or is dragged, and the workspaces of a screen slide past one another under a gesture the compositor
//! does not tell of. So it counts as on its screen on any workspace of it, for a moment after it is gone
//! ([`AFTER`]: the animation it closes with), and what is not known (the compositor does not answer, a window on no
//! workspace: being dragged) covers every screen.
//!
//! Which windows are open, and where, is the compositor's word: niri says it on its IPC socket ([`crate::focus`]), event by
//! event. Without one it cannot be had: turning it on is refused ([`PLACES_UNKNOWN`]), never left to chance. What it covers
//! is a window of the compositor: not a notification, nor a prompt drawn on a layer of its own.

use std::collections::{BTreeMap, BTreeSet};
use std::io::{BufRead, BufReader, Write};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::thread::JoinHandle;
use std::time::Duration;

use cast_core::clock::monotonic_ns;
use cast_core::Source;
use serde_json::{json, Value};

/// Why the private windows cannot be covered here.
pub const PLACES_UNKNOWN: &str =
    cast_core::i18n::n_("The compositor of this session does not say which windows are open and where: private windows cannot be hidden");

/// How long a screen stays covered after the last private window left it (it is still seen closing or moving away).
pub const AFTER: Duration = Duration::from_millis(1500);

/// How long a screen's frame waits before it is looked at: the compositor's word on a window that opened goes out right
/// after the first frame that shows it, so a frame is judged by what was said a moment after it came.
pub const SETTLE: Duration = Duration::from_millis(8);

/// How soon a watch whose socket went away tries it again.
const AGAIN: Duration = Duration::from_millis(300);

/// The most the person may mark, and the longest each.
pub const MAX_MARKED: usize = 64;
pub const MAX_TEXT: usize = 120;

/// Password managers and what asks for passwords, by a part of their app's name ("org.keepassxc.KeePassXC": "keepassxc").
pub const KNOWN: &[&str] = &[
    "keepassxc",
    "keepass",
    "keepass2",
    "bitwarden",
    "1password",
    "onepassword",
    "seahorse",
    "kwalletmanager",
    "kwalletmanager5",
    "enpass",
    "nordpass",
    "dashlane",
    "lastpass",
    "keeperpasswordmanager",
    "protonpass",
    "proton-pass",
    "buttercup",
    "padloc",
    "qtpass",
    "gopass",
    "secrets",
    "passwords",
    "authenticator",
    "pinentry",
    "pinentry-gtk",
    "pinentry-gtk2",
    "pinentry-gtk-2",
    "pinentry-gnome3",
    "pinentry-qt",
    "pinentry-qt5",
    "pinentry-qt6",
    "gcr-prompter",
    "ssh-askpass",
    "ksshaskpass",
    "seahorse-ssh-askpass",
    "polkit-gnome-authentication-agent-1",
    "polkit-kde-authentication-agent-1",
    "polkit-mate-authentication-agent-1",
    "lxqt-policykit-agent",
];

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// Lower case, accents off: how names are compared.
fn plain(s: &str) -> String {
    s.to_lowercase()
        .chars()
        .map(|c| match c {
            'á' | 'à' | 'â' | 'ã' | 'ä' => 'a',
            'é' | 'è' | 'ê' | 'ë' => 'e',
            'í' | 'ì' | 'î' | 'ï' => 'i',
            'ó' | 'ò' | 'ô' | 'õ' | 'ö' => 'o',
            'ú' | 'ù' | 'û' | 'ü' => 'u',
            'ç' => 'c',
            'ñ' => 'n',
            c => c,
        })
        .collect()
}

/// Whether a window (its app's id and its title) is private: one of [`KNOWN`] by its app, or one of `marked` (the app's
/// name, whole or one of its dotted parts; or words of its title).
pub fn is_private(app: &str, title: &str, marked: &[String]) -> bool {
    let (app, title) = (plain(app), plain(title));
    let is_app = |name: &str| !app.is_empty() && (app == name || app.split('.').any(|part| part == name));
    KNOWN.iter().any(|k| is_app(k))
        || marked.iter().map(|m| plain(m.trim())).filter(|m| !m.is_empty()).any(|m| is_app(&m) || (m.chars().count() >= 3 && title.contains(&m)))
}

/// A window as the compositor tells of it.
#[derive(Clone, Debug, PartialEq)]
struct Win {
    app: String,
    title: String,
    workspace: Option<u64>,
}

/// The windows and the workspaces, as the compositor said them so far (None: not said yet).
#[derive(Debug, Default)]
struct Desk {
    windows: Option<BTreeMap<u64, Win>>,
    /// Each workspace's screen (its connector).
    workspaces: Option<BTreeMap<u64, Option<String>>>,
}

/// What is hidden by the windows open.
#[derive(Clone, Debug, Default, PartialEq)]
struct Found {
    /// Where a private window is cannot be told: every screen.
    everywhere: bool,
    /// The screens with one, and its name on each.
    screens: BTreeMap<String, String>,
    /// The private windows themselves.
    windows: BTreeSet<u64>,
}

fn window_of(v: &Value) -> Option<(u64, Win)> {
    let text = |k: &str| v[k].as_str().unwrap_or("").to_string();
    Some((v["id"].as_u64()?, Win { app: text("app_id"), title: text("title"), workspace: v["workspace_id"].as_u64() }))
}

impl Desk {
    /// Takes one line of niri's event stream; whether it changed anything. Err: an event of the kind it follows, that
    /// cannot be read (nothing is known any more).
    fn take(&mut self, line: &str) -> Result<bool, ()> {
        let Ok(v) = serde_json::from_str::<Value>(line) else { return Err(()) };
        if let Some(e) = v.get("WindowsChanged") {
            let list = e["windows"].as_array().ok_or(())?;
            let all: Option<BTreeMap<u64, Win>> = list.iter().map(window_of).collect();
            self.windows = Some(all.ok_or(())?);
            return Ok(true);
        }
        if let Some(e) = v.get("WindowOpenedOrChanged") {
            let (id, w) = window_of(&e["window"]).ok_or(())?;
            let all = self.windows.as_mut().ok_or(())?;
            return Ok(all.insert(id, w.clone()).as_ref() != Some(&w));
        }
        if let Some(e) = v.get("WindowClosed") {
            let id = e["id"].as_u64().ok_or(())?;
            return Ok(self.windows.as_mut().ok_or(())?.remove(&id).is_some());
        }
        if let Some(e) = v.get("WorkspacesChanged") {
            let list = e["workspaces"].as_array().ok_or(())?;
            let all: Option<BTreeMap<u64, Option<String>>> =
                list.iter().map(|w| Some((w["id"].as_u64()?, w["output"].as_str().map(str::to_string)))).collect();
            self.workspaces = Some(all.ok_or(())?);
            return Ok(true);
        }
        Ok(false)
    }

    /// What the windows open hide (None: not known yet).
    fn found(&self, marked: &[String]) -> Option<Found> {
        let (windows, workspaces) = (self.windows.as_ref()?, self.workspaces.as_ref()?);
        let mut out = Found::default();
        for (id, w) in windows.iter().filter(|(_, w)| is_private(&w.app, &w.title, marked)) {
            out.windows.insert(*id);
            match w.workspace.and_then(|s| workspaces.get(&s)).and_then(Option::as_ref) {
                Some(screen) => {
                    let name = if w.title.trim().is_empty() { &w.app } else { &w.title };
                    out.screens.entry(screen.clone()).or_insert_with(|| name.clone());
                }
                // on no workspace (being dragged), or one on no screen that is known
                None => out.everywhere = true,
            }
        }
        Some(out)
    }
}

/// What is hidden now, with what was a moment ago.
#[derive(Debug, Default)]
struct Hidden {
    /// The compositor's word is there; None: not known, every screen and window is covered.
    found: Option<Found>,
    /// What was hidden and is not any more: until when it still is (monotonic ns).
    leaving: BTreeMap<String, u64>,
    everywhere_until: u64,
}

impl Hidden {
    /// What is found now takes the place of what was; a screen no longer hidden stays so until `now` + [`AFTER`].
    fn set(&mut self, found: Option<Found>, now: u64) {
        let until = now + AFTER.as_nanos() as u64;
        self.leaving.retain(|_, t| *t > now);
        match &self.found {
            // what was not known covered everything: nothing to let go slowly (no window was told of)
            None => {}
            Some(old) => {
                if old.everywhere && !found.as_ref().is_some_and(|f| f.everywhere) {
                    self.everywhere_until = until;
                }
                for s in old.screens.keys().filter(|s| !found.as_ref().is_some_and(|f| f.screens.contains_key(*s))) {
                    self.leaving.insert(s.clone(), until);
                }
            }
        }
        self.found = found;
    }

    fn covers(&self, source: &Source, now: u64) -> bool {
        let Some(f) = &self.found else { return is_screen(source) };
        match source {
            Source::Window { id } => f.windows.contains(id),
            Source::Monitor { connector } | Source::Area { connector, .. } => {
                f.everywhere
                    || now < self.everywhere_until
                    || f.screens.contains_key(connector)
                    || self.leaving.get(connector).is_some_and(|t| now < *t)
            }
            _ => false,
        }
    }
}

#[derive(Default)]
struct Inner {
    /// Every screen and window is covered, by the person's word.
    now: AtomicBool,
    /// The private windows are.
    on: AtomicBool,
    state: Mutex<(Desk, Hidden, Vec<String>)>,
    watch: Mutex<Option<Watch>>,
}

/// What is covered, shared by the service, its recordings and its previews. Nothing until it is asked.
#[derive(Clone, Default)]
pub struct Covers(Arc<Inner>);

impl std::fmt::Debug for Covers {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Covers")
    }
}

impl Covers {
    /// The one of this process: its recordings and previews are covered by it (a process is in one session). A test's own
    /// thread may have another ([`with`]).
    pub fn here() -> Covers {
        #[cfg(test)]
        if let Some(c) = HERE.with(|h| h.borrow().clone()) {
            return c;
        }
        static ONE: std::sync::OnceLock<Covers> = std::sync::OnceLock::new();
        ONE.get_or_init(Covers::default).clone()
    }

    /// Whether what is captured of `source` is covered now. Only screens and windows ever are.
    pub fn covers(&self, source: &Source) -> bool {
        if !is_screen(source) {
            return false;
        }
        if self.0.now.load(Ordering::Acquire) {
            return true;
        }
        self.0.on.load(Ordering::Acquire) && lock(&self.0.state).1.covers(source, monotonic_ns())
    }

    /// A frame of `source` just came: with the private windows covered, waits [`SETTLE`] before it is looked at (on its
    /// capture's thread).
    pub fn settle(&self, source: &Source) {
        if is_screen(source) && self.0.on.load(Ordering::Acquire) {
            std::thread::sleep(SETTLE);
        }
    }

    /// Covers every screen and window at once, or not any more (what the private windows cover stays covered).
    pub fn set_now(&self, on: bool) {
        self.0.now.store(on, Ordering::Release);
    }

    /// Covers the private windows (`marked`: the ones the person marked, besides the known ones), or not any more. Err: the
    /// compositor does not say what is open.
    pub fn set(&self, on: bool, marked: Vec<String>) -> Result<(), String> {
        if on && crate::focus::socket().is_none() && lock(&self.0.watch).is_none() {
            return Err(cast_core::tr(PLACES_UNKNOWN).to_string());
        }
        self.set_on(on, marked, crate::focus::socket())
    }

    /// [`Covers::set`] with the compositor's `socket`.
    fn set_on(&self, on: bool, marked: Vec<String>, socket: Option<PathBuf>) -> Result<(), String> {
        let mut watch = lock(&self.0.watch);
        {
            let mut st = lock(&self.0.state);
            st.2 = marked;
            let found = st.0.found(&st.2);
            st.1.set(found, monotonic_ns());
        }
        if !on {
            self.0.on.store(false, Ordering::Release);
            // (its thread ends: what it knew is forgotten)
            drop(watch.take());
            *lock(&self.0.state) = Default::default();
            return Ok(());
        }
        if watch.is_none() {
            let socket = socket.ok_or_else(|| cast_core::tr(PLACES_UNKNOWN).to_string())?;
            // covered from now: until the compositor says what is open, nothing is known
            *watch = Some(Watch::start(&socket, Arc::downgrade(&self.0)).map_err(|e| e.to_string())?);
        }
        self.0.on.store(true, Ordering::Release);
        Ok(())
    }

    /// What is covered, for the person's app: whether it can be, whether it is asked, and the screens covered with why.
    pub fn status(&self) -> Value {
        let on = self.0.on.load(Ordering::Acquire);
        let st = lock(&self.0.state);
        let (known, everywhere, screens) = match &st.1.found {
            Some(f) if on => (true, f.everywhere, json!(f.screens)),
            _ => (!on, false, json!({})),
        };
        json!({
            "available": crate::focus::available(),
            "on": on,
            "now": self.0.now.load(Ordering::Acquire),
            "known": known,
            "everywhere": everywhere,
            "screens": screens,
        })
    }
}

fn is_screen(source: &Source) -> bool {
    matches!(source, Source::Monitor { .. } | Source::Area { .. } | Source::Window { .. })
}

#[cfg(test)]
thread_local! {
    static HERE: std::cell::RefCell<Option<Covers>> = const { std::cell::RefCell::new(None) };
}

/// Runs `f` with `covers` as this test thread's [`Covers::here`].
#[cfg(test)]
pub(crate) fn with<T>(covers: &Covers, f: impl FnOnce() -> T) -> T {
    HERE.with(|h| *h.borrow_mut() = Some(covers.clone()));
    let out = f();
    HERE.with(|h| *h.borrow_mut() = None);
    out
}

/// The thread that follows the compositor's windows; it connects again when the socket goes away (nothing is known until
/// it answers again).
struct Watch {
    stop: Arc<AtomicBool>,
    stream: Arc<Mutex<Option<UnixStream>>>,
    thread: Option<JoinHandle<()>>,
}

impl Watch {
    fn start(socket: &Path, inner: std::sync::Weak<Inner>) -> std::io::Result<Watch> {
        let stop = Arc::new(AtomicBool::new(false));
        let stream: Arc<Mutex<Option<UnixStream>>> = Arc::default();
        let (stop2, stream2, socket) = (stop.clone(), stream.clone(), socket.to_path_buf());
        let thread = std::thread::Builder::new().name("cast-privacy".into()).spawn(move || follow(&socket, &inner, &stop2, &stream2))?;
        Ok(Watch { stop, stream, thread: Some(thread) })
    }
}

impl Drop for Watch {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        if let Some(s) = lock(&self.stream).as_ref() {
            let _ = s.shutdown(std::net::Shutdown::Both);
        }
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

fn follow(socket: &Path, inner: &std::sync::Weak<Inner>, stop: &AtomicBool, slot: &Mutex<Option<UnixStream>>) {
    while !stop.load(Ordering::Acquire) {
        if let Ok(s) = UnixStream::connect(socket) {
            if let Ok(reader) = s.try_clone() {
                *lock(slot) = Some(s);
                if !stop.load(Ordering::Acquire) {
                    read_events(reader, inner);
                }
                *lock(slot) = None;
            }
        }
        // gone (or never there): nothing is known, so everything is covered, until it answers again
        let Some(i) = inner.upgrade() else { return };
        {
            let mut st = lock(&i.state);
            st.0 = Desk::default();
            st.1.set(None, monotonic_ns());
        }
        drop(i);
        let mut waited = Duration::ZERO;
        while waited < AGAIN && !stop.load(Ordering::Acquire) {
            std::thread::sleep(Duration::from_millis(50));
            waited += Duration::from_millis(50);
        }
    }
}

/// Asks for the event stream on `s` and follows it until it ends, or says something that cannot be read.
fn read_events(mut s: UnixStream, inner: &std::sync::Weak<Inner>) {
    if s.write_all(b"\"EventStream\"\n").is_err() {
        return;
    }
    let mut lines = BufReader::new(s);
    let mut line = String::new();
    loop {
        line.clear();
        match lines.read_line(&mut line) {
            Ok(0) | Err(_) => return,
            Ok(_) => {
                let Some(i) = inner.upgrade() else { return };
                let mut st = lock(&i.state);
                let (desk, hidden, marked) = &mut *st;
                match desk.take(&line) {
                    Ok(true) => hidden.set(desk.found(marked), monotonic_ns()),
                    Ok(false) => {}
                    Err(()) => return,
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::net::UnixListener;
    use std::time::Instant;

    fn screen(c: &str) -> Source {
        Source::Monitor { connector: c.into() }
    }

    #[test]
    fn what_is_private() {
        let marked = vec!["Correio".to_string(), "org.banco.App".to_string(), " ".to_string(), "ab".to_string()];
        for (app, title) in [
            ("org.keepassxc.KeePassXC", "Senhas.kdbx"),
            ("KeePassXC", ""),
            ("com.bitwarden.desktop", "Bitwarden"),
            ("1Password", "x"),
            ("org.gnome.seahorse.Application", "x"),
            ("gcr-prompter", ""),
            ("firefox", "Meu correio — Firefox"),
            ("firefox", "CORREIO"),
            ("org.banco.App", "Extrato"),
            ("ab", "marked by its whole app name, however short"),
        ] {
            assert!(is_private(app, title, &marked), "{app} {title}");
        }
        for (app, title) in
            [("firefox", "KeePassXC: como instalar"), ("org.gnome.TextEditor", "notas"), ("", ""), ("x", "tab aberta"), ("bancoApp", "x")]
        {
            assert!(!is_private(app, title, &marked), "{app} {title}");
        }
        assert!(!is_private("", "", &[String::new()]), "nothing marks nothing");
    }

    const SPACES: &str = r#"{"WorkspacesChanged":{"workspaces":[{"id":1,"output":"DP-1","is_active":true},{"id":2,"output":"DP-1","is_active":false},{"id":3,"output":"HDMI-A-1","is_active":true},{"id":4,"output":null}]}}"#;

    fn opened(id: u64, app: &str, title: &str, space: &str) -> String {
        format!(r#"{{"WindowOpenedOrChanged":{{"window":{{"id":{id},"app_id":"{app}","title":"{title}","workspace_id":{space}}}}}}}"#)
    }

    /// Each screen with a private window on any of its workspaces, seen or not; one with no known place hides them all;
    /// nothing is said until both the windows and the workspaces were.
    #[test]
    fn where_the_private_windows_are() {
        let mut d = Desk::default();
        assert_eq!(d.found(&[]), None);
        d.take(r#"{"Ok":"Handled"}"#).unwrap();
        d.take(SPACES).unwrap();
        assert_eq!(d.found(&[]), None, "the windows were not told yet");
        d.take(r#"{"WindowsChanged":{"windows":[{"id":7,"app_id":"firefox","title":"x","workspace_id":1}]}}"#).unwrap();
        assert_eq!(d.found(&[]), Some(Found::default()));
        d.take(&opened(8, "org.keepassxc.KeePassXC", "Senhas", "2")).unwrap();
        let f = d.found(&[]).unwrap();
        assert_eq!(f.screens, BTreeMap::from([("DP-1".to_string(), "Senhas".to_string())]), "a workspace not seen now counts");
        assert!(f.windows.contains(&8) && !f.windows.contains(&7) && !f.everywhere);
        // a title that becomes private, and back
        d.take(&opened(7, "firefox", "Meu Banco", "3")).unwrap();
        assert!(d.found(&["banco".into()]).unwrap().screens.contains_key("HDMI-A-1"));
        d.take(&opened(7, "firefox", "Notícias", "3")).unwrap();
        assert!(!d.found(&["banco".into()]).unwrap().screens.contains_key("HDMI-A-1"));
        // dragged (on no workspace), on one nobody told of, on one with no screen: everywhere
        for space in ["null", "99", "4"] {
            d.take(&opened(8, "org.keepassxc.KeePassXC", "Senhas", space)).unwrap();
            assert!(d.found(&[]).unwrap().everywhere, "{space}");
        }
        d.take(r#"{"WindowClosed":{"id":8}}"#).unwrap();
        assert_eq!(d.found(&[]), Some(Found::default()));
        // what it follows and cannot read is not passed over
        for bad in
            [r#"{"WindowsChanged":{}}"#, r#"{"WindowOpenedOrChanged":{"window":{}}}"#, r#"{"WindowsChanged":{"windows":[{"title":"x"}]}}"#, "x"]
        {
            assert!(d.take(bad).is_err(), "{bad}");
        }
        assert!(Desk::default().take(&opened(1, "a", "b", "1")).is_err(), "a window before the list");
        assert_eq!(d.take(r#"{"KeyboardLayoutSwitched":{"idx":1}}"#), Ok(false));
    }

    /// A screen stays covered a moment after its window went; another is never covered for it; what is not known covers
    /// every screen and window, and never a camera or a picture.
    #[test]
    fn what_is_covered_and_for_how_long() {
        let mut h = Hidden::default();
        assert!(h.covers(&screen("DP-1"), 0) && h.covers(&Source::Window { id: 1 }, 0), "not known: covered");
        assert!(!h.covers(&Source::Camera { node: "c".into() }, 0) && !h.covers(&Source::Image { path: "/x".into() }, 0));
        let with = Found { everywhere: false, screens: BTreeMap::from([("DP-1".into(), "x".into())]), windows: BTreeSet::from([8]) };
        h.set(Some(Found::default()), 1000);
        assert!(!h.covers(&screen("DP-1"), 1000), "known: nothing private open");
        h.set(Some(with.clone()), 2000);
        assert!(h.covers(&screen("DP-1"), 2000) && !h.covers(&screen("DP-2"), 2000));
        assert!(h.covers(&Source::Area { connector: "DP-1".into(), x: 0, y: 0, width: 50, height: 50 }, 2000));
        assert!(h.covers(&Source::Window { id: 8 }, 2000) && !h.covers(&Source::Window { id: 7 }, 2000));
        h.set(Some(Found::default()), 3000);
        let after = AFTER.as_nanos() as u64;
        assert!(h.covers(&screen("DP-1"), 3000 + after - 1) && !h.covers(&screen("DP-1"), 3000 + after));
        assert!(!h.covers(&screen("DP-2"), 3000));
        h.set(Some(Found { everywhere: true, ..Found::default() }), 10 * after);
        assert!(h.covers(&screen("DP-2"), 10 * after));
        h.set(Some(Found::default()), 10 * after + 1);
        assert!(h.covers(&screen("DP-2"), 11 * after) && !h.covers(&screen("DP-2"), 11 * after + 1));
        h.set(None, 20 * after);
        assert!(h.covers(&screen("DP-2"), 30 * after), "the compositor gone: covered for as long");
    }

    fn until(what: &str, f: impl Fn() -> bool) {
        let end = Instant::now() + Duration::from_secs(5);
        while !f() {
            assert!(Instant::now() < end, "{what}");
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    /// With a compositor (a stand-in socket): covered from the moment it is turned on until it says what is open, then as
    /// it says; gone, everything is; back, as it says again. Off, nothing is; and the person's own word covers all alone.
    #[test]
    fn the_covers_follow_the_compositor_and_fail_closed() {
        let dir = cast_core::testing::path("cast-privacy");
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("niri.sock");
        let _ = std::fs::remove_file(&path);
        let l = UnixListener::bind(&path).unwrap();
        let c = Covers::default();
        let (s, s2) = (screen("DP-1"), screen("HDMI-A-1"));
        assert!(!c.covers(&s));
        c.set_now(true);
        assert!(c.covers(&s) && !c.covers(&Source::Camera { node: "c".into() }));
        c.set_now(false);
        assert!(!c.covers(&s));
        assert!(c.set_on(true, vec![], None).is_err(), "no compositor: refused");
        assert!(!c.covers(&s));
        c.set_on(true, vec![], Some(path.clone())).unwrap();
        assert!(c.covers(&s) && c.covers(&s2), "covered before its first word");
        let (mut n, _) = l.accept().unwrap();
        let say = |n: &mut UnixStream, t: &str| n.write_all(format!("{t}\n").as_bytes()).unwrap();
        say(&mut n, r#"{"Ok":"Handled"}"#);
        say(&mut n, SPACES);
        std::thread::sleep(Duration::from_millis(50));
        assert!(c.covers(&s), "the windows are not known yet");
        say(&mut n, r#"{"WindowsChanged":{"windows":[]}}"#);
        until("nothing private open", || !c.covers(&s) && !c.covers(&s2));
        say(&mut n, &opened(3, "com.bitwarden.desktop", "Cofre", "1"));
        until("its screen covered", || c.covers(&s));
        assert!(!c.covers(&s2));
        assert_eq!(c.status()["screens"], json!({"DP-1": "Cofre"}));
        say(&mut n, r#"{"WindowClosed":{"id":3}}"#);
        say(&mut n, &opened(4, "firefox", "Extrato do banco", "3"));
        std::thread::sleep(Duration::from_millis(50));
        assert!(!c.covers(&s2), "not marked");
        c.set_on(true, vec!["banco".into()], None).unwrap();
        assert!(c.covers(&s2), "marked: at once, with no word of the compositor");
        c.set_on(true, vec![], None).unwrap();
        until("a moment after, not any more", || !c.covers(&s) && !c.covers(&s2));
        drop(n);
        until("the compositor gone: covered", || c.covers(&s) && c.covers(&s2));
        let (mut n, _) = l.accept().unwrap();
        say(&mut n, SPACES);
        say(&mut n, r#"{"WindowsChanged":{"windows":[]}}"#);
        until("back", || !c.covers(&s));
        // what cannot be read is not passed over: nothing is known
        say(&mut n, r#"{"WindowsChanged":{"windows":"x"}}"#);
        until("unreadable: covered", || c.covers(&s));
        let t = Instant::now();
        c.set_on(false, vec![], None).unwrap();
        assert!(!c.covers(&s) && t.elapsed() < Duration::from_secs(2), "{:?}", t.elapsed());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
