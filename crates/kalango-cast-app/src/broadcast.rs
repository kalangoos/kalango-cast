//! The "Transmissão (vários destinos)" page: the destinations (RTMP or RTMPS, each with its key), going live with the recording,
//! and each destination's state as the engine reports it (on the air, reconnecting, rate, time, frames lost).
//!
//! The destinations are kept in `$XDG_CONFIG_HOME/kalango/cast/transmissao.json`, a private file (0600, written beside
//! and renamed, never through a link). Going live goes out on the app's registered connection: the engine takes it
//! only from the app the person uses.

use std::cell::{Cell, RefCell};
use std::io::Write;
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::PathBuf;
use std::rc::Rc;
use std::time::Duration;

use cast_core::{tr, trf};
use gtk::glib;
use gtk::prelude::*;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use crate::planned::{caps, empty_panel, header, page_root, wrap};
use crate::ui::widgets::{hbox, icon, label, line_height, vbox};

/// The key never shows (logs, panics, test failures).
impl std::fmt::Debug for Dest {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Dest").field("name", &self.name).field("url", &self.url).field("key", &"…").field("on", &self.on).finish()
    }
}

/// One destination as the person set it.
#[derive(Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct Dest {
    pub name: String,
    pub url: String,
    pub key: String,
    #[serde(default = "on")]
    pub on: bool,
}

fn on() -> bool {
    true
}

/// The ingest addresses of the platforms (RTMP, or RTMPS where the platform takes only that).
pub const PRESETS: [(&str, &str); 4] = [
    // TLS wherever the platform takes it: the stream key never crosses the network in the clear
    ("YouTube", "rtmps://a.rtmps.youtube.com:443/live2"),
    ("Twitch", "rtmps://live.twitch.tv:443/app"),
    ("Facebook", "rtmps://live-api-s.facebook.com:443/rtmp/"),
    ("RTMP", "rtmp://"),
];

/// Destinations of one live, at most (the engine's limit too).
pub const MAX: usize = 8;

fn store_path() -> PathBuf {
    glib::user_config_dir().join("kalango").join("cast").join("transmissao.json")
}

/// The destinations kept (none when the file is missing, not ours or not a list).
pub fn load_from(path: &std::path::Path) -> Vec<Dest> {
    let Ok(meta) = std::fs::symlink_metadata(path) else { return Vec::new() };
    if !meta.is_file() || meta.len() > 64 << 10 {
        return Vec::new();
    }
    std::fs::read_to_string(path).ok().and_then(|t| serde_json::from_str::<Vec<Dest>>(&t).ok()).unwrap_or_default().into_iter().take(MAX).collect()
}

/// Keeps the destinations (their keys included) in a private file.
pub fn save_to(path: &std::path::Path, list: &[Dest]) -> std::io::Result<()> {
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
        let _ = std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700));
    }
    let body = serde_json::to_vec_pretty(list).map_err(std::io::Error::other)?;
    let tmp = path.with_extension("json.tmp");
    let _ = std::fs::remove_file(&tmp);
    let mut f = std::fs::OpenOptions::new().write(true).create_new(true).mode(0o600).custom_flags(libc::O_NOFOLLOW).open(&tmp)?;
    f.write_all(&body)?;
    f.sync_all()?;
    std::fs::rename(tmp, path)
}

/// "6,2 Mbit/s", "800 kbit/s".
pub fn rate_text(kbps: u64) -> String {
    if kbps >= 1000 {
        format!("{} Mbit/s", format!("{:.1}", kbps as f64 / 1000.0).replace('.', ","))
    } else {
        format!("{kbps} kbit/s")
    }
}

/// "1:05", "1:02:03".
fn time_text(s: f64) -> String {
    let s = s.max(0.0) as u64;
    if s >= 3600 {
        format!("{}:{:02}:{:02}", s / 3600, s / 60 % 60, s % 60)
    } else {
        format!("{}:{:02}", s / 60, s % 60)
    }
}

