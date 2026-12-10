//! "Controle (atalhos, celular, código)" (page "34 · Kalango Cast"). The shortcuts are the app's own, installed on the
//! window here: recording, the live (the Streaming page's button), the scenes, the marker, the pause, the replay, the
//! microphone and the panic key (`panic_key`); global ones (with a game in full screen) need the compositor's bindings.
//! Each is a key of the window, never a GTK action of the window or the application: those are on the session bus, where
//! any program could start a live with one. The configuration as code is real: the Studio's choices export to a small `.kalcast.toml` and
//! import back, checked strictly. The obs-websocket 5 server is here (see `obsws`, and the README), and the phone's control
//! page (see `phone`).

use std::cell::RefCell;
use std::path::PathBuf;
use std::rc::Rc;

use cast_core::{tr, trf};
use gtk::glib;
use gtk::prelude::*;

use crate::model::Profile;
use crate::ui::widgets::{hbox, icon, label, line_height, spacer, vbox};

/// What a `.kalcast.toml` holds: the choices the Studio makes.
#[derive(Clone, Debug, PartialEq)]
pub struct Choices {
    pub profile: Profile,
    pub desktop_audio: bool,
    pub mic: bool,
    pub cursor: bool,
    pub folder: PathBuf,
}

fn profile_key(p: Profile) -> &'static str {
    match p {
        Profile::Gamer => "gamer",
        Profile::Work => "trabalho",
        Profile::Podcast => "podcast",
        Profile::Custom => "personalizado",
    }
}

fn quote(s: &str) -> String {
    format!("\"{}\"", s.replace('\\', "\\\\").replace('"', "\\\""))
}

/// The file's text.
pub fn to_toml(c: &Choices) -> String {
    let p = c.profile.preset();
    format!(
        "# Kalango Cast · configuração do Estúdio\n\n[perfil]\ntipo = {}\n# {} quadros/s · {} kbit/s (definidos pelo perfil)\n\n[som]\ncomputador = {}\nmicrofone = {}\n\n[captura]\ncursor = {}\n\n[saida.gravacao]\nformato = \"fmp4\"\npasta = {}\n",
        quote(profile_key(c.profile)),
        p.fps,
        p.bitrate_kbps,
        c.desktop_audio,
        c.mic,
        c.cursor,
        quote(&c.folder.to_string_lossy()),
    )
}

#[derive(Clone, Debug, PartialEq)]
enum TomlValue {
    Text(String),
    Bool(bool),
}

fn parse_value(v: &str) -> Option<TomlValue> {
    match v {
        "true" => return Some(TomlValue::Bool(true)),
        "false" => return Some(TomlValue::Bool(false)),
        _ => {}
    }
    let inner = v.strip_prefix('"')?.strip_suffix('"')?;
    let mut out = String::new();
    let mut chars = inner.chars();
    while let Some(c) = chars.next() {
        match c {
            '\\' => match chars.next()? {
                '\\' => out.push('\\'),
                '"' => out.push('"'),
                _ => return None,
            },
            '"' => return None,
            c => out.push(c),
        }
    }
    Some(TomlValue::Text(out))
}

/// Reads a `.kalcast.toml` strictly: every key known, every value of its type; what is missing keeps `base`.
pub fn from_toml(text: &str, base: &Choices) -> Result<Choices, String> {
    let mut c = base.clone();
    let mut section = String::new();
    for (n, raw) in text.lines().enumerate() {
        let line = raw.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let bad = |why: &str| trf("Line {n}: {why}", &[("n", (n + 1).to_string()), ("why", why.to_string())]);
        if let Some(s) = line.strip_prefix('[').and_then(|l| l.strip_suffix(']')) {
            section = s.trim().to_string();
            continue;
        }
        let (k, v) = line.split_once('=').ok_or_else(|| bad(tr("expected key = value")))?;
        let value = parse_value(v.trim()).ok_or_else(|| bad(tr("the value is not text in quotes, true or false")))?;
        match (section.as_str(), k.trim(), value) {
            ("perfil", "tipo", TomlValue::Text(t)) => {
                c.profile = match t.as_str() {
                    "gamer" => Profile::Gamer,
                    "trabalho" => Profile::Work,
                    "podcast" => Profile::Podcast,
                    _ => return Err(bad(tr("the profile is gamer, trabalho or podcast"))),
                }
            }
            ("som", "computador", TomlValue::Bool(b)) => c.desktop_audio = b,
            ("som", "microfone", TomlValue::Bool(b)) => c.mic = b,
            ("captura", "cursor", TomlValue::Bool(b)) => c.cursor = b,
            ("saida.gravacao", "formato", TomlValue::Text(t)) if t == "fmp4" => {}
            ("saida.gravacao", "pasta", TomlValue::Text(t)) => {
                let p = PathBuf::from(&t);
                if !p.is_absolute() {
                    return Err(bad(tr("the folder must be a full path")));
                }
                c.folder = plain_path(&p);
            }
            _ => return Err(bad(tr("unknown key, or a value of the wrong kind"))),
        }
    }
    Ok(c)
}

/// An absolute path as it reads without `.` and `..` (`/home/a/Videos/../../../tmp` is `/tmp`): what is shown and kept is
/// where it leads, never a path that only looks like it is in the person's folder.
fn plain_path(p: &std::path::Path) -> PathBuf {
    use std::path::Component;
    let mut out = PathBuf::from("/");
    for c in p.components() {
        match c {
            Component::Normal(n) => out.push(n),
            Component::ParentDir => {
                out.pop();
            }
            Component::RootDir | Component::CurDir | Component::Prefix(_) => {}
        }
    }
    out
}

/// Reads the `.kalcast.toml` at `path` strictly ([`from_toml`]; a configuration is small: over 64 kB is not one); what
/// it leaves out keeps `base`. The Control page's import and the first use's are this one.
pub fn read_file(path: &std::path::Path, base: &Choices) -> Result<Choices, String> {
    let text = match std::fs::metadata(path) {
        Ok(m) if m.len() <= 64 * 1024 => std::fs::read_to_string(path).map_err(|e| cast_core::text::humane(&e.to_string())),
        Ok(_) => Err(tr("the file is too big for a configuration").into()),
        Err(e) => Err(cast_core::text::humane(&e.to_string())),
    };
    text.and_then(|t| from_toml(&t, base))
}

/// [`read_file`] as an import does it: a folder the recording would refuse (not the person's, not there) is not taken,
/// said at once (as "Choose folder…" says it), and the Studio keeps `base`'s; the rest is imported. The choices, and what
/// to tell the person.
pub fn import_choices(path: &std::path::Path, base: &Choices) -> Result<(Choices, String), String> {
    let mut c = read_file(path, base)?;
    if c.folder != base.folder {
        if let Err(why) = crate::app::check_folder(&c.folder) {
            c.folder = base.folder.clone();
            let said = trf(
                "Imported, but not its folder: {why} The Studio keeps saving in {dir}.",
                &[("why", why), ("dir", crate::app::tilde(&base.folder))],
            );
            return Ok((c, said));
        }
    }
    Ok((c, tr("Imported: the Studio now uses these choices.").to_string()))
}

/// The Studio's controls a configuration reads and sets (the Control page's and the first use's import alike).
pub struct ChoiceWidgets<'a> {
    pub profiles: &'a [(Profile, gtk::ToggleButton)],
    pub desktop: &'a gtk::Switch,
    pub mic: &'a gtk::Switch,
    pub cursor: &'a gtk::CheckButton,
    pub folder: &'a Rc<RefCell<PathBuf>>,
    pub folder_label: &'a gtk::Label,
}

