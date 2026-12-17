//! Hiding what is private in what is recorded (the engine does it: `cast_engine::privacy`): the person's choice and the
//! windows they marked, kept in a private file and told to the service each time it is there; Ctrl+Shift+H, which covers
//! every screen at once and shows them again; and what is covered, said in the banner and in the Director's history.
//!
//! The private windows can be covered only where the compositor says which are open (KalangoOS's): elsewhere the choice is
//! not shown, and why is. Ctrl+Shift+H works anywhere.

use std::cell::RefCell;
use std::path::PathBuf;
use std::rc::Rc;

use cast_core::{tr, trf};
use gtk::glib;
use gtk::prelude::*;
use serde_json::{json, Value};

use crate::planned::wrap;
use crate::ui::widgets::{hbox, icon, label, vbox};

/// The most windows marked, and the longest name (the service's bounds: `cast_engine::privacy`).
const MAX_MARKED: usize = 64;
const MAX_TEXT: usize = 120;
/// The shortest words a title is told by.
const MIN_TEXT: usize = 3;

/// The person's choice, as kept.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Choice {
    pub on: bool,
    /// The windows marked: an app's name, or words of a title.
    pub marked: Vec<String>,
}

impl Choice {
    fn from_json(v: &Value) -> Choice {
        let mut c = Choice { on: v["on"] == json!(true), marked: Vec::new() };
        for t in v["marked"].as_array().into_iter().flatten().filter_map(Value::as_str) {
            c.mark(t);
        }
        c
    }

    fn to_json(&self) -> Value {
        json!({"on": self.on, "marked": self.marked})
    }

    /// Marks a window by `text`; whether it is one more.
    fn mark(&mut self, text: &str) -> bool {
        let t = cast_core::text::escape_unsafe(text.trim());
        let fits = (MIN_TEXT..=MAX_TEXT).contains(&t.chars().count()) && self.marked.len() < MAX_MARKED;
        if !fits || self.marked.iter().any(|m| m.to_lowercase() == t.to_lowercase()) {
            return false;
        }
        self.marked.push(t);
        true
    }
}

fn path() -> PathBuf {
    glib::user_config_dir().join("kalango").join("cast").join("janelas-privadas.json")
}

/// What is covered, as the service last said.
#[derive(Clone, Debug, Default, PartialEq)]
struct Status {
    /// Whether the private windows can be covered here (None: not said yet).
    available: Option<bool>,
    on: bool,
    now: bool,
    known: bool,
    everywhere: bool,
    /// The screens covered, and the window each is covered for.
    screens: Vec<(String, String)>,
}

impl Status {
    fn read(v: &Value) -> Status {
        let yes = |k: &str| v[k] == json!(true);
        let screens = v["screens"].as_object().into_iter().flatten();
        Status {
            available: v["available"].as_bool(),
            on: yes("on"),
            now: yes("now"),
            known: yes("known"),
            everywhere: yes("everywhere"),
            screens: screens.map(|(k, w)| (k.clone(), cast_core::text::escape_unsafe(w.as_str().unwrap_or("")))).collect(),
        }
    }

    /// What the banner says of it (None: nothing is covered).
    fn said(&self) -> Option<String> {
        if self.now {
            return Some(tr("The screens are hidden in what is recorded. Ctrl+Shift+H shows them again.").to_string());
        }
        if !self.on {
            return None;
        }
        if !self.known {
            return Some(tr("The screens are hidden in what is recorded: the compositor is not saying which windows are open.").to_string());
        }
        if self.everywhere {
            return Some(tr("The screens are hidden in what is recorded: where a private window is cannot be told.").to_string());
        }
        let (screen, window) = self.screens.first()?;
        Some(trf(
            "The screen {screen} is hidden in what is recorded while “{window}” is open on it.",
            &[("screen", screen.clone()), ("window", window.chars().take(60).collect())],
        ))
    }
}

/// Sends the service a call.
pub type Send = dyn Fn(&str, Value) -> Result<(), String>;

