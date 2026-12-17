//! Kalango Cast's own small dialogs: a question, "About", and the window the others ([`crate::files`]) are made in. They
//! look like the consent's and "Add source"'s (the design's), never like GTK's or another system's.

use std::cell::{Cell, RefCell};
use std::rc::Rc;
use std::time::Duration;

use cast_core::tr;
use gtk::prelude::*;
use gtk::{gdk, gio, glib};

use crate::app::{on_real_press, real_press_widget, LOGO};
use crate::ui::widgets::{hbox, icon, label, line_height, spacer, vbox};

/// How long a question is on the screen before its "yes" can be pressed: a click or a key meant for what was under it
/// is never taken for an answer.
const ARMING: Duration = Duration::from_secs(1);

thread_local! {
    /// What dims the app's window while a dialog is over it.
    static SCRIM: RefCell<Option<gtk::Widget>> = const { RefCell::new(None) };
}

/// `scrim` dims the app's window while one of these dialogs is over it.
pub fn dims(scrim: &impl IsA<gtk::Widget>) {
    SCRIM.with(|s| *s.borrow_mut() = Some(scrim.clone().upcast()));
}

/// A modal window of Kalango Cast over `parent` (`width` px), with nothing in it: the panic key and the one that hides the
/// screens work in it, Esc closes it.
pub fn window(parent: Option<&gtk::Window>, title: &str, width: i32, height: i32) -> gtk::Window {
    let w = gtk::Window::builder()
        .modal(true)
        .resizable(false)
        .title(title)
        .default_width(width)
        .default_height(height)
        .css_classes(["cast-dialog", "approve-dialog"])
        .build();
    w.set_transient_for(parent);
    let no_titlebar = hbox(0);
    no_titlebar.set_visible(false);
    w.set_titlebar(Some(&no_titlebar));
    crate::panic_key::listen(&w);
    crate::privacy::listen(&w);
    let keys = gtk::EventControllerKey::new();
    keys.connect_key_pressed(|c, k, _, _| {
        let w = c.widget().and_downcast::<gtk::Window>();
        match w {
            Some(w) if k == gdk::Key::Escape => {
                w.close();
                glib::Propagation::Stop
            }
            _ => glib::Propagation::Proceed,
        }
    });
    w.add_controller(keys);
    // (over another dialog, the window is dim already, and stays so)
    if let Some(scrim) = SCRIM.with(|s| s.borrow().clone()).filter(|s| !s.is_visible()) {
        let s = scrim.clone();
        w.connect_map(move |_| s.set_visible(true));
        w.connect_unmap(move |_| scrim.set_visible(false));
    }
    w
}

/// Puts `body` in the window and shows it.
pub fn show(w: &gtk::Window, body: &gtk::Box) {
    w.set_child(Some(body));
    w.present();
    if !crate::ui::motion::reduced() {
        crate::ui::anim::Anims::new(body).fade_in(body);
    }
}

/// Closes the window. It had the keyboard: so has the one under it now (a key pressed next is that one's).
pub fn close(w: &gtk::Window) {
    let parent = w.transient_for().filter(|_| w.is_active());
    w.destroy();
    if let Some(p) = parent {
        p.present();
    }
}

/// The header: the app's logo, `title`, and (when it is closed by it) a button at the end.
pub fn header(title: &str, close: Option<&gtk::Button>) -> gtk::Box {
    let head = hbox(12);
    head.add_css_class("approve-head");
    let logo = match gdk::Texture::from_bytes(&glib::Bytes::from_static(LOGO)) {
        Ok(t) => gtk::Image::from_paintable(Some(&t)),
        Err(_) => gtk::Image::new(),
    };
    logo.set_pixel_size(36);
    head.append(&logo);
    let t = label(title, &["approve-title"]);
    line_height(&t, 18);
    t.set_valign(gtk::Align::Center);
    head.append(&t);
    head.append(&spacer());
    if let Some(b) = close {
        head.append(b);
    }
    head
}

pub fn line() -> gtk::Box {
    let l = hbox(0);
    l.add_css_class("approve-line");
    l
}