impl ChoiceWidgets<'_> {
    pub fn choices(&self) -> Choices {
        Choices {
            profile: self.profiles.iter().find(|(_, b)| b.is_active()).map(|(p, _)| *p).unwrap_or(Profile::Work),
            desktop_audio: self.desktop.is_active(),
            mic: self.mic.is_active(),
            cursor: self.cursor.is_active(),
            folder: self.folder.borrow().clone(),
        }
    }

    pub fn apply(&self, c: &Choices) {
        if let Some((_, b)) = self.profiles.iter().find(|(p, _)| *p == c.profile) {
            b.set_active(true);
        }
        self.desktop.set_active(c.desktop_audio);
        self.mic.set_active(c.mic);
        self.cursor.set_active(c.cursor);
        *self.folder.borrow_mut() = c.folder.clone();
        self.folder_label.set_label(&crate::app::tilde(&c.folder));
    }
}

/// A shortcut as drawn: its text, then its keys (19 px caps, 4 apart) at the right, rows 45 px apart.
fn kbd_row(text: &str, keys: &[&str]) -> gtk::Box {
    let r = hbox(8);
    r.add_css_class("ctl-row");
    let l = label(text, &["t12", "text2"]);
    line_height(&l, 15);
    l.set_hexpand(true);
    r.append(&l);
    let caps = hbox(4);
    caps.set_valign(gtk::Align::Center);
    for k in keys {
        caps.append(&label(k, &["kbd"]));
    }
    r.append(&caps);
    r
}

/// A section's caps title: 12 px tall, 19 px under the header's line (as drawn).
fn section(text: &str) -> gtk::Label {
    let l = label(&text.to_uppercase(), &["t11", "semibold", "muted", "caps"]);
    line_height(&l, 12);
    l.set_margin_top(3);
    l
}

fn wrap(text: &str, classes: &[&str]) -> gtk::Label {
    let l = label(text, classes);
    l.set_wrap(true);
    l.set_max_width_chars(1);
    l.set_hexpand(true);
    l
}

/// The Studio's controls the page reads and drives.
pub struct Studio {
    pub window: gtk::ApplicationWindow,
    pub record: gtk::Button,
    /// The Studio's flag (marks the moment).
    pub flag: gtk::Button,
    /// The Studio's pause button.
    pub pause: gtk::Button,
    /// Where the obs-websocket server sends what the studio must do (the app answers).
    pub obs_ask: async_channel::Sender<crate::obsws::Ask>,
    /// Where the phone's control page sends what the studio must do (the app answers).
    pub phone_ask: async_channel::Sender<crate::phone::Ask>,
    pub mic: gtk::Switch,
    pub desktop: gtk::Switch,
    pub cursor: gtk::CheckButton,
    pub profiles: Vec<(Profile, gtk::ToggleButton)>,
    /// The Studio's scenes column (Alt+1…9 picks a scene as a click on its row does).
    pub scenes: gtk::Box,
    pub folder: Rc<RefCell<PathBuf>>,
    pub folder_label: gtk::Label,
    /// The replay card's button: F9 presses it (the same word as clicking it, in the card and the banner).
    pub replay: crate::iso::ReplayControls,
    /// Whether the press being handled is the person's own: Record's shortcut says so (a key, never the accessibility bus).
    pub hand: Hand,
    /// The list of the programs allowed for longer.
    pub grants: GrantsPanel,
    /// The Streaming page's "Go live" / "End live".
    pub live: gtk::Button,
}

/// Whether the click being handled is the person's own (a real click or key on Record, or its shortcut): true only
/// while [`Hand::click`] runs the click, decided from that very event (see [`by_hand_release`], [`by_hand_key`],
/// [`by_hand_shortcut`]); nothing persists past it (security review: a flag set by a press could outlive it).
#[derive(Clone, Default)]
pub struct Hand(Rc<std::cell::Cell<bool>>);

impl Hand {
    /// Runs `click` as the person's own: true for [`Hand::take`] during it, false right after, whatever happened.
    pub fn click(&self, click: impl FnOnce()) {
        self.0.set(true);
        click();
        self.0.set(false);
    }

    /// Whether the click being handled is the person's own, taken once.
    pub fn take(&self) -> bool {
        self.0.replace(false)
    }
}

/// The modifiers that make a press not a plain one (Shift, Control, Alt, Super, Hyper, Meta).
fn modified(state: gtk::gdk::ModifierType) -> bool {
    use gtk::gdk::ModifierType as M;
    state.intersects(M::SHIFT_MASK | M::CONTROL_MASK | M::ALT_MASK | M::SUPER_MASK | M::HYPER_MASK | M::META_MASK)
}

/// Whether a pointer release on Record is the person's own click: one press, a real event (not one made by the
/// accessibility bus), released on the button, no modifier held, and the window active.
pub fn by_hand_release(presses: i32, real: bool, inside: bool, state: gtk::gdk::ModifierType, active: bool) -> bool {
    presses == 1 && real && inside && !modified(state) && active
}

/// Whether a key on Record is the person's own press of it: Space, Return or the keypad's Enter, a real event, no
/// modifier, and the window active.
pub fn by_hand_key(key: gtk::gdk::Key, real: bool, state: gtk::gdk::ModifierType, active: bool) -> bool {
    use gtk::gdk::Key;
    matches!(key, Key::space | Key::Return | Key::KP_Enter) && real && !modified(state) && active
}

/// Whether a key is the person's own Ctrl+Shift+R (exactly those modifiers), a real event, with the window active.
pub fn by_hand_shortcut(key: gtk::gdk::Key, real: bool, state: gtk::gdk::ModifierType, active: bool) -> bool {
    use gtk::gdk::ModifierType as M;
    let mods = state & (M::SHIFT_MASK | M::CONTROL_MASK | M::ALT_MASK | M::SUPER_MASK | M::HYPER_MASK | M::META_MASK);
    matches!(key.to_lower(), gtk::gdk::Key::r) && real && mods == (M::SHIFT_MASK | M::CONTROL_MASK) && active
}

/// Whether a key press is the person's own Ctrl+Shift+L: a real event, exactly those modifiers, the window active.
pub fn by_hand_live(key: gtk::gdk::Key, real: bool, state: gtk::gdk::ModifierType, active: bool) -> bool {
    crate::panic_key::is_combo(key, gtk::gdk::Key::l, state) && real && active
}

/// The programs the person allowed to record without asking for longer than one request, on the Control page: what
/// each is, for how long and what it may capture, and "Remove" (at once, by the service).
#[derive(Clone)]
pub struct GrantsPanel {
    pub root: gtk::Box,
    list: gtk::Box,
    note: gtk::Label,
}

impl Default for GrantsPanel {
    fn default() -> Self {
        Self::new()
    }
}

impl GrantsPanel {
    pub fn new() -> Self {
        let root = vbox(6);
        root.add_css_class("perf-panel");
        let list = vbox(0);
        root.append(&list);
        let note = wrap(
            tr("None. Choose \"This session\" or \"Always for this app\" in a recording request to allow it without asking."),
            &["t11", "muted"],
        );
        root.append(&note);
        GrantsPanel { root, list, note }
    }