/// The app's way to the service and the window.
pub struct Hooks {
    /// Sends the service a call (on the connection it takes these from).
    pub send: Box<Send>,
    /// What the banner says (None: nothing any more).
    pub say: Box<dyn Fn(Option<String>)>,
    /// The windows open: their app and title.
    pub windows: Box<dyn Fn() -> Vec<(String, String)>>,
}

#[derive(Default)]
struct State {
    choice: Option<Choice>,
    status: Status,
    /// The person covered the screens (told to the service again when it comes back).
    now: bool,
    said: Option<String>,
    /// Why what was asked is not done (None: it is, or nothing was asked).
    refusal: Option<String>,
    hooks: Option<Rc<Hooks>>,
    watchers: Vec<Rc<dyn Fn()>>,
}

thread_local! {
    static STATE: RefCell<State> = RefCell::new(State::default());
    /// When Ctrl+Shift+H was last pressed, in any of the app's windows.
    static PRESSED: std::cell::Cell<Option<std::time::Instant>> = const { std::cell::Cell::new(None) };
}

fn with<T>(f: impl FnOnce(&mut State) -> T) -> T {
    STATE.with(|s| f(&mut s.borrow_mut()))
}

pub fn set_hooks(h: Hooks) {
    with(|s| s.hooks = Some(Rc::new(h)));
}

/// The person's choice (read from its file the first time).
pub fn choice() -> Choice {
    with(|s| {
        s.choice
            .get_or_insert_with(|| {
                let v = crate::kept::read(&path(), 64 << 10).and_then(|b| serde_json::from_slice::<Value>(&b).ok());
                v.map(|v| Choice::from_json(&v)).unwrap_or_default()
            })
            .clone()
    })
}

/// Changes the choice: kept, and told to the service.
fn change(f: impl FnOnce(&mut Choice)) {
    let before = choice();
    let mut c = before.clone();
    f(&mut c);
    if c == before {
        return;
    }
    with(|s| s.choice = Some(c.clone()));
    let body = c.to_json().to_string();
    std::thread::spawn(move || {
        if let Err(e) = crate::kept::write(&path(), body.as_bytes()) {
            crate::say!("kalango-cast-app: {}", trf("The settings could not be kept: {why}", &[("why", e.to_string())]));
        }
    });
    tell_choice();
    changed();
}

/// Tells the service the choice; why it could not be told, if it could not.
fn tell_choice() {
    let c = choice();
    if let Err(why) = send("privacy.set", json!({"on": c.on, "marked": c.marked})) {
        refused(&why);
    }
}

fn send(method: &str, params: Value) -> Result<(), String> {
    let h = with(|s| s.hooks.clone()).ok_or_else(|| tr("not connected to the service").to_string())?;
    (h.send)(method, params)
}

fn say(text: Option<String>) {
    let h = with(|s| {
        if s.said == text {
            return None;
        }
        s.said = text.clone();
        s.hooks.clone()
    });
    if let Some(h) = h {
        (h.say)(text);
    }
}

fn changed() {
    let all = with(|s| s.watchers.clone());
    for f in all {
        f();
    }
}

/// The service is there (or back): what the person chose, and the screens they covered.
pub fn connected() {
    if with(|s| s.now) {
        if let Err(why) = send("privacy.now", json!({"on": true})) {
            refused(&why);
        }
    }
    if choice().on {
        tell_choice();
    }
    // (whether it can be done here at all: what the Director's page shows)
    let _ = send("privacy.status", json!({}));
}

/// Once a second, while something is recorded or previewed: what is covered now.
pub fn poll() {
    let (now, available) = with(|s| (s.now, s.status.available));
    if now || (choice().on && available != Some(false)) {
        let _ = send("privacy.status", json!({}));
    }
}