/// The header's close button.
pub fn close_button(w: &gtk::Window) -> gtk::Button {
    let b = gtk::Button::builder().css_classes(["toolbtn"]).valign(gtk::Align::Center).tooltip_text(tr("Close")).build();
    b.set_child(Some(&icon("close", 28, &["muted-fg"])));
    let w = w.downgrade();
    b.connect_clicked(move |_| {
        if let Some(w) = w.upgrade() {
            w.close();
        }
    });
    b
}

/// A question of two answers.
pub struct Question<'a> {
    pub title: &'a str,
    pub detail: &'a str,
    pub no: &'a str,
    pub yes: &'a str,
}

/// Asks over `parent`: true only for a "yes" pressed by the person (a click, or Space or Enter on it: never through the
/// accessibility bus), once the question was on the screen a second. Esc, Enter as it comes, closing it, and `over`
/// cancelled are a no.
pub async fn ask(parent: &gtk::Window, q: Question<'_>, over: &gio::Cancellable) -> bool {
    let (w, rx) = question(parent, &q);
    let end = glib::spawn_future_local({
        let (w, gone) = (w.clone(), over.future());
        async move {
            gone.await;
            w.close();
        }
    });
    let yes = rx.recv().await.unwrap_or(false);
    end.abort();
    close(&w);
    yes
}

/// The question on the screen, and where its answer comes.
fn question(parent: &gtk::Window, q: &Question<'_>) -> (gtk::Window, async_channel::Receiver<bool>) {
    let w = window(Some(parent), q.title, 480, -1);
    let root = vbox(0);
    root.append(&header(q.title, None));
    root.append(&line());
    let body = vbox(0);
    body.add_css_class("approve-body");
    let detail = gtk::Label::builder()
        .label(q.detail)
        .use_markup(false)
        .wrap(true)
        .wrap_mode(gtk::pango::WrapMode::WordChar)
        .attributes(&crate::ui::widgets::no_hyphens())
        .max_width_chars(1)
        .hexpand(true)
        .xalign(0.0)
        .css_classes(["t13", "text2"])
        .build();
    body.append(&detail);
    root.append(&body);
    root.append(&line());
    let foot = hbox(8);
    foot.add_css_class("approve-foot");
    let keys = label(tr("Tab moves · Esc says no"), &["t11", "dim"]);
    keys.set_valign(gtk::Align::Center);
    foot.append(&keys);
    foot.append(&spacer());
    let no = gtk::Button::builder().label(q.no).css_classes(["add-cancel"]).build();
    let yes = real_press_widget(q.yes, tr("Press it with the mouse, or with Space on the keyboard"), "allow-now", None);
    yes.set_sensitive(false);
    foot.append(&no);
    foot.append(&yes);
    root.append(&foot);

    let (tx, rx) = async_channel::bounded::<bool>(1);
    {
        let tx = tx.clone();
        no.connect_clicked(move |_| {
            let _ = tx.try_send(false);
        });
    }
    {
        let (tx, y) = (tx.clone(), yes.downgrade());
        on_real_press(&yes, move || {
            if y.upgrade().is_some_and(|y| y.is_sensitive()) {
                let _ = tx.try_send(true);
            }
        });
    }
    w.connect_close_request(move |_| {
        let _ = tx.try_send(false);
        glib::Propagation::Stop
    });
    glib::timeout_add_local_once(ARMING, move || yes.set_sensitive(true));
    show(&w, &root);
    no.grab_focus();
    (w, rx)
}

