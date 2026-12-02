//! "Controle (atalhos, celular, código)" (page "34 · Kalango Cast"). The shortcuts that work are the app's own
//! (installed on the window here); global ones (with a game in full screen) need the compositor's bindings. The
//! configuration as code is real: the Studio's choices export to a small `.kalcast.toml` and import back, checked
//! strictly. Pairing a phone and the obs-websocket protocol are not in the engine yet.

use std::cell::RefCell;
use std::path::PathBuf;
use std::rc::Rc;

use cast_core::{tr, trf};
use gtk::prelude::*;
use gtk::{gio, glib};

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
                c.folder = p;
            }
            _ => return Err(bad(tr("unknown key, or a value of the wrong kind"))),
        }
    }
    Ok(c)
}

/// A shortcut as drawn: its text, then its keys (19 px caps, 4 apart) at the right, rows 45 px apart.
fn kbd_row(text: &str, keys: &[&str], live: bool, why: &str) -> gtk::Box {
    let r = hbox(8);
    r.add_css_class("ctl-row");
    let l = label(text, &["t12", if live { "text2" } else { "muted" }]);
    line_height(&l, 15);
    l.set_hexpand(true);
    r.append(&l);
    let caps = hbox(4);
    caps.set_valign(gtk::Align::Center);
    for k in keys {
        caps.append(&label(k, &["kbd"]));
    }
    r.append(&caps);
    if !live {
        r.set_opacity(0.6);
        r.set_tooltip_text(Some(why));
    }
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
    pub mic: gtk::Switch,
    pub desktop: gtk::Switch,
    pub cursor: gtk::CheckButton,
    pub profiles: Vec<(Profile, gtk::ToggleButton)>,
    /// The Studio's scenes column (Alt+1…9 picks a scene as a click on its row does).
    pub scenes: gtk::Box,
    pub folder: Rc<RefCell<PathBuf>>,
    pub folder_label: gtk::Label,
}

impl Studio {
    fn choices(&self) -> Choices {
        Choices {
            profile: self.profiles.iter().find(|(_, b)| b.is_active()).map(|(p, _)| *p).unwrap_or(Profile::Work),
            desktop_audio: self.desktop.is_active(),
            mic: self.mic.is_active(),
            cursor: self.cursor.is_active(),
            folder: self.folder.borrow().clone(),
        }
    }

    fn apply(&self, c: &Choices) {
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
        let st = st.clone();
        add(
            "<Control><Shift>r",
            Box::new(move || {
                let ok = st.record.is_sensitive();
                if ok {
                    st.record.emit_clicked();
                }
                ok
            }),
        );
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
        add(
            "F9",
            Box::new(move || {
                let ok = st.flag.is_sensitive();
                if ok {
                    std::thread::spawn(|| {
                        if let Err(e) = crate::iso::save_replay() {
                            eprintln!("{e}");
                        }
                    });
                }
                ok
            }),
        );
    }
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
    let not_engine = tr("Not in the engine yet.");
    list.append(&kbd_row(tr("Start / stop recording"), &["Ctrl", "Shift", "R"], true, ""));
    list.append(&kbd_row(tr("Start / end live"), &["Ctrl", "Shift", "L"], false, tr("Streaming is not in the engine yet.")));
    list.append(&kbd_row(tr("Go to scene 1–9"), &["Alt", "1", "…", "9"], true, ""));
    list.append(&kbd_row(tr("Mark the moment (while recording)"), &["M"], true, ""));
    list.append(&kbd_row(tr("Pause / resume (while recording)"), &["P"], true, ""));
    list.append(&kbd_row(tr("Save the replay (last 2 min, while recording)"), &["F9"], true, ""));
    list.append(&kbd_row(tr("Microphone on / off (before recording)"), &["Ctrl", "Shift", "M"], true, ""));
    list.append(&kbd_row(tr("Panic: safe scene + mute"), &["Ctrl", "Shift", "P"], false, not_engine));
    list.append(&kbd_row(tr("Hide private windows now"), &["Ctrl", "Shift", "H"], false, not_engine));
    left.append(&list);
    left.append(&wrap(
        tr("With a game in full screen the shortcuts must be the compositor's (niri binds): that integration comes with the system's."),
        &["t11", "muted"],
    ));
    body.append(&left);

