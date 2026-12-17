//! Which window has the focus, as the compositor says it, for the window layers shown only while their window has it
//! (`Layer::only_focused`). niri says it on its IPC socket (`$NIRI_SOCKET`): its event stream tells every change of
//! focus as it happens, so nothing is asked again and again. Another compositor does not say it: such layers are then
//! refused, never drawn always (the person asked for a window to show only while it is in use).
//!
//! What is not known is "no window": a layer shown only with the focus is hidden until the compositor says its window has
//! it (the socket gone, an answer not understood): it shows nothing it should not.

use std::io::{BufRead, BufReader, Write};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::Duration;

use serde_json::Value;

/// The environment variable niri sets in its session: the path of its IPC socket.
pub const NIRI_SOCKET: &str = "NIRI_SOCKET";

/// How soon a watch whose socket went away tries it again.
const AGAIN: Duration = Duration::from_millis(500);

/// The focused window, as the watch keeps it for the compositor's ticks: 0 for none (or not known), else its id + 1.
#[derive(Clone, Debug, Default)]
pub struct Focused(Arc<AtomicU64>);

impl Focused {
    /// Whether window `id` has the focus now (as far as is known).
    pub fn is(&self, id: u64) -> bool {
        let f = self.0.load(Ordering::Acquire);
        f != 0 && f == id.wrapping_add(1)
    }

    /// The window with the focus now, if one is known to have it.
    pub fn now(&self) -> Option<u64> {
        match self.0.load(Ordering::Acquire) {
            0 => None,
            f => Some(f - 1),
        }
    }

    pub(crate) fn set(&self, id: Option<u64>) {
        self.0.store(id.map_or(0, |i| i.wrapping_add(1)), Ordering::Release);
    }
}

/// The compositor's socket that says which window has the focus, when this session has one that answers.
pub fn socket() -> Option<PathBuf> {
    let p = PathBuf::from(std::env::var_os(NIRI_SOCKET).filter(|v| !v.is_empty())?);
    UnixStream::connect(&p).is_ok().then_some(p)
}

/// Whether this session's compositor says which window has the focus.
pub fn available() -> bool {
    socket().is_some()
}

/// What one line of niri's event stream says of the focus: `Some(new)` when it changes it (`new`: the window that has
/// it, None for none), None when it says nothing of it. `now` is the window known to have it before.
pub fn focus_after(line: &str, now: Option<u64>) -> Option<Option<u64>> {
    let v: Value = serde_json::from_str(line).ok()?;
    let id = |w: &Value| w.get("id").and_then(Value::as_u64);
    if let Some(e) = v.get("WindowFocusChanged") {
        // (`null`: no window has it)
        return Some(id(e));
    }
    if let Some(list) = v.get("WindowsChanged").and_then(|e| e.get("windows")).and_then(Value::as_array) {
        return Some(list.iter().find(|w| w.get("is_focused") == Some(&Value::Bool(true))).and_then(id));
    }
    if let Some(w) = v.get("WindowOpenedOrChanged").and_then(|e| e.get("window")) {
        let focused = w.get("is_focused") == Some(&Value::Bool(true));
        return match (focused, id(w)) {
            // "if the window is focused, all other windows are no longer focused"
            (true, Some(i)) => Some(Some(i)),
            // the one that had it says it does not any more
            (false, Some(i)) if now == Some(i) => Some(None),
            _ => None,
        };
    }
    if let Some(e) = v.get("WindowClosed") {
        return (id(e).is_some() && id(e) == now).then_some(None);
    }
    None
}

/// The watch of the focus: a thread reading niri's event stream into a [`Focused`]; it connects again when the socket
/// goes away (the window then counts as not focused until the compositor says so again).
pub struct FocusWatch {
    focused: Focused,
    stop: Arc<AtomicBool>,
    stream: Arc<Mutex<Option<UnixStream>>>,
    thread: Option<JoinHandle<()>>,
}

impl FocusWatch {
    /// Watches the focus on `socket` (see [`socket`]), kept in `focused`.
    pub fn start(socket: &Path, focused: Focused) -> std::io::Result<FocusWatch> {
        let stop = Arc::new(AtomicBool::new(false));
        let stream: Arc<Mutex<Option<UnixStream>>> = Arc::default();
        let thread = {
            let (focused, stop, stream, socket) = (focused.clone(), stop.clone(), stream.clone(), socket.to_path_buf());
            std::thread::Builder::new().name("cast-focus".into()).spawn(move || watch(&socket, &focused, &stop, &stream))?
        };
        Ok(FocusWatch { focused, stop, stream, thread: Some(thread) })
    }

    /// What the compositor's ticks read.
    pub fn focused(&self) -> Focused {
        self.focused.clone()
    }
}