/// "Sobre o Kalango Cast": the name, the version, the licence and where the code is.
pub fn about(parent: &gtk::Window) {
    let w = window(Some(parent), tr("About Kalango Cast"), 440, -1);
    let root = vbox(0);
    root.append(&header(tr("Kalango Cast"), Some(&close_button(&w))));
    root.append(&line());
    let body = vbox(10);
    body.add_css_class("approve-body");
    let what = label(tr("Screen recording and streaming studio of KalangoOS."), &["t13", "text2"]);
    what.set_wrap(true);
    body.append(&what);
    let grid = gtk::Grid::builder().row_spacing(6).column_spacing(16).build();
    let rows = [(tr("Version"), env!("CARGO_PKG_VERSION")), (tr("Licence"), env!("CARGO_PKG_LICENSE")), (tr("Code"), env!("CARGO_PKG_REPOSITORY"))];
    for (i, (k, v)) in rows.into_iter().enumerate() {
        grid.attach(&label(k, &["t12", "muted"]), 0, i as i32, 1, 1);
        let v = label(v, &["t12", "medium"]);
        v.set_selectable(true);
        v.set_can_focus(false);
        grid.attach(&v, 1, i as i32, 1, 1);
    }
    body.append(&grid);
    root.append(&body);
    // (closing gives the keyboard back to the window under it)
    let closed = Rc::new(Cell::new(false));
    w.connect_close_request(move |w| {
        if !closed.replace(true) {
            close(w);
        }
        glib::Propagation::Stop
    });
    show(&w, &root);
}

/// What showing a folder is asked for.
#[derive(Clone, Debug, PartialEq)]
pub enum Reveal {
    /// The folder itself.
    Folder(std::path::PathBuf),
    /// The folder a file is in (the file picked out where the file manager can).
    FileIn(std::path::PathBuf),
}

impl Reveal {
    /// The folder that is shown.
    fn folder(&self) -> std::path::PathBuf {
        match self {
            Reveal::Folder(p) => p.clone(),
            Reveal::FileIn(p) => p.parent().map_or_else(|| p.clone(), std::path::Path::to_path_buf),
        }
    }
}

/// A program tried after the desktop's portal: its name (looked for on the PATH) and what goes before the folder.
#[derive(Clone, Copy, Debug)]
struct Opener {
    program: &'static str,
    before: &'static [&'static str],
}

/// After the portal, in order: `gio open`, then `xdg-open`.
const OPENERS: [Opener; 2] = [Opener { program: "gio", before: &["open"] }, Opener { program: "xdg-open", before: &[] }];

/// How long an opener is waited for: one still running by then is showing the folder (some stay until it is closed).
const OPENER_WAIT: Duration = Duration::from_secs(8);

/// Shows `what` in the person's file manager: by the desktop's portal (GTK's file launcher); else `gio open`, else
/// `xdg-open` (off the GTK thread); when none could, a message over `parent` says where it is, with "Copy path". Never
/// silent; the person dismissing the portal's own choice is their answer (nothing else is tried).
pub fn reveal(parent: &gtk::Window, what: Reveal) {
    let file = gio::File::for_path(match &what {
        Reveal::Folder(p) | Reveal::FileIn(p) => p,
    });
    let launcher = gtk::FileLauncher::new(Some(&file));
    let weak = parent.downgrade();
    let asked = what.clone();
    let done = move |r: Result<(), glib::Error>| {
        let Err(e) = r else { return };
        if e.matches(gtk::DialogError::Dismissed) || e.matches(gtk::DialogError::Cancelled) || e.matches(gio::IOErrorEnum::Cancelled) {
            return;
        }
        let portal = cast_core::trf("the portal: {why}", &[("why", portal_words(&e))]);
        let folder = asked.folder();
        let (tx, rx) = async_channel::bounded(1);
        std::thread::spawn(move || {
            let _ = tx.send_blocking(open_with(&OPENERS, std::ffi::OsStr::new(""), &folder, OPENER_WAIT));
        });
        let (weak, asked) = (weak.clone(), asked.clone());
        glib::spawn_future_local(async move {
            if let Ok(Err(tried)) = rx.recv().await {
                if let Some(parent) = weak.upgrade() {
                    could_not_open(&parent, &asked, &format!("{portal}; {tried}"));
                }
            }
        });
    };
    match what {
        Reveal::FileIn(_) => launcher.open_containing_folder(Some(parent), gio::Cancellable::NONE, done),
        Reveal::Folder(_) => launcher.launch(Some(parent), gio::Cancellable::NONE, done),
    }
}