    /// Shows `grants` (or why they could not be had: `problem`), each with "Remove" calling `remove` with its key.
    pub fn show(&self, grants: &[crate::model::GrantRow], problem: Option<&str>, remove: impl Fn(String) + Clone + 'static) {
        while let Some(c) = self.list.first_child() {
            self.list.remove(&c);
        }
        for g in grants {
            let r = hbox(8);
            r.add_css_class("ctl-row");
            let text = vbox(2);
            text.set_hexpand(true);
            let who = if g.window {
                tr("Kalango Cast (this window)").to_string()
            } else if g.levels {
                tr("Kalango Cast's sound meters").to_string()
            } else {
                trf("{path} · process {pid}", &[("path", g.path.clone()), ("pid", g.pid.map(|p| p.to_string()).unwrap_or_default())])
            };
            let name = label(&who, &["t12", "semibold"]);
            name.set_ellipsize(gtk::pango::EllipsizeMode::Middle);
            name.set_xalign(0.0);
            text.append(&name);
            let how = match (g.scope.as_str(), g.window, g.levels) {
                ("always", _, true) => tr("Always, to show the sound levels (nothing is recorded)"),
                (_, _, true) => tr("This session, to show the sound levels (nothing is recorded)"),
                ("always", _, _) => tr("Always, for recordings started here by hand"),
                (_, true, _) => tr("This session, for recordings started here by hand"),
                _ => tr("This session, while that process runs"),
            };
            let what = match (g.mic, g.sound) {
                (true, true) => tr("microphone and computer sound"),
                (true, false) => tr("microphone, no computer sound"),
                (false, true) => tr("computer sound, no microphone"),
                (false, false) => tr("no microphone, no computer sound"),
            };
            // (the programs and files whose sound it may capture too, by name)
            let others = match g.others.is_empty() {
                true => String::new(),
                false => {
                    let names = g.others.iter().map(|o| cast_core::text::escape_unsafe(o).to_string()).collect::<Vec<_>>().join(", ");
                    format!(" · {}", trf("and the sound of {names}", &[("names", names)]))
                }
            };
            let sub = label(&format!("{how} · {what}{others}"), &["t11", "muted"]);
            sub.set_xalign(0.0);
            sub.set_wrap(true);
            text.append(&sub);
            r.append(&text);
            let b = gtk::Button::builder().label(tr("Remove")).css_classes(["after-btn"]).valign(gtk::Align::Center).build();
            let (remove, key) = (remove.clone(), g.key.clone());
            b.connect_clicked(move |_| remove(key.clone()));
            r.append(&b);
            self.list.append(&r);
        }
        match problem {
            Some(why) => self.note.set_label(&trf("The list could not be had: {why}", &[("why", why.to_string())])),
            None => {
                self.note.set_label(tr("None. Choose \"This session\" or \"Always for this app\" in a recording request to allow it without asking."))
            }
        }
        self.note.set_visible(grants.is_empty() || problem.is_some());
    }

    /// Each row's "Remove" (for the tests), and whether the note (none, or why the list is missing) is shown.
    #[cfg(test)]
    pub fn shown(&self) -> (Vec<gtk::Button>, bool) {
        let mut buttons = Vec::new();
        let mut c = self.list.first_child();
        while let Some(row) = c {
            if let Some(b) = row.last_child().and_then(|w| w.downcast::<gtk::Button>().ok()) {
                buttons.push(b);
            }
            c = row.next_sibling();
        }
        (buttons, self.note.is_visible())
    }
}

impl Studio {
    fn widgets(&self) -> ChoiceWidgets<'_> {
        ChoiceWidgets {
            profiles: &self.profiles,
            desktop: &self.desktop,
            mic: &self.mic,
            cursor: &self.cursor,
            folder: &self.folder,
            folder_label: &self.folder_label,
        }
    }

    fn choices(&self) -> Choices {
        self.widgets().choices()
    }

    fn apply(&self, c: &Choices) {
        self.widgets().apply(c)
    }
}

/// F9: the replay card's button, pressed (round 36: F9 saved a clip and said nothing; now it says what the button says,
/// in the card and in the banner). While recording (the flag is on), and not while a clip is being asked (the button is
/// off then). Whether the key was taken.
fn replay_key(flag: &gtk::Button, replay: &crate::iso::ReplayControls) -> bool {
    let recording = flag.is_sensitive();
    if recording && replay.button.is_sensitive() {
        replay.button.emit_clicked();
    }
    recording
}

/// Installs the app's shortcuts on the window.
fn install_shortcuts(st: &Rc<Studio>) {
    let ctl = gtk::ShortcutController::new();
    ctl.set_scope(gtk::ShortcutScope::Global);
    let add = |trigger: &str, f: Box<dyn Fn() -> bool>| {
        let action = gtk::CallbackAction::new(move |_, _| if f() { glib::Propagation::Stop } else { glib::Propagation::Proceed });
        if let Some(t) = gtk::ShortcutTrigger::parse_string(trigger) {
            ctl.add_shortcut(gtk::Shortcut::new(Some(t), Some(action)));
        }
    };
    {
        // Ctrl+Shift+R: decided from its own key event (a real one, exactly those modifiers, the window active), and the
        // click it makes is the person's own only while it runs
        let keys = gtk::EventControllerKey::builder().propagation_phase(gtk::PropagationPhase::Capture).build();
        let st2 = st.clone();
        keys.connect_key_pressed(move |c, k, _, state| {
            if !matches!(k.to_lower(), gtk::gdk::Key::r) || !state.contains(gtk::gdk::ModifierType::CONTROL_MASK | gtk::gdk::ModifierType::SHIFT_MASK)
            {
                return glib::Propagation::Proceed;
            }
            if !st2.record.is_sensitive() {
                return glib::Propagation::Proceed;
            }
            let hand = by_hand_shortcut(k, c.current_event().is_some(), state, st2.window.is_active());
            if hand {
                st2.hand.click(|| st2.record.emit_clicked());
            } else {
                st2.record.emit_clicked();
            }
            glib::Propagation::Stop
        });
        st.window.add_controller(keys);
    }
    {
        let st = st.clone();
        add(
            "<Control><Shift>m",
            Box::new(move || {
                let ok = st.mic.is_sensitive();
                if ok {
                    st.mic.set_active(!st.mic.is_active());
                }
                ok
            }),
        );
    }
    {
        // M marks the moment (a text field keeps its own M: shortcuts run after the focused widget)
        let st = st.clone();
        add(
            "m",
            Box::new(move || {
                let ok = st.flag.is_sensitive();
                if ok {
                    st.flag.emit_clicked();
                }
                ok
            }),
        );
    }
    {
        // P pauses or resumes
        let st = st.clone();
        add(
            "p",
            Box::new(move || {
                let ok = st.pause.is_sensitive();
                if ok {
                    st.pause.emit_clicked();
                }
                ok
            }),
        );
    }
    {
        // F9 saves the replay buffer as a clip (while recording)
        let st = st.clone();
        add("F9", Box::new(move || replay_key(&st.flag, &st.replay)));
    }
    {
        // Ctrl+Shift+L goes live or ends it (the Streaming page's button, with its destinations): the screen goes out of
        // this computer, so only for the person's own key (a real event, exactly those modifiers, the window active), and
        // once for a key held down
        let keys = gtk::EventControllerKey::builder().propagation_phase(gtk::PropagationPhase::Capture).build();
        let (live, window, seen) = (st.live.clone(), st.window.clone(), std::cell::Cell::new(None));
        keys.connect_key_pressed(move |c, k, _, state| {
            if !crate::panic_key::is_combo(k, gtk::gdk::Key::l, state) {
                return glib::Propagation::Proceed;
            }
            let now = std::time::Instant::now();
            // (each repeat of a key held down counts as the last press: only a new press, a second later, is another)
            let fresh = crate::panic_key::counts(&seen, now, std::time::Duration::from_secs(1));
            seen.set(Some(now));
            if fresh && by_hand_live(k, c.current_event().is_some(), state, window.is_active()) && live.is_sensitive() {
                live.emit_clicked();
            }
            glib::Propagation::Stop
        });
        st.window.add_controller(keys);
    }
    // Ctrl+Shift+P, the panic key
    crate::panic_key::listen(&st.window);
    // Ctrl+Shift+H hides every screen in what is recorded, or shows them again
    crate::privacy::listen(&st.window);
    // Alt+1…9: the collection's scene n, as a click on its row (before recording, the one that goes on the air;
    // while recording scenes, the next one)
    for i in 0..9u32 {
        let st = st.clone();
        add(
            &format!("<Alt>{}", i + 1),
            Box::new(move || {
                let mut row = st.scenes.first_child();
                for _ in 0..i {
                    row = row.and_then(|r| r.next_sibling());
                }
                match row.and_then(|r| r.downcast::<gtk::ToggleButton>().ok()) {
                    Some(b) if b.is_sensitive() => {
                        b.emit_clicked();
                        true
                    }
                    _ => false,
                }
            }),
        );
    }
    st.window.add_controller(ctl);
}