/// One destination's state, from the engine's `live.status` entry.
pub fn status_line(v: &Value) -> String {
    let error = v["error"].as_str().unwrap_or("");
    let line = match v["state"].as_str().unwrap_or("") {
        "live" => {
            let mut t = trf(
                "On air · {rate} · {time}",
                &[("rate", rate_text(v["kbps"].as_u64().unwrap_or(0))), ("time", time_text(v["live_s"].as_f64().unwrap_or(0.0)))],
            );
            let lost = v["dropped"].as_u64().unwrap_or(0);
            if lost > 0 {
                t.push_str(&trf(" · {n} frames lost", &[("n", lost.to_string())]));
            }
            t
        }
        "connecting" => tr("Connecting…").to_string(),
        "reconnecting" if error.is_empty() => tr("Reconnecting…").to_string(),
        "reconnecting" => trf("Reconnecting: {why}", &[("why", error.to_string())]),
        "stopped" if !error.is_empty() => trf("Off · last error: {why}", &[("why", error.to_string())]),
        _ => tr("Off").to_string(),
    };
    match v["warning"].as_str().filter(|w| !w.is_empty()) {
        Some(w) => format!("{line} · {w}"),
        None => line,
    }
}

thread_local! {
    /// The Studio's "Streaming" block, which shows whether the live is on.
    static BADGE: RefCell<Option<gtk::Label>> = const { RefCell::new(None) };
}

/// The Studio's block that follows the live.
pub fn badge(l: &gtk::Label) {
    BADGE.with(|b| *b.borrow_mut() = Some(l.clone()));
}

fn set_badge(on: bool) {
    BADGE.with(|b| {
        if let Some(l) = b.borrow().as_ref() {
            l.set_label(if on { tr("On air") } else { tr("Off") });
            if on {
                l.remove_css_class("muted");
            } else {
                l.add_css_class("muted");
            }
        }
    });
}

/// What the page asks the app: going live, on the registered connection (the reply comes back on `reply`).
pub struct Ask {
    pub destinations: Value,
    pub reply: async_channel::Sender<Result<Value, String>>,
}

/// One row: the widgets of a destination.
struct Row {
    root: gtk::Box,
    on: gtk::Switch,
    name: gtk::Entry,
    url: gtk::Entry,
    key: gtk::PasswordEntry,
    state: gtk::Label,
}

impl Row {
    fn dest(&self) -> Dest {
        Dest {
            name: self.name.text().trim().to_string(),
            url: self.url.text().trim().to_string(),
            key: self.key.text().trim().to_string(),
            on: self.on.is_active(),
        }
    }
}

fn call(method: &'static str, timeout: Duration) -> Result<Value, String> {
    let socket = crate::client::default_socket().ok_or_else(|| tr("not connected to the service").to_string())?;
    crate::client::call(&socket, method, json!({}), timeout).map_err(|e| e.message())
}

/// Whether a `live.status` answer has a destination still on (connecting, live or reconnecting).
pub fn is_on(v: &serde_json::Value) -> bool {
    v["live"].as_array().is_some_and(|a| a.iter().any(|d| d["state"].as_str().is_some_and(|s| s != "stopped")))
}

/// What the page says when a live it showed is off and the person did not end it: why the engine ended it (the app
/// froze or closed), or that it ended with the recording (or with its destinations, each row saying why).
pub fn ended_note(v: &serde_json::Value) -> String {
    match v["ended"].as_str().filter(|w| !w.is_empty()) {
        Some(why) => cast_core::text::escape_unsafe(why),
        None if v["live"].as_array().is_none_or(|a| a.is_empty()) => tr("The live ended with the recording.").to_string(),
        None => tr("The live ended: no destination is on the air any more.").to_string(),
    }
}

/// What the window drives from elsewhere: "Go live" / "End live" (Ctrl+Shift+L presses it) and the line that says how
/// it went.
#[derive(Clone)]
pub struct LiveControls {
    pub go: gtk::Button,
    pub note: gtk::Label,
}