/// Why the desktop's portal did not open the folder, in the person's words: its own message is the D-Bus's, in English
/// ("The name org.freedesktop.FileManager1 was not provided by any .service files").
fn portal_words(e: &glib::Error) -> String {
    use gio::IOErrorEnum as Io;
    let dbus = e.domain() == gio::DBusError::domain() || e.matches(Io::DbusError) || e.message().starts_with("GDBus.Error:");
    if dbus {
        return tr("no file manager answered").to_string();
    }
    let code = [
        (Io::NotFound, libc::ENOENT),
        (Io::PermissionDenied, libc::EACCES),
        (Io::NotDirectory, libc::ENOTDIR),
        (Io::TimedOut, libc::ETIMEDOUT),
        (Io::NoSpace, libc::ENOSPC),
    ]
    .into_iter()
    .find(|(k, _)| e.matches(*k));
    match code {
        Some((_, code)) => cast_core::text::os_error(code),
        None => tr("it could not open it").to_string(),
    }
}

/// Runs each of `openers` on `folder` until one does (`dir`, when not empty, is where they are looked for instead of the
/// PATH: the tests' own): one that ends well, or is still running after `wait`, did. Otherwise what each said.
fn open_with(openers: &[Opener], dir: &std::ffi::OsStr, folder: &std::path::Path, wait: Duration) -> Result<(), String> {
    use std::process::Stdio;
    let mut said = Vec::new();
    for o in openers {
        let program = if dir.is_empty() { std::path::PathBuf::from(o.program) } else { std::path::Path::new(dir).join(o.program) };
        let mut cmd = std::process::Command::new(&program);
        cmd.args(o.before).arg(folder).stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null());
        let mut child = match cast_core::fork::spawn(crate::captions::closing_inherited(&mut cmd)) {
            Ok(c) => c,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                said.push(format!("{}: {}", o.program, tr("not installed")));
                continue;
            }
            Err(e) => {
                said.push(format!("{}: {}", o.program, cast_core::text::humane(&e.to_string())));
                continue;
            }
        };
        let end = std::time::Instant::now() + wait;
        loop {
            match child.try_wait() {
                Ok(Some(st)) if st.success() => return Ok(()),
                Ok(Some(st)) => {
                    said.push(format!("{}: {}", o.program, ended(st)));
                    break;
                }
                Ok(None) if std::time::Instant::now() < end => std::thread::sleep(Duration::from_millis(20)),
                // still running: it is showing the folder (it is reaped when it ends)
                Ok(None) => {
                    std::thread::spawn(move || child.wait());
                    return Ok(());
                }
                Err(e) => {
                    said.push(format!("{}: {}", o.program, cast_core::text::humane(&e.to_string())));
                    break;
                }
            }
        }
    }
    Err(said.join("; "))
}

/// How a program ended, in the person's words ("ended with code 4"), not the system's.
fn ended(st: std::process::ExitStatus) -> String {
    use std::os::unix::process::ExitStatusExt as _;
    match (st.code(), st.signal()) {
        (Some(code), _) => cast_core::trf("ended with code {code}", &[("code", code.to_string())]),
        (None, Some(signal)) => cast_core::trf("stopped by signal {signal}", &[("signal", signal.to_string())]),
        (None, None) => st.to_string(),
    }
}