/// The page.
pub fn page(st: Studio) -> gtk::Box {
    let st = Rc::new(st);
    install_shortcuts(&st);
    let root = vbox(0);
    root.add_css_class("after-page");
    let head = hbox(8);
    head.add_css_class("after-head");
    let titles = vbox(3);
    titles.set_valign(gtk::Align::Center);
    let title = label(tr("Control"), &["t16", "semibold"]);
    line_height(&title, 19);
    titles.append(&title);
    titles.append(&crate::ui::widgets::subtitle(tr("Shortcuts, control by the phone, compatibility and configuration as code")));
    head.append(&titles);
    root.append(&head);
    let line = hbox(0);
    line.add_css_class("hline");
    root.append(&line);

    let body = hbox(16);
    body.add_css_class("perf-body");
    body.set_vexpand(true);
    // shortcuts
    let left = vbox(8);
    left.set_size_request(560, -1);
    left.set_hexpand(false);
    left.append(&section(tr("Shortcuts (in Kalango Cast's window)")));
    let list = vbox(0);
    list.add_css_class("perf-panel");
    list.add_css_class("ctl-list");
    list.set_size_request(-1, 470);
    list.append(&kbd_row(tr("Start / stop recording"), &["Ctrl", "Shift", "R"]));
    list.append(&kbd_row(tr("Start / end live (with the recording)"), &["Ctrl", "Shift", "L"]));
    list.append(&kbd_row(tr("Go to scene 1–9"), &["Alt", "1", "…", "9"]));
    list.append(&kbd_row(tr("Mark the moment (while recording)"), &["M"]));
    list.append(&kbd_row(tr("Pause / resume (while recording)"), &["P"]));
    list.append(&kbd_row(tr("Save the replay (last 2 min, while recording)"), &["F9"]));
    list.append(&kbd_row(tr("Microphone on / off (before recording)"), &["Ctrl", "Shift", "M"]));
    list.append(&kbd_row(tr("Panic: safe scene + mute (the scene is chosen in Settings)"), &["Ctrl", "Shift", "P"]));
    list.append(&kbd_row(tr("Hide the screens in what is recorded now (again: show them)"), &["Ctrl", "Shift", "H"]));
    list.append(&kbd_row(tr("Search or ask the Director"), &["Ctrl", "K"]));
    left.append(&list);
    left.append(&wrap(
        tr("With a game in full screen the shortcuts must be the compositor's (niri binds): that integration comes with the system's."),
        &["t11", "muted"],
    ));
    // what records without asking: the programs allowed for longer, removable at once
    left.append(&section(tr("Allowed to record without asking")));
    // (asked of the service again whenever the page is shown: the window does it)
    left.append(&st.grants.root);
    body.append(&left);

    // phone, compatibility, code
    let right = vbox(8);
    right.set_hexpand(true);
    right.append(&section(tr("Control by the phone")));
    right.append(&phone_panel(st.phone_ask.clone()));
    let compat = section(tr("Compatibility"));
    compat.set_margin_top(8);
    right.append(&compat);
    right.append(&obs_panel(st.obs_ask.clone()));
    let as_code = section(tr("Configuration as code"));
    as_code.set_margin_top(8);
    right.append(&as_code);
    let code = vbox(8);
    code.add_css_class("perf-panel");
    code.add_css_class("ctl-code-panel");
    code.set_vexpand(true);
    let cbar = hbox(8);
    let file_l = label(tr("The Studio's choices · kalango-cast.kalcast.toml"), &["t12", "semibold"]);
    cbar.append(&file_l);
    cbar.append(&spacer());
    let btn = |text: &str, ic: &'static str, primary: bool| {
        let r = hbox(6);
        r.append(&icon(ic, 14, &[if primary { "on-accent" } else { "text2" }]));
        r.append(&label(text, &["t12", "medium"]));
        let b = gtk::Button::builder().child(&r).css_classes(["after-btn"]).build();
        if primary {
            b.add_css_class("primary");
        }
        b
    };
    let import = btn(tr("Import"), "download", false);
    let export = btn(tr("Export"), "share", true);
    cbar.append(&import);
    cbar.append(&export);
    code.append(&cbar);
    let view = gtk::TextView::builder().editable(false).monospace(true).wrap_mode(gtk::WrapMode::None).css_classes(["ctl-code"]).build();
    let scroll = gtk::ScrolledWindow::builder().child(&view).vexpand(true).build();
    code.append(&scroll);
    let msg = label("", &["t11", "muted"]);
    code.append(&msg);
    right.append(&code);
    body.append(&right);
    root.append(&body);
    crate::ui::widgets::reflow(&body, 1300, vec![(left.clone().upcast(), 560)]);

    let refresh = {
        let (st, view) = (st.clone(), view.clone());
        move || view.buffer().set_text(&to_toml(&st.choices()))
    };
    let refresh = Rc::new(refresh);
    {
        let refresh = refresh.clone();
        root.connect_map(move |_| refresh());
    }
    // the text follows the Studio's choices
    for (_, b) in &st.profiles {
        let refresh = refresh.clone();
        b.connect_toggled(move |_| refresh());
    }
    for sw in [&st.mic, &st.desktop] {
        let refresh = refresh.clone();
        sw.connect_active_notify(move |_| refresh());
    }
    {
        let refresh = refresh.clone();
        st.cursor.connect_toggled(move |_| refresh());
    }
    {
        let (st, msg) = (st.clone(), msg.clone());
        export.connect_clicked(move |_| {
            let ask = crate::files::Ask {
                title: tr("Export the configuration").into(),
                pick: crate::files::Pick::Save("kalango-cast.kalcast.toml".into()),
                kind: Some(crate::files::configurations()),
                folder: None,
            };
            let (text, msg) = (to_toml(&st.choices()), msg.clone());
            crate::files::choose(Some(st.window.upcast_ref()), ask, move |path| {
                msg.set_label(&match std::fs::write(&path, &text) {
                    Ok(()) => trf("Saved in {path}.", &[("path", cast_core::text::escape_unsafe(&path.display().to_string()))]),
                    Err(e) => trf("Could not save: {why}", &[("why", cast_core::text::humane(&e.to_string()))]),
                });
            });
        });
    }
    {
        let (st, msg, refresh) = (st.clone(), msg.clone(), refresh.clone());
        import.connect_clicked(move |_| {
            let ask = crate::files::Ask {
                title: tr("Import a configuration").into(),
                pick: crate::files::Pick::Open,
                kind: Some(crate::files::configurations()),
                folder: None,
            };
            let (st2, msg, refresh) = (st.clone(), msg.clone(), refresh.clone());
            crate::files::choose(Some(st.window.upcast_ref()), ask, move |path| match import_choices(&path, &st2.choices()) {
                Ok((c, said)) => {
                    st2.apply(&c);
                    refresh();
                    msg.set_label(&cast_core::text::escape_unsafe(&said));
                }
                Err(e) => msg.set_label(&trf("Not imported: {why}", &[("why", cast_core::text::escape_unsafe(&e))])),
            });
        });
    }
    root
}