pub fn page(ask: async_channel::Sender<Ask>) -> (gtk::Box, LiveControls) {
    let chip = label(tr("Off the air"), &["t11", "medium", "perf-chip"]);
    let go = gtk::Button::builder().css_classes(["after-btn", "primary"]).name("go-live").build();
    let go_label = label(tr("Go live"), &["t12", "medium"]);
    {
        let r = hbox(6);
        r.append(&icon("broadcast", 14, &[]));
        r.append(&go_label);
        go.set_child(Some(&r));
    }
    let root = page_root(header(
        tr("Streaming"),
        tr("One output, several destinations at once · the keys stay on this computer, in a private file"),
        &[chip.clone().upcast(), go.clone().upcast()],
    ));
    // the design's two parts: the destinations (the rest of the width) and the bandwidth and governor (440, the
    // whole height at the right)
    let main = hbox(0);
    main.set_vexpand(true);
    let body = hbox(16);
    body.add_css_class("perf-body");
    body.set_hexpand(true);
    let left = vbox(8);
    left.set_hexpand(true);
    let count = caps(&trf("Destinations ({n})", &[("n", "0".into())]));
    count.set_margin_top(3);
    left.append(&count);
    let list = vbox(8);
    left.append(&list);
    let empty = empty_panel(
        tr("No destination"),
        tr("Add YouTube, Twitch, Facebook or any RTMP or RTMPS server, with the stream key the platform gives you."),
    );
    // as tall as one destination of the design; it does not grow (the page's height belongs to nothing here)
    empty.set_size_request(-1, 116);
    empty.set_vexpand(false);
    left.append(&empty);
    let add = gtk::MenuButton::builder().css_classes(["after-btn"]).halign(gtk::Align::Start).build();
    {
        let r = hbox(6);
        r.append(&icon("plus", 14, &["text2"]));
        r.append(&label(tr("Add destination"), &["t12", "medium"]));
        add.set_child(Some(&r));
    }
    left.append(&add);
    let note = wrap("", &["t11", "muted"]);
    left.append(&note);
    let how_caps = caps(tr("How it works"));
    how_caps.set_margin_top(8);
    left.append(&how_caps);
    let how = hbox(12);
    how.set_homogeneous(true);
    for (t, d) in [
        (tr("Encode once"), tr("Every destination gets the recording's own video; the sound is mixed and encoded to AAC once.")),
        (tr("Reconnects by itself"), tr("A destination that drops tries again in 1, 2, 4… up to 30 s; the others go on.")),
        (tr("The recording never waits"), tr("A slow connection loses frames up to the next keyframe; the file is untouched.")),
    ] {
        let c = vbox(6);
        c.add_css_class("perf-panel");
        c.append(&label(t, &["t12", "semibold"]));
        c.append(&wrap(d, &["t11", "muted"]));
        how.append(&c);
    }
    left.append(&how);
    body.append(&left);
    main.append(&body);

    let right = vbox(0);
    right.add_css_class("dir-side");
    right.set_size_request(440, -1);
    right.set_hexpand(false);
    let why = tr("Not in the engine yet.");
    let title = |text: &str, top: i32| {
        let l = label(text, &["t14", "semibold"]);
        line_height(&l, 17);
        l.set_margin_top(top);
        l
    };
    right.append(&title(tr("Bandwidth test"), 0));
    let bsub = label(why, &["t11", "muted"]);
    line_height(&bsub, 13);
    bsub.set_margin_top(3);
    right.append(&bsub);
    // the result's box of the design (84 px), empty until the test exists
    let result = vbox(0);
    result.add_css_class("perf-panel");
    result.set_size_request(-1, 84);
    result.set_margin_top(11);
    let none = label("—", &["t20", "semibold", "dim"]);
    none.set_halign(gtk::Align::Start);
    result.append(&none);
    right.append(&result);
    let gov = hbox(8);
    gov.set_margin_top(20);
    let gt = title(tr("Quality governor"), 0);
    gt.set_hexpand(true);
    gov.append(&gt);
    gov.append(&label(tr("Automatic"), &["t12", "medium", "text2"]));
    let auto = gtk::Switch::builder().sensitive(false).valign(gtk::Align::Center).css_classes(["toggle30"]).build();
    auto.set_tooltip_text(Some(why));
    gov.append(&auto);
    right.append(&gov);
    let gtext =
        wrap(tr("When the network is short, the live would drop quality first and the recording never: not in the engine yet."), &["t11", "muted"]);
    gtext.set_margin_top(9);
    right.append(&gtext);
    let rec = vbox(4);
    rec.add_css_class("perf-panel");
    rec.add_css_class("perf-capacity");
    rec.set_margin_top(16);
    rec.append(&label(tr("Recording untouched"), &["t12", "semibold"]));
    rec.append(&wrap(tr("The recording keeps its own quality and encoder, whatever the live does."), &["t11", "text2"]));
    right.append(&rec);
    main.append(&right);
    crate::ui::widgets::reflow(&main, 1200, vec![(right.clone().upcast(), 440)]);
    root.append(&main);

    let rows: Rc<RefCell<Vec<Row>>> = Rc::new(RefCell::new(Vec::new()));
    let live_on = Rc::new(Cell::new(false));
    let path = store_path();
    let save = {
        let (rows, path, note) = (rows.clone(), path.clone(), note.clone());
        Rc::new(move || {
            let list: Vec<Dest> = rows.borrow().iter().map(Row::dest).collect();
            if let Err(e) = save_to(&path, &list) {
                note.set_label(&trf("The destinations could not be saved: {why}", &[("why", e.to_string())]));
            }
        })
    };
    let refresh_count = {
        let (rows, count, empty, add) = (rows.clone(), count.clone(), empty.clone(), add.clone());
        Rc::new(move || {
            let n = rows.borrow().len();
            count.set_label(&trf("Destinations ({n})", &[("n", n.to_string())]).to_uppercase());
            empty.set_visible(n == 0);
            add.set_sensitive(n < MAX);
        })
    };
    type AddRow = Rc<dyn Fn(Dest)>;
    let add_row: Rc<RefCell<Option<AddRow>>> = Rc::new(RefCell::new(None));
    {
        let (rows, list, save, refresh_count, live_on) = (rows.clone(), list.clone(), save.clone(), refresh_count.clone(), live_on.clone());
        let f: AddRow = Rc::new(move |d: Dest| {
            let root = vbox(6);
            root.add_css_class("perf-panel");
            let top = hbox(8);
            let on = gtk::Switch::builder().active(d.on).valign(gtk::Align::Center).tooltip_text(tr("Goes live with the others")).build();
            top.append(&on);
            let name = gtk::Entry::builder().text(&d.name).placeholder_text(tr("Name")).hexpand(true).build();
            top.append(&name);
            let remove = gtk::Button::builder().css_classes(["after-btn", "icon"]).tooltip_text(tr("Remove")).build();
            remove.set_child(Some(&icon("close", 14, &["text2"])));
            top.append(&remove);
            root.append(&top);
            let url = gtk::Entry::builder().text(&d.url).placeholder_text("rtmp://servidor/app").build();
            root.append(&url);
            let key = gtk::PasswordEntry::builder().text(&d.key).placeholder_text(tr("Stream key")).show_peek_icon(true).build();
            root.append(&key);
            let state = label(tr("Off"), &["t11", "muted"]);
            state.set_wrap(true);
            state.set_xalign(0.0);
            root.append(&state);
            list.append(&root);
            for e in [name.upcast_ref::<gtk::Editable>(), url.upcast_ref(), key.upcast_ref()] {
                let save = save.clone();
                e.connect_changed(move |_| save());
            }
            {
                let save = save.clone();
                on.connect_active_notify(move |_| save());
            }
            {
                let (rows, list, root, save, refresh_count, live_on) =
                    (rows.clone(), list.clone(), root.clone(), save.clone(), refresh_count.clone(), live_on.clone());
                remove.connect_clicked(move |_| {
                    if live_on.get() {
                        return;
                    }
                    rows.borrow_mut().retain(|r| r.root != root);
                    list.remove(&root);
                    save();
                    refresh_count();
                });
            }
            rows.borrow_mut().push(Row { root, on, name, url, key, state });
            refresh_count();
        });
        *add_row.borrow_mut() = Some(f);
    }
    // the menu of platforms
    {
        let pop = gtk::Popover::new();
        let items = vbox(2);
        for (name, url) in PRESETS {
            let b =
                gtk::Button::builder().label(if name == "RTMP" { tr("Another server (RTMP or RTMPS)") } else { name }).css_classes(["flat"]).build();
            let (add_row, pop, save) = (add_row.clone(), pop.clone(), save.clone());
            b.connect_clicked(move |_| {
                pop.popdown();
                if let Some(f) = add_row.borrow().as_ref() {
                    f(Dest {
                        name: if name == "RTMP" { String::new() } else { name.to_string() },
                        url: url.to_string(),
                        key: String::new(),
                        on: true,
                    });
                }
                save();
            });
            items.append(&b);
        }
        items.append(&wrap(tr("Kick, Instagram and others: copy the server address from the platform's dashboard."), &["t11", "muted"]));
        pop.set_child(Some(&items));
        add.set_popover(Some(&pop));
    }
    if let Some(f) = add_row.borrow().as_ref() {
        for d in load_from(&path) {
            f(d);
        }
    }
    refresh_count();

    let set_live = {
        let (live_on, go_label, chip, rows, add) = (live_on.clone(), go_label.clone(), chip.clone(), rows.clone(), add.clone());
        Rc::new(move |on: bool| {
            live_on.set(on);
            set_badge(on);
            go_label.set_label(if on { tr("End live") } else { tr("Go live") });
            chip.set_label(if on { tr("On air") } else { tr("Off the air") });
            if on {
                chip.add_css_class("live");
            } else {
                chip.remove_css_class("live");
            }
            add.set_sensitive(!on && rows.borrow().len() < MAX);
            for r in rows.borrow().iter() {
                for w in [r.on.upcast_ref::<gtk::Widget>(), r.name.upcast_ref(), r.url.upcast_ref(), r.key.upcast_ref()] {
                    w.set_sensitive(!on);
                }
            }
        })
    };
    // the states, every second while on the air (a recording that ends takes the live with it)
    let show = {
        let (rows, set_live, live_on) = (rows.clone(), set_live.clone(), live_on.clone());
        Rc::new(move |v: &Value| {
            let list = v["live"].as_array().cloned().unwrap_or_default();
            if list.is_empty() {
                // no live (the recording ended, and the live with it): no row says it is on the air
                if live_on.get() {
                    set_live(false);
                }
                for r in rows.borrow().iter() {
                    r.state.set_label(tr("Off"));
                }
                return;
            }
            let rows = rows.borrow();
            let mut sent = list.iter();
            for r in rows.iter().filter(|r| r.on.is_active()) {
                if let Some(s) = sent.next() {
                    r.state.set_label(&status_line(s));
                }
            }
        })
    };
    // a live may be on already (the app opened again during one): the engine says, at once
    {
        let (set_live, show, note) = (set_live.clone(), show.clone(), note.clone());
        let (tx, rx) = async_channel::bounded(1);
        std::thread::spawn(move || {
            let _ = tx.send_blocking(call("live.status", Duration::from_secs(2)));
        });
        glib::spawn_future_local(async move {
            if let Ok(Ok(v)) = rx.recv().await {
                if is_on(&v) {
                    set_live(true);
                    show(&v);
                } else if v["ended"].is_string() {
                    // ended by the engine while the app was away (it closed or froze): said so
                    note.set_label(&ended_note(&v));
                }
            }
        });
    }
    {
        let (live_on, show, set_live, note) = (live_on.clone(), show.clone(), set_live.clone(), note.clone());
        let busy = Rc::new(Cell::new(false));
        glib::timeout_add_seconds_local(1, move || {
            if live_on.get() && !busy.get() {
                busy.set(true);
                let (show, busy, set_live, note, live_on) = (show.clone(), busy.clone(), set_live.clone(), note.clone(), live_on.clone());
                let (tx, rx) = async_channel::bounded(1);
                std::thread::spawn(move || {
                    let _ = tx.send_blocking(call("live.status", Duration::from_secs(2)));
                });
                glib::spawn_future_local(async move {
                    if let Ok(Ok(v)) = rx.recv().await {
                        let was_on = live_on.get();
                        show(&v);
                        // it ended elsewhere (the recording stopped, the engine ended it): said so, and why
                        if !is_on(&v) {
                            set_live(false);
                            if was_on {
                                note.set_label(&ended_note(&v));
                            }
                        }
                    }
                    busy.set(false);
                });
            }
            glib::ControlFlow::Continue
        });
    }
    {
        let (rows, note, live_on, set_live, show, save) = (rows.clone(), note.clone(), live_on.clone(), set_live.clone(), show.clone(), save.clone());
        go.connect_clicked(move |btn| {
            btn.set_sensitive(false);
            let btn = btn.clone();
            let (note, set_live, show) = (note.clone(), set_live.clone(), show.clone());
            if live_on.get() {
                let (tx, rx) = async_channel::bounded(1);
                std::thread::spawn(move || {
                    let _ = tx.send_blocking(call("live.stop", Duration::from_secs(15)));
                });
                glib::spawn_future_local(async move {
                    match rx.recv().await {
                        Ok(Ok(v)) => {
                            set_live(false);
                            show(&v);
                            note.set_label("");
                        }
                        Ok(Err(e)) => note.set_label(&e),
                        Err(_) => {}
                    }
                    btn.set_sensitive(true);
                });
                return;
            }
            save();
            let chosen: Vec<Dest> = rows.borrow().iter().map(Row::dest).filter(|d| d.on).collect();
            if chosen.is_empty() || chosen.iter().any(|d| d.key.is_empty() || d.url.len() <= "rtmp://".len()) {
                note.set_label(tr("Each destination that goes live needs its address and its stream key."));
                btn.set_sensitive(true);
                return;
            }
            let destinations = json!(chosen
                .iter()
                .map(|d| json!({"name": if d.name.is_empty() { d.url.clone() } else { d.name.clone() }, "url": d.url, "key": d.key}))
                .collect::<Vec<_>>());
            let (tx, rx) = async_channel::bounded(1);
            if ask.try_send(Ask { destinations, reply: tx }).is_err() {
                btn.set_sensitive(true);
                return;
            }
            note.set_label(tr("Going live…"));
            glib::spawn_future_local(async move {
                match rx.recv().await {
                    Ok(Ok(v)) => {
                        set_live(true);
                        show(&v);
                        note.set_label(tr("On the air with the recording. Ending the recording ends the live."));
                    }
                    Ok(Err(e)) if e == tr("No recording is running") => note.set_label(tr("Start a recording first: the live goes out with it.")),
                    Ok(Err(e)) => note.set_label(&e),
                    Err(_) => {}
                }
                btn.set_sensitive(true);
            });
        });
    }
    (root, LiveControls { go, note })
}