/// What the service answered: what is covered (said), or why it is not.
pub fn answered(r: Result<Value, String>) {
    let new = match r {
        Ok(v) => Status::read(&v),
        Err(why) => return refused(&why),
    };
    let old = with(|s| std::mem::replace(&mut s.status, new.clone()));
    for (screen, window) in new.screens.iter().filter(|(s, _)| !old.screens.iter().any(|(o, _)| o == s)) {
        let window = window.chars().take(60).collect();
        // done alone: said where what was done alone is (and in the history)
        crate::director::done_alone(trf(
            "Hid the screen {screen}: “{window}” is open on it (shown again when it closes)",
            &[("screen", screen.clone()), ("window", window)],
        ));
    }
    // (what was asked and is not done stays said until it is)
    let undone = (choice().on && !new.on) || (with(|s| s.now) && !new.now);
    let refusal = with(|s| {
        if !undone {
            s.refusal = None;
        }
        s.refusal.clone()
    });
    say(new.said().or(refusal));
    if old.available != new.available || old.on != new.on {
        changed();
    }
}

/// What was asked was not done: said, whatever it was (nothing is thought hidden that is not).
fn refused(why: &str) {
    if with(|s| s.now) || choice().on {
        let text = trf("Nothing is being hidden: {why}", &[("why", why.to_string())]);
        with(|s| s.refusal = Some(text.clone()));
        say(Some(text));
    }
}

/// Whether something of what is recorded is covered now, as the service last said.
pub fn covering() -> bool {
    with(|s| s.status.said().is_some())
}

/// Whether the person has covered the screens.
pub fn hidden_now() -> bool {
    with(|s| s.now)
}

/// Covers every screen in what is recorded, or shows them again; why it could not be.
pub fn hide_now(on: bool) -> Result<(), String> {
    with(|s| s.now = on);
    let sent = send("privacy.now", json!({"on": on}));
    if let Err(why) = &sent {
        refused(why);
    }
    sent
}

/// Ctrl+Shift+H in `window` (its dialogs too): only a press of its own (a key held down is one press, also when a
/// dialog that closes leaves it to the window under it).
pub fn listen(window: &impl IsA<gtk::Widget>) {
    let keys = gtk::EventControllerKey::builder().propagation_phase(gtk::PropagationPhase::Capture).build();
    keys.connect_key_pressed(move |_, k, _, state| {
        if !crate::panic_key::is_combo(k, gtk::gdk::Key::h, state) {
            return glib::Propagation::Proceed;
        }
        let now = std::time::Instant::now();
        let fresh = PRESSED.with(|last| {
            let fresh = crate::panic_key::counts(last, now, std::time::Duration::from_millis(600));
            last.set(Some(now));
            fresh
        });
        if fresh {
            let _ = hide_now(!hidden_now());
        }
        glib::Propagation::Stop
    });
    window.add_controller(keys);
}