/// The phone panel (the design's: the 140 px code square, the pairing text 20 px beside it, the paired phones below):
/// on/off (kept; off by default), the QR code and the 6-digit code while on, the certificate's fingerprint, the paired
/// phones with "Revoke". The page's server runs while on.
fn phone_panel(ask: async_channel::Sender<crate::phone::Ask>) -> gtk::Box {
    use crate::phone;
    let panel = vbox(0);
    panel.add_css_class("perf-panel");
    panel.add_css_class("ctl-phone");
    panel.set_size_request(-1, 250);
    let pair = hbox(20);
    // the code's square: the QR code while on, the phone's icon while off
    let square = gtk::Stack::new();
    square.set_size_request(140, 140);
    square.set_valign(gtk::Align::Start);
    let off_icon = vbox(0);
    off_icon.add_css_class("ctl-qr");
    let qi = icon("phone", 32, &["muted-fg"]);
    qi.set_vexpand(true);
    off_icon.append(&qi);
    square.add_named(&off_icon, Some("off"));
    let qr_area = gtk::DrawingArea::builder().content_width(140).content_height(140).css_classes(["ctl-qr-code"]).build();
    square.add_named(&qr_area, Some("on"));
    pair.append(&square);
    let pc = vbox(5);
    pc.set_hexpand(true);
    let top = hbox(8);
    let pt = label(tr("Pair a phone"), &["t14", "semibold"]);
    line_height(&pt, 17);
    pt.set_hexpand(true);
    top.append(&pt);
    let on = gtk::Switch::builder().valign(gtk::Align::Start).css_classes(["toggle30"]).build();
    top.append(&on);
    pc.append(&top);
    let how = wrap("", &["t11", "muted"]);
    pc.append(&how);
    let code_row = hbox(8);
    code_row.set_margin_top(6);
    let code_a = label("", &["t20", "semibold", "ctl-digits"]);
    let code_b = label("", &["t20", "semibold", "ctl-digits"]);
    code_row.append(&code_a);
    code_row.append(&code_b);
    pc.append(&code_row);
    let valid = label("", &["t11", "muted"]);
    valid.set_halign(gtk::Align::Start);
    pc.append(&valid);
    let cert = hbox(6);
    cert.add_css_class("first-chip");
    cert.set_halign(gtk::Align::Start);
    cert.append(&icon("lock", 12, &["muted-fg"]));
    let cert_l = label("", &["t11", "muted"]);
    cert_l.set_wrap(true);
    cert_l.set_xalign(0.0);
    cert.append(&cert_l);
    pc.append(&cert);
    pair.append(&pc);
    pair.set_vexpand(false);
    panel.append(&pair);
    let paired = label(tr("Paired devices"), &["t12", "semibold"]);
    line_height(&paired, 15);
    paired.set_margin_top(16);
    paired.set_halign(gtk::Align::Start);
    panel.append(&paired);
    let list = vbox(0);
    panel.append(&list);
    let note = wrap("", &["t11", "muted"]);
    note.set_margin_top(6);
    panel.append(&note);
    let trouble = wrap("", &["t11", "ctl-trouble"]);
    trouble.set_margin_top(6);
    trouble.set_visible(false);
    panel.append(&trouble);

    let dir = phone::default_dir();
    let shared = phone::Shared::new(&dir);
    let settings = Rc::new(RefCell::new(shared.settings()));
    let server: Rc<RefCell<Option<phone::Server>>> = Rc::new(RefCell::new(None));
    // the address the QR code points at (the first local one) and the code it carries
    let shown: Rc<RefCell<(Option<std::net::Ipv4Addr>, u16, String)>> = Rc::new(RefCell::new((None, 0, String::new())));
    let modules: Rc<RefCell<Option<phone::Modules>>> = Rc::new(RefCell::new(None));
    {
        let modules = modules.clone();
        qr_area.set_draw_func(move |_, cr, w, h| {
            let Some((n, m)) = modules.borrow().clone() else { return };
            // white with a quiet zone of 2 modules, black modules: what any phone camera reads
            let cells = n as f64 + 4.0;
            let side = f64::from(w.min(h));
            let px = (side / cells).floor().max(1.0);
            let off = ((side - px * cells) / 2.0).floor();
            cr.set_source_rgb(1.0, 1.0, 1.0);
            cr.rectangle(0.0, 0.0, f64::from(w), f64::from(h));
            let _ = cr.fill();
            cr.set_source_rgb(0.0, 0.0, 0.0);
            for y in 0..n {
                for x in 0..n {
                    if m[y * n + x] {
                        cr.rectangle(off + (x as f64 + 2.0) * px, off + (y as f64 + 2.0) * px, px, px);
                    }
                }
            }
            let _ = cr.fill();
        });
    }
    // the paired phones, each with "Revoke"
    let render_list: Rc<dyn Fn()> = {
        let (list, shared) = (list.clone(), shared.clone());
        Rc::new(move || {
            while let Some(c) = list.first_child() {
                list.remove(&c);
            }
            let (devices, revoking) = (shared.devices(), shared.revoking());
            if devices.is_empty() && revoking.is_empty() {
                list.append(&label(tr("No device paired."), &["t11", "muted"]));
            }
            let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_secs() as i64);
            // (a phone revoked is said gone only once it is off the disk: until then, "Revoking…", its token already refused)
            let going = revoking.len();
            for (i, d) in revoking.into_iter().chain(devices).enumerate() {
                let r = hbox(8);
                r.add_css_class("ctl-row");
                r.append(&icon("phone", 14, &["muted-fg"]));
                let col = vbox(2);
                col.set_hexpand(true);
                let n = label(&cast_core::text::escape_unsafe(&d.name), &["t12", "medium"]);
                n.set_xalign(0.0);
                col.append(&n);
                let l = label(&phone::device_line(&d, now), &["t11", "muted"]);
                l.set_xalign(0.0);
                col.append(&l);
                r.append(&col);
                if i < going {
                    let l = label(tr("Revoking…"), &["t11", "muted"]);
                    l.set_valign(gtk::Align::Center);
                    r.append(&l);
                    list.append(&r);
                    continue;
                }
                let b = gtk::Button::builder().label(tr("Revoke")).css_classes(["after-btn"]).valign(gtk::Align::Center).build();
                let (shared, id) = (shared.clone(), d.id.clone());
                // forgotten now (its token refused, its connections cut); said gone once it is off the disk, the file and
                // its folder synced (said below when it cannot be): a revoked phone never comes back, the app killed
                // right after included
                b.connect_clicked(move |b| {
                    shared.forget(&id);
                    if let Some(row) = b.parent().and_downcast::<gtk::Box>() {
                        row.remove(b);
                        let l = label(tr("Revoking…"), &["t11", "muted"]);
                        l.set_valign(gtk::Align::Center);
                        row.append(&l);
                    }
                    shared.keep_soon();
                });
                r.append(&b);
                list.append(&r);
            }
        })
    };
    // the pairing offer shown: a new QR code and code when it changed; the time it has left
    let render_offer: Rc<dyn Fn()> = {
        let (shared, shown, modules, qr_area, code_a, code_b, valid, settings) =
            (shared.clone(), shown.clone(), modules.clone(), qr_area.clone(), code_a.clone(), code_b.clone(), valid.clone(), settings.clone());
        Rc::new(move || {
            let Some(p) = shared.pairing() else {
                valid.set_label(tr("This computer gave no randomness: no code."));
                return;
            };
            let ip = phone::lan_addresses().first().copied();
            let port = settings.borrow().port;
            let key = (ip, port, p.secret.clone());
            if *shown.borrow() != key {
                *modules.borrow_mut() = ip.and_then(|ip| phone::qr(&phone::pair_url(ip, port, &p.secret)));
                qr_area.queue_draw();
                code_a.set_label(&p.code[..3]);
                code_b.set_label(&p.code[3..]);
                *shown.borrow_mut() = key;
            }
            valid.set_label(&trf("valid for {s} s · used once", &[("s", p.left().as_secs().to_string())]));
        })
    };
    // (re)starts or stops the server from the settings, and says how it went
    let apply: Rc<dyn Fn()> = {
        let (settings, server, shared, ask, how, note, square, cert, cert_l, code_row, valid, render_offer, switch) = (
            settings.clone(),
            server.clone(),
            shared.clone(),
            ask.clone(),
            how.clone(),
            note.clone(),
            square.clone(),
            cert.clone(),
            cert_l.clone(),
            code_row.clone(),
            valid.clone(),
            render_offer.clone(),
            on.clone(),
        );
        let dir = dir.clone();
        Rc::new(move || {
            *server.borrow_mut() = None;
            let s = settings.borrow().clone();
            // the QR code, the code and its time only while something listens: never a code that leads nowhere
            let listening = |yes: bool| {
                square.set_visible_child_name(if yes { "on" } else { "off" });
                for w in [cert.upcast_ref::<gtk::Widget>(), code_row.upcast_ref(), valid.upcast_ref()] {
                    w.set_visible(yes);
                }
                if !yes {
                    how.set_label(tr("Off: nothing listens. On, a phone on the same network opens a page of this computer (no cloud) with Record, Stop, Mark and the scenes."));
                }
            };
            // nothing could listen after all (C07): the switch goes back off and the line says why (the choice kept on
            // disk stays, so the next start tries again)
            let failed = |why: String| {
                listening(false);
                note.set_label(&why);
                settings.borrow_mut().enabled = false;
                switch.set_active(false);
            };
            // (what cannot be kept on disk keeps it off: the line under the list says why)
            if !(s.enabled && !shared.closed()) {
                listening(false);
                note.set_label("");
                return;
            }
            let lan = phone::lan_addresses();
            let Some(ip) = lan.first().copied() else {
                failed(tr("Turned off: this computer has no address on a local network. Connect it to the network the phone is on and turn it on again.").to_string());
                return;
            };
            let identity = match phone::Identity::load_or_make(&dir, &phone::certificate_names(&lan)) {
                Ok(i) => i,
                Err(e) => {
                    failed(trf("The certificate could not be made: {why}", &[("why", cast_core::text::escape_unsafe(&cast_core::text::humane(&e)))]));
                    return;
                }
            };
            match phone::start(s.port, &identity, shared.clone(), ask.clone()) {
                Ok(srv) => {
                    listening(true);
                    how.set_label(&trf(
                        "Point the phone's camera at the code, or open https://{ip}:{port} on it and type the 6 digits. Same network, no cloud; you confirm each phone here.",
                        &[("ip", ip.to_string()), ("port", srv.port.to_string())],
                    ));
                    cert_l.set_label(&trf(
                        "Certificate {fp}: the phone's browser warns once about it (it is this computer's own); check these characters in its details.",
                        &[("fp", identity.fingerprint.clone())],
                    ));
                    note.set_label("");
                    *server.borrow_mut() = Some(srv);
                }
                Err(e) => {
                    failed(trf(
                        "Turned off: could not listen on port {port} ({why}).",
                        &[("port", s.port.to_string()), ("why", cast_core::text::humane(&e))],
                    ));
                    return;
                }
            }
            if square.is_mapped() {
                render_offer();
            }
        })
    };
    on.set_active(settings.borrow().enabled);
    apply();
    render_list();
    {
        let (settings, apply, shared) = (settings.clone(), apply.clone(), shared.clone());
        on.connect_active_notify(move |w| {
            if settings.borrow().enabled != w.is_active() {
                settings.borrow_mut().enabled = w.is_active();
                shared.choose(settings.borrow().clone());
                apply();
                // (what it shows is on disk before it can be moved again)
                w.set_sensitive(false);
                let w = w.clone();
                shared.keep_then(move || w.set_sensitive(true));
            }
        });
    }
    // once a second: the offer's time, a new offer when it ran out, the list when a phone was paired, used or revoked
    {
        let (settings, shared, render_offer, render_list) = (settings.clone(), shared.clone(), render_offer.clone(), render_list.clone());
        let (apply, trouble) = (apply.clone(), trouble.clone());
        let seen = std::cell::Cell::new(u64::MAX);
        let closed = std::cell::Cell::new(shared.closed());
        let panel_weak = panel.downgrade();
        glib::timeout_add_seconds_local(1, move || {
            let Some(panel_seen) = panel_weak.upgrade() else { return glib::ControlFlow::Break };
            // (a code is on offer only while the page showing it is seen: unseen, the last one runs out and no other comes)
            if settings.borrow().enabled && !shared.closed() && panel_seen.is_mapped() {
                render_offer();
            }
            // something could not be kept on disk: said, and the server is down while that keeps the control off
            if closed.replace(shared.closed()) != shared.closed() {
                apply();
            }
            let said = shared.trouble().map(|t| phone::unkept_text(&t)).unwrap_or_default();
            if trouble.label() != said {
                trouble.set_label(&said);
                trouble.set_visible(!said.is_empty());
            }
            let changed = shared.changed.load(std::sync::atomic::Ordering::Acquire);
            if changed != seen.get() {
                seen.set(changed);
                render_list();
            }
            glib::ControlFlow::Continue
        });
    }
    panel
}