#[cfg(test)]
mod tests {
    /// The key never shows in a debug print; a live is on while any destination is not stopped.
    #[test]
    fn the_key_stays_out_and_the_state_is_read() {
        let d = Dest { name: "YouTube".into(), url: "rtmps://a/live2".into(), key: "segredo-123".into(), ..Dest::default() };
        assert!(!format!("{d:?}").contains("segredo"));
        assert!(is_on(&serde_json::json!({"live": [{"state": "stopped"}, {"state": "live"}]})));
        assert!(!is_on(&serde_json::json!({"live": [{"state": "stopped"}]})));
        assert!(!is_on(&serde_json::json!({"live": []})));
    }

    /// A live the person did not end says why it ended: the engine's reason, or the recording's end, or its
    /// destinations'.
    #[test]
    fn a_live_that_ended_by_itself_says_why() {
        let why = "A transmissão acabou: o Kalango Cast fechou";
        assert_eq!(ended_note(&json!({"live": [], "ended": why})), why);
        assert_eq!(ended_note(&json!({"live": [], "ended": "<b>x</b>"})), cast_core::text::escape_unsafe("<b>x</b>"), "shown as text");
        assert_eq!(ended_note(&json!({"live": [], "ended": null})), tr("The live ended with the recording."));
        assert_eq!(
            ended_note(&json!({"live": [{"state": "stopped", "error": "refused"}]})),
            tr("The live ended: no destination is on the air any more.")
        );
    }
    use super::*;