/// The Director's permission "Hide private windows and passwords", with the windows marked; where it cannot be, why.
pub fn permission() -> gtk::Box {
    let root = vbox(0);
    let sw = gtk::Switch::builder().valign(gtk::Align::Center).css_classes(["toggle30"]).name("dir-private").build();
    let row = crate::planned::permission_row(tr("Hide private windows and passwords"), tr("their screen is hidden while they are open"), Some(&sw));
    root.append(&row);
    let marked = gtk::MenuButton::builder().css_classes(["flat", "private-marked"]).halign(gtk::Align::Start).build();
    let marked_text = label("", &["t11", "accent-fg"]);
    marked.set_child(Some(&marked_text));
    // (from the button's left edge to the right: centred on it, at the page's left, the list stood out over the rail)
    let pop = gtk::Popover::builder().halign(gtk::Align::Start).build();
    marked.set_popover(Some(&pop));
    root.append(&marked);
    let why = wrap(
        tr("Hiding private windows needs a compositor that says which windows are open (KalangoOS's); this session's does not. Ctrl+Shift+H hides every screen at once."),
        &["t11", "muted"],
    );
    root.append(&why);
    let list = vbox(4);
    list.set_size_request(320, -1);
    pop.set_child(Some(&list));
    {
        let list = list.clone();
        pop.connect_show(move |_| fill_marked(&list));
    }
    // (moved by the page itself: not the person's choice)
    let syncing = Rc::new(std::cell::Cell::new(false));
    {
        let syncing = syncing.clone();
        sw.connect_active_notify(move |sw| {
            if !syncing.get() {
                let on = sw.is_active();
                change(|c| c.on = on);
            }
        });
    }
    let show: Rc<dyn Fn()> = {
        let (row, sw, marked, marked_text, why, root2) =
            (row.clone(), sw.clone(), marked.clone(), marked_text.clone(), why.clone(), root.downgrade());
        Rc::new(move || {
            if root2.upgrade().is_none() {
                return;
            }
            let available = with(|s| s.status.available);
            row.set_visible(available == Some(true));
            marked.set_visible(available == Some(true));
            why.set_visible(available == Some(false));
            let c = choice();
            syncing.set(true);
            sw.set_active(c.on);
            syncing.set(false);
            marked_text.set_label(&match c.marked.len() {
                0 => tr("Password managers · mark other windows…").to_string(),
                1 => tr("Password managers and 1 window you marked…").to_string(),
                n => trf("Password managers and {n} windows you marked…", &[("n", n.to_string())]),
            });
            if list.is_mapped() {
                fill_marked(&list);
            }
        })
    };
    show();
    with(|s| s.watchers.push(show));
    root
}

/// The windows marked, the ones open to mark, and a box to mark one by name.
fn fill_marked(list: &gtk::Box) {
    while let Some(c) = list.first_child() {
        list.remove(&c);
    }
    let c = choice();
    list.append(&wrap(
        tr("While a password manager, or a window marked here, is open on a screen (on any workspace of it), that screen is hidden in what is recorded."),
        &["t11", "muted"],
    ));
    for m in &c.marked {
        let r = hbox(8);
        let t = label(m, &["t12"]);
        t.set_hexpand(true);
        t.set_xalign(0.0);
        t.set_ellipsize(gtk::pango::EllipsizeMode::End);
        r.append(&t);
        let gone = gtk::Button::builder().css_classes(["flat"]).tooltip_text(tr("Remove")).build();
        gone.set_child(Some(&icon("close", 12, &["text2"])));
        let name = m.clone();
        gone.connect_clicked(move |_| change(|c| c.marked.retain(|x| *x != name)));
        r.append(&gone);
        list.append(&r);
    }
    let entry = gtk::Entry::builder().placeholder_text(tr("An app's name, or words of a title")).max_length(MAX_TEXT as i32).build();
    entry.connect_activate(|e| {
        let text = e.text();
        change(|c| {
            c.mark(&text);
        });
    });
    list.append(&entry);
    let open = with(|s| s.hooks.clone()).map(|h| (h.windows)()).unwrap_or_default();
    let mut apps: Vec<String> = open.into_iter().map(|(app, _)| app).filter(|a| a.chars().count() >= MIN_TEXT && !c.marked.contains(a)).collect();
    apps.sort();
    apps.dedup();
    if !apps.is_empty() {
        list.append(&label(tr("Open now:"), &["t11", "muted"]));
        let chips =
            gtk::FlowBox::builder().selection_mode(gtk::SelectionMode::None).column_spacing(6).row_spacing(6).max_children_per_line(3).build();
        for a in apps.into_iter().take(9) {
            let b = gtk::Button::builder().label(cast_core::text::escape_unsafe(&a)).css_classes(["first-chip", "after-chip"]).build();
            b.connect_clicked(move |_| {
                change(|c| {
                    c.mark(&a);
                })
            });
            chips.insert(&b, -1);
        }
        list.append(&chips);
    }
}

