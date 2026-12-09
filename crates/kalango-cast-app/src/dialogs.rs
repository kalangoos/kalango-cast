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

#[cfg(test)]
mod tests {
    use super::*;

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