    // phone, compatibility, code
    let right = vbox(8);
    right.set_hexpand(true);
    right.append(&section(tr("Control by the phone")));
    // the design's panel: the 140 px code square, the pairing text 20 px beside it, the paired devices below
    let phone = vbox(0);
    phone.add_css_class("perf-panel");
    phone.add_css_class("ctl-phone");
    phone.add_css_class("dim-stage");
    phone.set_size_request(-1, 250);
    let pair = hbox(20);
    let qr = vbox(0);
    qr.add_css_class("ctl-qr");
    qr.set_size_request(140, 140);
    let qi = icon("phone", 32, &["muted-fg"]);
    qi.set_vexpand(true);
    qr.append(&qi);
    qr.set_valign(gtk::Align::Start);
    pair.append(&qr);
    let pc = vbox(5);
    pc.set_hexpand(true);
    let pt = label(tr("Pair a phone"), &["t14", "semibold"]);
    line_height(&pt, 17);
    pc.append(&pt);
    pc.append(&wrap(tr("The Kalango Cast Control app, on the same network with no cloud and a certificate per device, is not in the engine yet: no code is shown until it is."), &["t11", "muted"]));
    pair.append(&pc);
    // the icon centres itself in the square; nothing here grows the panel
    pair.set_vexpand(false);
    phone.set_vexpand(false);
    phone.append(&pair);
    let paired = label(tr("Paired devices"), &["t12", "semibold"]);
    line_height(&paired, 15);
    paired.set_margin_top(20);
    phone.append(&paired);
    let none = label(tr("No device paired."), &["t11", "muted"]);
    none.set_margin_top(6);
    phone.append(&none);
    right.append(&phone);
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
            let dialog =
                gtk::FileDialog::builder().title(tr("Export the configuration")).initial_name("kalango-cast.kalcast.toml").modal(true).build();
            let (text, msg) = (to_toml(&st.choices()), msg.clone());
            dialog.save(Some(&st.window), gio::Cancellable::NONE, move |res| {
                if let Ok(path) = res.map(|f| f.path()) {
                    let Some(path) = path else { return };
                    msg.set_label(&match std::fs::write(&path, &text) {
                        Ok(()) => trf("Saved in {path}.", &[("path", cast_core::text::escape_unsafe(&path.display().to_string()))]),
                        Err(e) => trf("Could not save: {why}", &[("why", e.to_string())]),
                    });
                }
            });
        });
    }
    {
        let (st, msg, refresh) = (st.clone(), msg.clone(), refresh.clone());
        import.connect_clicked(move |_| {
            let dialog = gtk::FileDialog::builder().title(tr("Import a configuration")).modal(true).build();
            let (st2, msg, refresh) = (st.clone(), msg.clone(), refresh.clone());
            dialog.open(Some(&st.window), gio::Cancellable::NONE, move |res| {
                let Some(path) = res.ok().and_then(|f| f.path()) else { return };
                // a configuration is small: anything over 64 kB is not one
                let text = match std::fs::metadata(&path) {
                    Ok(m) if m.len() <= 64 * 1024 => std::fs::read_to_string(&path).map_err(|e| e.to_string()),
                    Ok(_) => Err(tr("the file is too big for a configuration").into()),
                    Err(e) => Err(e.to_string()),
                };
                match text.and_then(|t| from_toml(&t, &st2.choices())) {
                    Ok(c) => {
                        st2.apply(&c);
                        refresh();
                        msg.set_label(tr("Imported: the Studio now uses these choices."));
                    }
                    Err(e) => msg.set_label(&trf("Not imported: {why}", &[("why", cast_core::text::escape_unsafe(&e))])),
                }
            });
        });
    }
    root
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
    let apply: Rc<dyn Fn()> = {
        let (settings, server, note, ask) = (settings.clone(), server.clone(), note.clone(), ask.clone());
        Rc::new(move || {
            *server.borrow_mut() = None;
            let s = settings.borrow().clone();
            let _ = s.save();
            if !s.enabled {
                note.set_label(tr("Off: nothing listens."));
                return;
            }
            match obsws::start(&s, ask.clone()) {
                Ok(srv) => {
                    *server.borrow_mut() = Some(srv);
                    note.set_label(&if s.lan {
                        trf("On, port {port}: this machine and the local network.", &[("port", s.port.to_string())])
                    } else {
                        trf("On, port {port}: only this machine (127.0.0.1).", &[("port", s.port.to_string())])
                    });
                }
                Err(e) => note.set_label(&trf("Could not listen on port {port}: {why}", &[("port", s.port.to_string()), ("why", e.to_string())])),
            }
        })
    };
    apply();
    {
        let (settings, apply) = (settings.clone(), apply.clone());
        on.connect_active_notify(move |w| {
            settings.borrow_mut().enabled = w.is_active();
            apply();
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
        let (settings, apply, pass) = (settings.clone(), apply.clone(), pass.clone());
        renew.connect_clicked(move |_| {
            let Some(p) = obsws::new_password() else { return };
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
textview.ctl-code, textview.ctl-code text { background: @k_sunken; color: @k_text2; font-size: 12px; font-family: "JetBrains Mono", "DejaVu Sans Mono", monospace; padding: 10px; }
"#;

#[cfg(test)]
mod tests {
    use super::*;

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
}