impl Drop for FocusWatch {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        // (the read waiting on the socket ends at once)
        if let Some(s) = self.stream.lock().unwrap_or_else(|p| p.into_inner()).as_ref() {
            let _ = s.shutdown(std::net::Shutdown::Both);
        }
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

fn watch(socket: &Path, focused: &Focused, stop: &AtomicBool, slot: &Mutex<Option<UnixStream>>) {
    while !stop.load(Ordering::Acquire) {
        if let Ok(s) = UnixStream::connect(socket) {
            if let Ok(reader) = s.try_clone() {
                *slot.lock().unwrap_or_else(|p| p.into_inner()) = Some(s);
                // (asked to stop between the check above and now: the stream just kept is shut here)
                if stop.load(Ordering::Acquire) {
                    break;
                }
                read_events(reader, focused);
                *slot.lock().unwrap_or_else(|p| p.into_inner()) = None;
            }
        }
        // gone (or never there): no window is known to have the focus until it answers again
        focused.set(None);
        let mut waited = Duration::ZERO;
        while waited < AGAIN && !stop.load(Ordering::Acquire) {
            std::thread::sleep(Duration::from_millis(50));
            waited += Duration::from_millis(50);
        }
    }
    focused.set(None);
}

/// Asks for the event stream on `s` and follows it until it ends.
fn read_events(mut s: UnixStream, focused: &Focused) {
    if s.write_all(b"\"EventStream\"\n").is_err() {
        return;
    }
    let mut lines = BufReader::new(s);
    let mut line = String::new();
    // the answer to the request first ({"Ok":"Handled"}), then one event a line
    loop {
        line.clear();
        match lines.read_line(&mut line) {
            Ok(0) | Err(_) => return,
            Ok(_) => {
                if let Some(now) = focus_after(&line, focused.now()) {
                    focused.set(now);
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

    #[test]
    fn what_each_event_says_of_the_focus() {
        assert_eq!(focus_after(r#"{"Ok":"Handled"}"#, None), None);
        assert_eq!(focus_after(r#"{"WindowFocusChanged":{"id":7}}"#, None), Some(Some(7)));
        assert_eq!(focus_after(r#"{"WindowFocusChanged":{"id":null}}"#, Some(7)), Some(None));
        let list = r#"{"WindowsChanged":{"windows":[{"id":3,"is_focused":false},{"id":9,"is_focused":true}]}}"#;
        assert_eq!(focus_after(list, None), Some(Some(9)));
        assert_eq!(focus_after(r#"{"WindowsChanged":{"windows":[{"id":3,"is_focused":false}]}}"#, Some(3)), Some(None));
        assert_eq!(focus_after(r#"{"WindowOpenedOrChanged":{"window":{"id":4,"is_focused":true}}}"#, Some(9)), Some(Some(4)));
        assert_eq!(focus_after(r#"{"WindowOpenedOrChanged":{"window":{"id":4,"is_focused":false}}}"#, Some(4)), Some(None));
        assert_eq!(focus_after(r#"{"WindowOpenedOrChanged":{"window":{"id":5,"is_focused":false}}}"#, Some(4)), None);
        assert_eq!(focus_after(r#"{"WindowClosed":{"id":4}}"#, Some(4)), Some(None));
        assert_eq!(focus_after(r#"{"WindowClosed":{"id":5}}"#, Some(4)), None);
        assert_eq!(focus_after(r#"{"WorkspaceActivated":{"id":1,"focused":true}}"#, Some(4)), None);
        assert_eq!(focus_after("not json", Some(4)), None);
        let f = Focused::default();
        assert!(!f.is(0) && f.now().is_none(), "nothing known: no window has it");
        f.set(Some(0));
        assert!(f.is(0) && !f.is(1) && f.now() == Some(0));
        f.set(None);
        assert!(!f.is(0));
    }

    /// niri as a test makes it: answers the event stream with what `script` says, a line every `gap`.
    fn fake_niri(path: &Path, script: Vec<&'static str>, gap: Duration) -> JoinHandle<()> {
        let _ = std::fs::remove_file(path);
        let l = UnixListener::bind(path).unwrap();
        std::thread::spawn(move || {
            let (mut s, _) = l.accept().unwrap();
            let mut asked = String::new();
            BufReader::new(s.try_clone().unwrap()).read_line(&mut asked).unwrap();
            assert_eq!(asked, "\"EventStream\"\n");
            s.write_all(b"{\"Ok\":\"Handled\"}\n").unwrap();
            for line in script {
                std::thread::sleep(gap);
                if s.write_all(line.as_bytes()).and_then(|_| s.write_all(b"\n")).is_err() {
                    return;
                }
            }
            std::thread::sleep(gap);
        })
    }

    fn until(what: &str, f: impl Fn() -> bool) {
        let end = Instant::now() + Duration::from_secs(5);
        while !f() {
            assert!(Instant::now() < end, "{what}");
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    /// The watch follows the compositor as it says each change, and when the compositor goes away no window counts as
    /// focused (what is not known shows nothing); dropped, it ends at once.
    #[test]
    fn the_watch_follows_the_focus_and_forgets_it_when_the_compositor_goes() {
        let dir = std::env::temp_dir().join(format!("cast-focus-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("niri.sock");
        let niri = fake_niri(
            &path,
            vec![
                r#"{"WindowsChanged":{"windows":[{"id":3,"is_focused":true},{"id":8,"is_focused":false}]}}"#,
                r#"{"WindowFocusChanged":{"id":8}}"#,
                r#"{"WindowFocusChanged":{"id":null}}"#,
                r#"{"WindowFocusChanged":{"id":3}}"#,
            ],
            Duration::from_millis(150),
        );
        let w = FocusWatch::start(&path, Focused::default()).unwrap();
        let f = w.focused();
        until("window 3 focused", || f.is(3));
        until("then 8", || f.is(8) && !f.is(3));
        until("then none", || f.now().is_none());
        until("then 3 again", || f.is(3));
        niri.join().unwrap();
        // the compositor gone: nothing is known
        until("forgotten when the compositor went", || f.now().is_none());
        let t = Instant::now();
        drop(w);
        assert!(t.elapsed() < Duration::from_secs(2), "ended at once: {:?}", t.elapsed());
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Without a compositor that says it, there is no focus to follow.
    #[test]
    fn no_socket_no_focus() {
        let dir = std::env::temp_dir().join(format!("cast-focus-none-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let w = FocusWatch::start(&dir.join("nobody.sock"), Focused::default()).unwrap();
        std::thread::sleep(Duration::from_millis(100));
        assert_eq!(w.focused().now(), None);
        drop(w);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