/// Says over `parent` that nothing could show `what` (`why`), where it is, and offers to copy its path.
fn could_not_open(parent: &gtk::Window, what: &Reveal, why: &str) {
    let path = match what {
        Reveal::Folder(p) | Reveal::FileIn(p) => p.display().to_string(),
    };
    let w = window(Some(parent), tr("The folder could not be opened"), 520, -1);
    w.set_widget_name("reveal-failed");
    let root = vbox(0);
    root.append(&header(tr("The folder could not be opened"), Some(&close_button(&w))));
    root.append(&line());
    let body = vbox(10);
    body.add_css_class("approve-body");
    // a folder: its path; a file shown in its folder: the file's (its folder, and which one it is)
    let why = [("why", cast_core::text::escape_unsafe(why))];
    let said = match what {
        Reveal::Folder(_) => {
            cast_core::trf("Nothing here could open it (the desktop's portal, gio and xdg-open were tried: {why}). It is here:", &why)
        }
        Reveal::FileIn(_) => {
            cast_core::trf("Nothing here could open its folder (the desktop's portal, gio and xdg-open were tried: {why}). The file is here:", &why)
        }
    };
    let text = label(&said, &["t12", "text2"]);
    text.set_widget_name("reveal-why");
    text.set_wrap(true);
    text.set_xalign(0.0);
    body.append(&text);
    let place = label(&path, &["t12", "medium", "mono"]);
    place.set_widget_name("reveal-path");
    place.set_selectable(true);
    place.set_wrap(true);
    place.set_wrap_mode(gtk::pango::WrapMode::WordChar);
    place.set_xalign(0.0);
    body.append(&place);
    let actions = hbox(8);
    actions.set_halign(gtk::Align::End);
    let copy = gtk::Button::builder().label(tr("Copy path")).css_classes(["after-btn", "primary"]).name("reveal-copy").build();
    {
        let path = path.clone();
        copy.connect_clicked(move |b| {
            b.clipboard().set_text(&path);
            b.set_label(tr("Path copied"));
        });
    }
    let close_b = gtk::Button::builder().label(tr("Close")).css_classes(["after-btn"]).build();
    {
        let w = w.downgrade();
        close_b.connect_clicked(move |_| {
            if let Some(w) = w.upgrade() {
                w.close();
            }
        });
    }
    actions.append(&close_b);
    actions.append(&copy);
    body.append(&actions);
    root.append(&body);
    let closed = Rc::new(Cell::new(false));
    w.connect_close_request(move |w| {
        if !closed.replace(true) {
            close(w);
        }
        glib::Propagation::Stop
    });
    show(&w, &root);
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Showing a folder falls back in order (gio, then xdg-open) and says what each did: one that is not there, or ends
    /// badly, is passed over; one that ends well, or keeps running (it shows the folder), stops it there; none of them
    /// is an error with every reason.
    #[test]
    fn showing_a_folder_tries_each_way_in_turn_and_says_why_none_did() {
        let dir = cast_core::testing::path("reveal-openers");
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let log = dir.join("log");
        let script = |name: &str, body: &str| {
            use std::os::unix::fs::PermissionsExt as _;
            let p = dir.join(name);
            std::fs::write(&p, format!("#!/bin/sh\necho \"{name} $*\" >> '{}'\n{body}\n", log.display())).unwrap();
            std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o755)).unwrap();
        };
        let folder = std::path::Path::new("/some/where");
        let tried = |o: &[Opener]| {
            let _ = std::fs::remove_file(&log);
            let r = open_with(o, dir.as_os_str(), folder, Duration::from_millis(300));
            (r, std::fs::read_to_string(&log).unwrap_or_default())
        };
        let gio = Opener { program: "gio", before: &["open"] };
        let xdg = Opener { program: "xdg-open", before: &[] };
        // none installed: both said
        let (r, ran) = tried(&[gio, xdg]);
        let why = r.unwrap_err();
        assert!(why.contains("gio") && why.contains("xdg-open") && ran.is_empty(), "{why}");
        // gio fails, xdg-open shows it
        script("gio", "exit 4");
        script("xdg-open", "exit 0");
        let (r, ran) = tried(&[gio, xdg]);
        assert_eq!(r, Ok(()));
        assert_eq!(ran, "gio open /some/where\nxdg-open /some/where\n");
        // gio shows it: xdg-open is never run
        script("gio", "exit 0");
        let (r, ran) = tried(&[gio, xdg]);
        assert_eq!((r, ran.as_str()), (Ok(()), "gio open /some/where\n"));
        // one that stays (the file manager itself): shown
        script("gio", "sleep 2");
        let (r, ran) = tried(&[gio, xdg]);
        assert_eq!((r, ran.as_str()), (Ok(()), "gio open /some/where\n"));
        // both fail: each reason
        script("gio", "exit 4");
        script("xdg-open", "exit 3");
        let why = tried(&[gio, xdg]).0.unwrap_err();
        let code = |c: &str| cast_core::trf("ended with code {code}", &[("code", c.to_string())]);
        assert_eq!(why, format!("gio: {}; xdg-open: {}", code("4"), code("3")), "in the person's words, not the system's");
        // killed: the signal
        script("gio", "kill -9 $$");
        script("xdg-open", "exit 2");
        let why = tried(&[gio, xdg]).0.unwrap_err();
        assert!(why.starts_with(&format!("gio: {}", cast_core::trf("stopped by signal {signal}", &[("signal", "9".to_string())]))), "{why}");
        assert_eq!(Reveal::FileIn("/a/b/c.mp4".into()).folder(), std::path::PathBuf::from("/a/b"));
        assert_eq!(Reveal::Folder("/a/b".into()).folder(), std::path::PathBuf::from("/a/b"));
    }

    /// Why the portal did not open it is said in the person's words, never the D-Bus's English (R-sem-ingles: "The name
    /// org.freedesktop.FileManager1 was not provided by any .service files").
    #[test]
    fn the_portals_failure_is_said_in_the_persons_words() {
        let english =
            "GDBus.Error:org.freedesktop.DBus.Error.ServiceUnknown: The name org.freedesktop.FileManager1 was not provided by any .service files";
        for e in [glib::Error::new(gio::DBusError::ServiceUnknown, english), glib::Error::new(gio::IOErrorEnum::DbusError, english)] {
            assert_eq!(portal_words(&e), tr("no file manager answered"));
        }
        let gone = glib::Error::new(gio::IOErrorEnum::NotFound, "No such file or directory");
        assert_eq!(portal_words(&gone), cast_core::text::os_error(libc::ENOENT));
        let other = glib::Error::new(gio::IOErrorEnum::Failed, "Operation failed for some English reason");
        assert_eq!(portal_words(&other), tr("it could not open it"));
        for e in [gone, other] {
            assert!(!portal_words(&e).contains(e.message()), "{}", e.message());
        }
    }

    /// Every place that shows a folder goes through [`reveal`] (its fallbacks and its message): GTK's launcher is used
    /// nowhere else, so none fails without a word.
    #[test]
    fn every_folder_is_shown_through_reveal() {
        let src = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
        let mut stray = Vec::new();
        for e in std::fs::read_dir(&src).unwrap().flatten() {
            let p = e.path();
            if p.extension().is_none_or(|x| x != "rs") || p.file_name().is_some_and(|n| n == "dialogs.rs") {
                continue;
            }
            let text = std::fs::read_to_string(&p).unwrap();
            for (i, l) in text.lines().enumerate() {
                if l.contains("FileLauncher") || l.contains("launch_default_for_uri") || l.contains("open_containing_folder") {
                    stray.push(format!("{}:{}", p.display(), i + 1));
                }
            }
        }
        assert!(stray.is_empty(), "{stray:?}");
    }

    /// [`nothing_could_open_it_says_where_it_is`] on every run of the tests, on a private display.
    #[test]
    fn nothing_could_open_it_on_a_private_display() {
        crate::on_private_display("dialogs::tests::nothing_could_open_it_says_where_it_is");
    }

    /// When nothing could show the folder, the message says where it is and copies its path: a file shown in its
    /// folder is named as the file (its path says the folder too), a folder as the folder.
    #[test]
    #[ignore = "needs a display (Xvfb)"]
    fn nothing_could_open_it_says_where_it_is() {
        crate::on_gtk(|| {
            let parent = gtk::Window::new();
            let shown = |what: Reveal| {
                could_not_open(&parent, &what, "gio: not installed");
                gtk::Window::list_toplevels()
                    .into_iter()
                    .filter_map(|w| w.downcast::<gtk::Window>().ok())
                    .find(|w| w.widget_name() == "reveal-failed")
                    .unwrap()
            };
            let named = |w: &gtk::Window, name: &str| {
                let mut all = vec![w.child().unwrap()];
                while let Some(x) = all.pop() {
                    if x.widget_name() == name {
                        return x;
                    }
                    let mut c = x.first_child();
                    while let Some(x) = c {
                        c = x.next_sibling();
                        all.push(x);
                    }
                }
                panic!("no {name}")
            };
            let label_of = |w: &gtk::Window, name: &str| named(w, name).downcast::<gtk::Label>().unwrap().label().to_string();
            // a folder: its path, said as the folder
            let w = shown(Reveal::Folder("/videos".into()));
            assert_eq!(label_of(&w, "reveal-path"), "/videos");
            let why = [("why", "gio: not installed".to_string())];
            assert_eq!(
                label_of(&w, "reveal-why"),
                cast_core::trf("Nothing here could open it (the desktop's portal, gio and xdg-open were tried: {why}). It is here:", &why)
            );
            close(&w);
            // a file in its folder: the file's path, said as the file
            let w = shown(Reveal::FileIn("/videos/aula 1.mp4".into()));
            assert_eq!(
                label_of(&w, "reveal-why"),
                cast_core::trf(
                    "Nothing here could open its folder (the desktop's portal, gio and xdg-open were tried: {why}). The file is here:",
                    &why
                )
            );
            let mut all = vec![w.child().unwrap()];
            let (mut place, mut copy) = (None, None);
            while let Some(x) = all.pop() {
                match x.widget_name().as_str() {
                    "reveal-path" => place = x.downcast_ref::<gtk::Label>().cloned(),
                    "reveal-copy" => copy = x.downcast_ref::<gtk::Button>().cloned(),
                    _ => {}
                }
                let mut c = x.first_child();
                while let Some(x) = c {
                    c = x.next_sibling();
                    all.push(x);
                }
            }
            assert_eq!(place.unwrap().label(), "/videos/aula 1.mp4");
            let copy = copy.unwrap();
            copy.emit_clicked();
            let p = copy.clone();
            let text = glib::MainContext::default().block_on(async move { p.clipboard().read_text_future().await });
            assert_eq!(text.ok().flatten().as_deref(), Some("/videos/aula 1.mp4"));
            close(&w);
        });
    }

    fn spin(ms: u64) {
        let end = std::time::Instant::now() + Duration::from_millis(ms);
        while std::time::Instant::now() < end {
            while glib::MainContext::default().iteration(false) {}
            std::thread::sleep(Duration::from_millis(2));
        }
    }

    /// What says yes is not a button (nothing for the accessibility bus to press) and is off at first; "no", closing it
    /// and its end are a no.
    #[test]
    #[ignore = "needs a display (Xvfb)"]
    fn a_question_is_no_unless_the_person_says_yes() {
        crate::on_gtk(|| {
            let parent = gtk::Window::new();
            let q = || Question { title: "Pair?", detail: "\"<b>x</b>\"", no: "Don't", yes: "Pair" };
            let (w, rx) = question(&parent, &q());
            let mut yes = None;
            let mut no = None;
            let mut all = vec![w.child().unwrap()];
            while let Some(x) = all.pop() {
                if x.has_css_class("allow-now") {
                    yes = Some(x.clone());
                }
                if let Some(b) = x.downcast_ref::<gtk::Button>() {
                    no = Some(b.clone());
                }
                let mut c = x.first_child();
                while let Some(x) = c {
                    c = x.next_sibling();
                    all.push(x);
                }
            }
            let (yes, no) = (yes.unwrap(), no.unwrap());
            assert!(!yes.is::<gtk::Button>() && !yes.is_sensitive());
            spin(1200);
            assert!(yes.is_sensitive());
            assert!(!yes.activate(), "nothing to press from outside");
            assert!(rx.try_recv().is_err());
            no.emit_clicked();
            assert_eq!(rx.try_recv(), Ok(false));
            close(&w);
            let (w, rx) = question(&parent, &q());
            w.close();
            assert_eq!(rx.try_recv(), Ok(false));
            close(&w);
            // over while it is asked
            let over = gio::Cancellable::new();
            let o2 = over.clone();
            glib::timeout_add_local_once(Duration::from_millis(50), move || o2.cancel());
            let p = parent.clone();
            let yes = glib::MainContext::default().block_on(async move { ask(&p, q(), &over).await });
            assert!(!yes);
        });
    }
}