/// The obs-websocket panel: on/off (kept), port, password (show, copy, new), local network; the server runs while on.
fn obs_panel(ask: async_channel::Sender<crate::obsws::Ask>) -> gtk::Box {
    use crate::obsws::{self, Settings};
    // as drawn: title, line, the fields 11 px below, the state line 6 px below them (120 px in all)
    let compat = vbox(0);
    compat.add_css_class("perf-panel");
    compat.add_css_class("ctl-compat");
    let ch = hbox(8);
    let cl = vbox(4);
    cl.set_hexpand(true);
    let ct = label(tr("obs-websocket 5 protocol"), &["t13", "semibold"]);
    line_height(&ct, 16);
    cl.append(&ct);
    let cd = wrap(tr("For the Stream Deck, macros and apps that already speak it: record, pause, chapters, replay, scenes (the profiles). Starting a recording still asks for your approval."), &["t11", "muted"]);
    line_height(&cd, 13);
    cl.append(&cd);
    ch.append(&cl);
    let on = gtk::Switch::builder().valign(gtk::Align::Start).css_classes(["toggle30"]).build();
    ch.append(&on);
    compat.append(&ch);
    let row = hbox(8);
    row.set_margin_top(11);
    let port = gtk::SpinButton::with_range(1024.0, 65535.0, 1.0);
    port.set_tooltip_text(Some(tr("Port")));
    row.append(&port);
    let pass = gtk::PasswordEntry::builder().show_peek_icon(true).editable(false).hexpand(true).build();
    pass.set_tooltip_text(Some(tr("The password, kept in a private file of yours")));
    row.append(&pass);
    let copy = gtk::Button::builder().label(tr("Copy")).css_classes(["after-btn"]).build();
    let renew = gtk::Button::builder().label(tr("New password")).css_classes(["after-btn"]).build();
    row.append(&copy);
    row.append(&renew);
    compat.append(&row);
    // the state on the left and the network choice on the right, on the design's one line
    let foot = hbox(12);
    foot.set_margin_top(6);
    let note = wrap("", &["t11", "muted"]);
    foot.append(&note);
    let lan = gtk::CheckButton::builder().label(tr("Allow the local network (private addresses only; never the internet)")).build();
    lan.add_css_class("t11");
    foot.append(&lan);
    compat.append(&foot);

    let settings = Rc::new(RefCell::new(Settings::load()));
    let server: Rc<RefCell<Option<obsws::Server>>> = Rc::new(RefCell::new(None));
    {
        let s = settings.borrow();
        on.set_active(s.enabled);
        port.set_value(f64::from(s.port));
        pass.set_text(&s.password);
        lan.set_active(s.lan);
    }
    // (re)starts or stops the server from the settings, and says how it went
    let listen: Rc<dyn Fn(&Settings)> = {
        let (server, note, ask, settings, switch) = (server.clone(), note.clone(), ask.clone(), settings.clone(), on.clone());
        Rc::new(move |s| {
            if !s.enabled {
                note.set_label(tr("Off: nothing listens."));
                return;
            }
            match obsws::start(s, ask.clone()) {
                Ok(srv) => {
                    *server.borrow_mut() = Some(srv);
                    note.set_label(&if s.lan {
                        trf("On, port {port}: this machine and the local network.", &[("port", s.port.to_string())])
                    } else {
                        trf("On, port {port}: only this machine (127.0.0.1).", &[("port", s.port.to_string())])
                    });
                }
                Err(e) => {
                    // nothing listens: the switch goes back off and says why (kept on disk as chosen: tried again on the
                    // next start, or now with another port)
                    note.set_label(&trf(
                        "Turned off: could not listen on port {port} ({why}).",
                        &[("port", s.port.to_string()), ("why", cast_core::text::humane(&e.to_string()))],
                    ));
                    settings.borrow_mut().enabled = false;
                    switch.set_active(false);
                }
            }
        })
    };
    // what is asked now: nothing listens until it is kept on disk (one that cannot be is said, and tried again)
    let asked = Rc::new(std::cell::Cell::new(0u64));
    let apply = {
        let (settings, note, keeper) = (settings.clone(), note.clone(), obsws::Keeper::default());
        // (what it calls to try again: itself)
        let itself: Rc<RefCell<std::rc::Weak<dyn Fn()>>> = Rc::new(RefCell::new(std::rc::Weak::<fn()>::new()));
        let again = itself.clone();
        let apply: Rc<dyn Fn()> = Rc::new(move || {
            *server.borrow_mut() = None;
            let n = asked.get() + 1;
            asked.set(n);
            let s = settings.borrow().clone();
            let kept = keeper.keep(s.clone());
            let (asked, note, listen, again) = (asked.clone(), note.clone(), listen.clone(), again.clone());
            glib::spawn_future_local(async move {
                let Ok(kept) = kept.recv().await else { return };
                if asked.get() != n {
                    return;
                }
                if let Err(e) = kept {
                    let text = obsws::unkept_text(&e);
                    crate::say!("{text}");
                    note.add_css_class("ctl-trouble");
                    note.set_label(&text);
                    glib::timeout_future_seconds(5).await;
                    let again = again.borrow().upgrade();
                    if let Some(again) = again.filter(|_| asked.get() == n) {
                        again();
                    }
                    return;
                }
                note.remove_css_class("ctl-trouble");
                listen(&s);
            });
        });
        *itself.borrow_mut() = Rc::downgrade(&apply);
        apply
    };
    apply();
    {
        let (settings, apply) = (settings.clone(), apply.clone());
        on.connect_active_notify(move |w| {
            // (a switch turned back off because nothing could listen is already so: nothing to apply)
            if settings.borrow().enabled != w.is_active() {
                settings.borrow_mut().enabled = w.is_active();
                apply();
            }
        });
    }
    {
        let (settings, apply) = (settings.clone(), apply.clone());
        lan.connect_toggled(move |w| {
            settings.borrow_mut().lan = w.is_active();
            apply();
        });
    }
    {
        let (settings, apply) = (settings.clone(), apply.clone());
        port.connect_value_changed(move |w| {
            settings.borrow_mut().port = w.value() as u16;
            apply();
        });
    }
    {
        let (settings, apply, pass, note) = (settings.clone(), apply.clone(), pass.clone(), note.clone());
        renew.connect_clicked(move |_| {
            let Some(p) = obsws::new_password() else {
                note.set_label(tr("This computer gave no randomness: the password is the same."));
                return;
            };
            pass.set_text(&p);
            settings.borrow_mut().password = p;
            apply();
        });
    }
    {
        let pass = pass.clone();
        copy.connect_clicked(move |b| b.clipboard().set_text(&pass.text()));
    }
    compat
}