    #[test]
    fn states_read_like_the_design() {
        let live = json!({"state": "live", "kbps": 6200, "live_s": 65.0, "dropped": 0});
        assert_eq!(status_line(&live), trf("On air · {rate} · {time}", &[("rate", "6,2 Mbit/s".into()), ("time", "1:05".into())]));
        let lossy = json!({"state": "live", "kbps": 800, "live_s": 3725.0, "dropped": 4});
        assert!(status_line(&lossy).contains("1:02:05"));
        assert!(status_line(&lossy).contains("800 kbit/s"));
        assert!(status_line(&lossy).contains('4'));
        assert!(status_line(&json!({"state": "reconnecting", "error": "Connection refused"})).contains("Connection refused"));
        assert_eq!(status_line(&json!({"state": "stopped"})), tr("Off"));
        assert!(
            status_line(&json!({"state": "live", "kbps": 1, "live_s": 1.0, "warning": "AAC: sem codificador"})).ends_with("AAC: sem codificador"),
            "a warning is shown, not hidden by the state"
        );
        assert!(PRESETS.iter().filter(|(n, _)| *n != "RTMP").all(|(_, u)| u.starts_with("rtmps://")), "the platforms' keys go over TLS");
    }

    #[test]
    fn destinations_are_kept_in_a_private_file() {
        let dir = std::env::temp_dir().join(format!("kalango-cast-broadcast-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let path = dir.join("kalango").join("cast").join("transmissao.json");
        let list = vec![
            Dest { name: "YouTube".into(), url: PRESETS[0].1.into(), key: "k".into(), on: true },
            Dest { name: "Twitch".into(), url: PRESETS[1].1.into(), key: "t".into(), on: false },
        ];
        save_to(&path, &list).unwrap();
        assert_eq!(std::fs::metadata(&path).unwrap().permissions().mode() & 0o777, 0o600);
        assert_eq!(load_from(&path), list);
        // a link in its place is not followed
        std::fs::remove_file(&path).unwrap();
        std::os::unix::fs::symlink("/etc/passwd", &path).unwrap();
        assert!(load_from(&path).is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