pub const CSS: &str = r#"
menubutton.private-marked > button { padding: 0; min-height: 18px; background: transparent; border: none; box-shadow: none; }
"#;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_choice_is_read_back_bounded() {
        let mut c = Choice::default();
        assert!(c.mark(" Correio ") && c.mark("org.banco.App"));
        assert!(!c.mark("correio") && !c.mark("ab") && !c.mark("") && !c.mark(&"x".repeat(200)), "twice, too short, too long");
        c.on = true;
        assert_eq!(Choice::from_json(&c.to_json()), c);
        assert_eq!(c.marked, ["Correio", "org.banco.App"]);
        for bad in [json!({}), json!([]), json!({"on": "sim", "marked": "x"}), json!({"marked": [1, null, "a"]})] {
            assert_eq!(Choice::from_json(&bad), Choice::default(), "{bad}");
        }
        let many: Vec<String> = (0..200).map(|i| format!("janela {i}")).collect();
        assert_eq!(Choice::from_json(&json!({"marked": many})).marked.len(), MAX_MARKED);
    }

    #[test]
    fn what_is_covered_is_said_and_why() {
        let st = |v: Value| Status::read(&v).said();
        assert_eq!(st(json!({"available": true, "on": false, "now": false, "known": true, "screens": {}})), None);
        assert_eq!(st(json!({"on": true, "known": true, "screens": {}})), None, "on, and nothing private open");
        assert!(st(json!({"on": false, "now": true})).unwrap().contains("Ctrl+Shift+H"));
        assert!(st(json!({"on": true, "known": false})).is_some(), "not known: covered, and said");
        assert!(st(json!({"on": true, "known": true, "everywhere": true})).is_some());
        let s = st(json!({"on": true, "known": true, "screens": {"DP-1": "Senhas"}})).unwrap();
        assert!(s.contains("DP-1") && s.contains("Senhas"), "{s}");
        assert_eq!(st(json!({"on": false, "known": true, "screens": {"DP-1": "x"}})), None);
    }

    /// The service gone and back: what the person chose is told again; what it refuses is said, never taken as hidden.
    #[test]
    fn the_service_is_told_again_and_its_refusal_is_said() {
        let sent: Rc<RefCell<Vec<(String, Value)>>> = Rc::default();
        let told: Rc<RefCell<Vec<Option<String>>>> = Rc::default();
        with(|s| *s = State { choice: Some(Choice { on: true, marked: vec!["Correio".into()] }), ..State::default() });
        let (s2, t2) = (sent.clone(), told.clone());
        set_hooks(Hooks {
            send: Box::new(move |m, v| {
                s2.borrow_mut().push((m.to_string(), v));
                Ok(())
            }),
            say: Box::new(move |t| t2.borrow_mut().push(t)),
            windows: Box::new(Vec::new),
        });
        connected();
        assert_eq!(sent.borrow()[0], ("privacy.set".to_string(), json!({"on": true, "marked": ["Correio"]})));
        assert_eq!(sent.borrow()[1].0, "privacy.status");
        answered(Err("sem compositor".into()));
        assert!(told.borrow()[0].as_ref().unwrap().contains("sem compositor"));
        answered(Ok(json!({"available": false, "on": false, "now": false, "known": true, "screens": {}})));
        assert_eq!(told.borrow().len(), 1, "still said: what was asked is not done");
        sent.borrow_mut().clear();
        poll();
        assert!(sent.borrow().is_empty(), "nothing to ask again and again");
        hide_now(true).unwrap();
        answered(Ok(json!({"available": true, "on": true, "now": true, "known": true, "screens": {}})));
        assert!(told.borrow()[1].as_ref().unwrap().contains("Ctrl+Shift+H"));
        sent.borrow_mut().clear();
        connected();
        assert_eq!(sent.borrow()[0], ("privacy.now".to_string(), json!({"on": true})), "still hidden after the service came back");
        hide_now(false).unwrap();
        answered(Ok(json!({"available": true, "on": true, "now": false, "known": true, "screens": {}})));
        assert_eq!(*told.borrow().last().unwrap(), None);
        with(|s| *s = State::default());
    }
}