/// The page's rules.
pub const CSS: &str = r#"
.ctl-list { padding: 2px 13px; }
.ctl-phone { padding: 15px; }
.ctl-compat button.after-btn { min-height: 28px; }
.ctl-compat spinbutton, .ctl-compat entry { min-height: 27px; }
.ctl-compat checkbutton { min-height: 0; padding: 0; }
.ctl-code-panel { padding: 7px 13px 13px 13px; }
.ctl-code-panel button.after-btn { min-height: 26px; }
.ctl-row { min-height: 45px; }
.ctl-row .kbd { min-height: 15px; padding: 2px 7px; font-size: 11px; }
.ctl-qr { border-radius: 6px; background: @k_surface2; border: 1px dashed @k_border; }
.ctl-qr-code { border-radius: 6px; }
.ctl-trouble { color: @k_coral; }
.ctl-digits { padding: 6px 12px; border-radius: 6px; background: @k_surface2; border: 1px solid @k_border; letter-spacing: 2px; }
textview.ctl-code, textview.ctl-code text { background: @k_sunken; color: @k_text2; font-size: 12px; font-family: "JetBrains Mono", "DejaVu Sans Mono", monospace; padding: 10px; }
"#;

#[cfg(test)]
mod tests {
    use super::*;

    /// "By hand" only while the click it decided runs, and only for a plain, real press with the window active: a press
    /// with no click, a click made otherwise (the accessibility bus, a program), Ctrl+Space or a Shift-click are not
    /// (security review: a flag set by a press could outlive it).
    #[test]
    fn by_hand_is_the_clicks_own_event_only() {
        use gtk::gdk::{Key, ModifierType as M};
        let hand = Hand::default();
        assert!(!hand.take(), "nothing pressed");
        let mut seen = None;
        hand.click(|| seen = Some(hand.take()));
        assert_eq!(seen, Some(true), "the click it runs has it");
        assert!(!hand.take(), "and nothing after");
        // a click it did not run (programmatic: activate, the accessibility bus) after a press, a focus out, anything
        hand.click(|| {});
        assert!(!hand.take(), "nothing outlives a click");
        let none = M::empty();
        assert!(by_hand_release(1, true, true, M::BUTTON1_MASK, true), "a real click");
        assert!(!by_hand_release(1, false, true, none, true), "made, not real");
        assert!(!by_hand_release(1, true, false, none, true), "released elsewhere");
        assert!(!by_hand_release(2, true, true, none, true), "a double click");
        assert!(!by_hand_release(1, true, true, M::SHIFT_MASK, true), "Shift-click");
        assert!(!by_hand_release(1, true, true, none, false), "the window not active");
        for k in [Key::space, Key::Return, Key::KP_Enter] {
            assert!(by_hand_key(k, true, none, true), "{k:?}");
            assert!(!by_hand_key(k, true, M::CONTROL_MASK, true), "Ctrl+{k:?}");
            assert!(!by_hand_key(k, true, M::ALT_MASK, true) && !by_hand_key(k, true, M::SUPER_MASK, true));
            assert!(!by_hand_key(k, false, none, true) && !by_hand_key(k, true, none, false));
        }
        assert!(!by_hand_key(Key::a, true, none, true));
        let cs = M::CONTROL_MASK | M::SHIFT_MASK;
        assert!(by_hand_shortcut(Key::r, true, cs, true) && by_hand_shortcut(Key::R, true, cs, true));
        assert!(!by_hand_shortcut(Key::r, true, cs | M::ALT_MASK, true), "with Alt too");
        assert!(!by_hand_shortcut(Key::r, true, M::CONTROL_MASK, true), "without Shift");
        assert!(!by_hand_shortcut(Key::r, false, cs, true) && !by_hand_shortcut(Key::r, true, cs, false));
    }

    /// F9 is the replay card's button (round 36: F9 saved a clip and said nothing): pressed while recording, it clicks
    /// it, so the card and the banner say what the button says; not again while a clip is being asked (the button is
    /// off), nor when nothing records.
    #[test]
    #[ignore = "needs a display (headless: xvfb-run -a)"]
    fn f9_is_the_replay_button() {
        crate::on_gtk(|| {
            let flag = gtk::Button::new();
            let replay = crate::iso::ReplayControls::new();
            let clicks = Rc::new(std::cell::Cell::new(0));
            {
                let clicks = clicks.clone();
                replay.button.connect_clicked(move |_| clicks.set(clicks.get() + 1));
            }
            flag.set_sensitive(true);
            assert!(replay_key(&flag, &replay));
            assert_eq!(clicks.get(), 1);
            replay.button.set_sensitive(false);
            assert!(replay_key(&flag, &replay));
            assert_eq!(clicks.get(), 1, "one being asked: not again");
            replay.button.set_sensitive(true);
            flag.set_sensitive(false);
            assert!(!replay_key(&flag, &replay));
            assert_eq!(clicks.get(), 1, "nothing records");
        });
    }

    /// Going live by its key is the person's own press only: a real event with the window active and exactly Ctrl+Shift+L.
    #[test]
    fn only_the_persons_key_goes_live() {
        use gtk::gdk::{Key, ModifierType as M};
        let cs = M::CONTROL_MASK | M::SHIFT_MASK;
        assert!(by_hand_live(Key::L, true, cs, true));
        assert!(!by_hand_live(Key::L, false, cs, true), "made up");
        assert!(!by_hand_live(Key::L, true, cs, false), "another window has the person's attention");
        assert!(!by_hand_live(Key::L, true, cs | M::SUPER_MASK, true) && !by_hand_live(Key::l, true, M::CONTROL_MASK, true));
        assert!(!by_hand_live(Key::R, true, cs, true));
    }

    /// Nothing of the app is a GTK action of the window or the application: they are exported on the session bus
    /// (`org.gtk.Actions`), where any program of the person could call them (start a live, change what is captured). A
    /// group of a page's own (`insert_action_group`, the scene editor's) is not exported.
    #[test]
    fn nothing_is_an_action_on_the_bus() {
        let src = std::env::var_os("CARGO_MANIFEST_DIR").map(PathBuf::from).unwrap_or_else(|| env!("CARGO_MANIFEST_DIR").into()).join("src");
        let (mut dirs, mut seen) = (vec![src], 0);
        while let Some(d) = dirs.pop() {
            for p in std::fs::read_dir(d).unwrap().flatten().map(|e| e.path()) {
                if p.is_dir() {
                    dirs.push(p);
                    continue;
                }
                let text = std::fs::read_to_string(&p).unwrap_or_default();
                seen += 1;
                for (n, line) in text.lines().enumerate() {
                    let adds = [".add_", "action"].concat();
                    let action =
                        line.contains(&adds) || line.contains(&["Action", "Entry"].concat()) || line.contains(&["set_", "action_group"].concat());
                    let on_a_group = line.contains(&format!("group{adds}"));
                    assert!(!action || on_a_group, "{}:{}: an action of the window or the app is on the bus: {line}", p.display(), n + 1);
                }
            }
        }
        assert!(seen > 30, "the sources were looked at ({seen})");
    }

    fn base() -> Choices {
        Choices { profile: Profile::Work, desktop_audio: true, mic: true, cursor: true, folder: PathBuf::from("/home/eu/Vídeos") }
    }

    #[test]
    fn the_file_round_trips() {
        let c = Choices {
            profile: Profile::Podcast,
            desktop_audio: false,
            mic: true,
            cursor: false,
            folder: PathBuf::from("/home/eu/Gravações \"novas\""),
        };
        assert_eq!(from_toml(&to_toml(&c), &base()), Ok(c));
    }

    #[test]
    fn anything_unknown_or_of_the_wrong_kind_is_refused() {
        assert!(from_toml("[som]\nmicrofone = \"sim\"\n", &base()).is_err());
        assert!(from_toml("[perfil]\ntipo = \"cinema\"\n", &base()).is_err());
        assert!(from_toml("[saida.gravacao]\npasta = \"relativa\"\n", &base()).is_err());
        assert!(from_toml("[saida.gravacao]\nformato = \"mkv\"\n", &base()).is_err());
        assert!(from_toml("[outra]\nx = true\n", &base()).is_err());
        assert!(from_toml("sem igual\n", &base()).is_err());
        assert!(from_toml("[perfil]\ntipo = \"a\"b\"\n", &base()).is_err());
    }

    #[test]
    fn what_is_missing_keeps_the_current_choice() {
        let c = from_toml("# só o som\n[som]\ncomputador = false\n", &base()).unwrap();
        assert_eq!(c, Choices { desktop_audio: false, ..base() });
    }

    /// F22: a folder with ".." is the folder it leads to, and an import never takes a folder the recording would refuse
    /// (not the person's, not there): said at once, the Studio keeping its own; the rest is imported.
    #[test]
    fn an_imported_folder_is_where_it_leads_and_only_the_persons() {
        let c = from_toml("[saida.gravacao]\npasta = \"/home/eu/Vídeos/../../../../../tmp/./x\"\n", &base()).unwrap();
        assert_eq!(c.folder, PathBuf::from("/tmp/x"));
        let dir = cast_core::testing::path("import-folder");
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("Mine")).unwrap();
        let mine = std::fs::canonicalize(dir.join("Mine")).unwrap();
        let file = dir.join("c.kalcast.toml");
        let base = Choices { folder: mine.clone(), ..base() };
        for theirs in ["/etc", "/usr/share", "/nao/existe"] {
            std::fs::write(&file, format!("[som]\ncomputador = false\n[saida.gravacao]\npasta = \"{theirs}\"\n")).unwrap();
            let (c, said) = import_choices(&file, &base).unwrap();
            assert_eq!(c.folder, mine, "{theirs} is not taken");
            assert!(!c.desktop_audio, "the rest is imported");
            assert!(said.contains(theirs), "{said}");
        }
        // one of the person's own, through "..": taken, as where it leads
        let other = mine.join("..").join("Mine").join("Sub");
        std::fs::create_dir_all(&other).unwrap();
        std::fs::write(&file, format!("[saida.gravacao]\npasta = \"{}\"\n", other.display())).unwrap();
        let (c, said) = import_choices(&file, &base).unwrap();
        assert_eq!(c.folder, mine.join("Sub"));
        assert_eq!(said, tr("Imported: the Studio now uses these choices."));
        let _ = std::fs::remove_dir_all(&dir);
    }
}
