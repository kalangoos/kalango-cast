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
    private_write(path, &serde_json::to_vec_pretty(list).map_err(std::io::Error::other)?)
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
    /// The page's "Go live" / "End live" (the Control page's Ctrl+Shift+L presses it).
    static GO: RefCell<Option<gtk::Button>> = const { RefCell::new(None) };
}

/// Ctrl+Shift+L: "Go live" or "End live", as a click on the page's button when it can be clicked (whether it was).
pub fn toggle_live() -> bool {
    GO.with(|g| match g.borrow().as_ref() {
        Some(b) if b.is_sensitive() => {
            b.emit_clicked();
            true
        }
        _ => false,
    })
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
    /// The quality governor's ask (`{"kbps": top rate or 0}`; the app adds what the profile keeps), or None: the live
    /// carries the recording's own video.
    pub governor: Option<Value>,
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

/// The page's own choices, beside the destinations (`transmissao-ajustes.json`, private like them): whether the live
/// has its own encoder under the quality governor, its top bitrate (0: automatic), and the last bandwidth test.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Settings {
    #[serde(default = "on")]
    pub governor: bool,
    #[serde(default)]
    pub kbps: u32,
    #[serde(default)]
    pub last_test: Option<Value>,
}

impl Default for Settings {
    fn default() -> Settings {
        Settings { governor: true, kbps: 0, last_test: None }
    }
}

fn settings_path() -> PathBuf {
    glib::user_config_dir().join("kalango").join("cast").join("transmissao-ajustes.json")
}

/// The settings kept (the defaults when the file is missing, not ours or not readable).
pub fn load_settings_from(path: &std::path::Path) -> Settings {
    let Ok(meta) = std::fs::symlink_metadata(path) else { return Settings::default() };
    if !meta.is_file() || meta.len() > 64 << 10 {
        return Settings::default();
    }
    std::fs::read_to_string(path).ok().and_then(|t| serde_json::from_str(&t).ok()).unwrap_or_default()
}

/// Keeps the settings in a private file (0600, written beside and renamed, never through a link).
pub fn save_settings_to(path: &std::path::Path, s: &Settings) -> std::io::Result<()> {
    private_write(path, &serde_json::to_vec_pretty(s).map_err(std::io::Error::other)?)
}

fn private_write(path: &std::path::Path, body: &[u8]) -> std::io::Result<()> {
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
        let _ = std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700));
    }
    let tmp = path.with_extension("json.tmp");
    let _ = std::fs::remove_file(&tmp);
    let mut f = std::fs::OpenOptions::new().write(true).create_new(true).mode(0o600).custom_flags(libc::O_NOFOLLOW).open(&tmp)?;
    f.write_all(body)?;
    f.sync_all()?;
    std::fs::rename(tmp, path)
}

/// What the result's box says of a bandwidth test (the engine's `live.test` report): the headline, the line under the
/// bar, the share of the connection the live would use (0..1) and the suggestion (kbit/s, 0 when there is none).
/// `live_kbps`: the live's top video rate (0: automatic, up to [`AUTO_TOP_KBPS`]); each destination carries it.
pub fn test_summary(report: &Value, live_kbps: u32) -> (String, String, f64, u32) {
    let total = report["total_kbps"].as_u64().unwrap_or(0) as u32;
    let dests = report["destinations"].as_array().cloned().unwrap_or_default();
    let ok: Vec<&Value> = dests.iter().filter(|d| d["error"].is_null()).collect();
    if total == 0 || ok.is_empty() {
        let why = dests.iter().find_map(|d| d["error"].as_str().map(|e| format!("{}: {e}", d["name"].as_str().unwrap_or(""))));
        return (tr("The test did not get through").to_string(), why.map(|w| cast_core::text::escape_unsafe(&w)).unwrap_or_default(), 0.0, 0);
    }
    let steady = ok.iter().all(|d| d["stable"] == json!(true));
    let capped = ok.iter().any(|d| d["capped"] == json!(true));
    let args = [("rate", rate_text(u64::from(total))), ("how", if steady { tr("steady") } else { tr("unsteady") }.to_string())];
    let head = if capped { trf("At least {rate} of upload · {how}", &args) } else { trf("{rate} of upload · {how}", &args) };
    let per = u64::from(if live_kbps > 0 { live_kbps } else { AUTO_TOP_KBPS }) + 160;
    let using = per * ok.len() as u64;
    let share = using as f64 / f64::from(total);
    let suggested = report["suggested_kbps"].as_u64().unwrap_or(0) as u32;
    let args = [("use", rate_text(using)), ("pct", format!("{:.0}", share * 100.0)), ("sug", rate_text(u64::from(suggested)))];
    let mut line = if share > 1.0 {
        trf("The live would need {use} ({pct} %): more than this connection carries · suggested: {sug} per destination", &args)
    } else {
        trf("The live would use {use} ({pct} %) · suggested: {sug} per destination", &args)
    };
    // a destination that failed is said by name
    for d in dests.iter().filter(|d| !d["error"].is_null()) {
        line.push_str(&format!(
            " · {}",
            trf(
                "{name} failed: {why}",
                &[("name", d["name"].as_str().unwrap_or("").to_string()), ("why", d["error"].as_str().unwrap_or("").to_string())]
            )
        ));
    }
    (head, cast_core::text::escape_unsafe(&line), share, suggested)
}

/// The top rate a governed live uses when none was chosen (kbit/s): the engine's (cast_engine::governor::AUTO_TOP_KBPS).
pub const AUTO_TOP_KBPS: u32 = 6000;

/// The ladder's rows before a live (what each step does: the engine makes the real ones from the recording), as the
/// design draws them: number, title, what it is.
fn ladder_rows_generic() -> Vec<(String, String)> {
    vec![
        (tr("Everything at the top").into(), tr("The recording's picture and frames · the top rate").into()),
        (tr("Less bitrate").into(), tr("70 %, then 50 % of the rate · the same picture").into()),
        (tr("Fewer frames a second").into(), tr("Half of them on the live (Gamer: fewer lines first)").into()),
        (tr("Fewer frames and lines").into(), tr("720p at the fewer frames").into()),
        (tr("Smaller picture").into(), tr("The last step before telling you").into()),
    ]
}

/// The ladder's rows of a live under way (the engine's rungs): "1080p60 · 6,0 Mbit/s" and what changed from the one above.
pub fn ladder_rows(rungs: &[Value]) -> Vec<(String, String)> {
    let mut out = Vec::new();
    for (i, r) in rungs.iter().enumerate() {
        let (h, f, k) = (r["height"].as_u64().unwrap_or(0), r["fps"].as_u64().unwrap_or(0), r["kbps"].as_u64().unwrap_or(0));
        let title = format!("{}p{} · {}", h, f, rate_text(k));
        let what = match i.checked_sub(1).and_then(|p| rungs.get(p)) {
            None => tr("Everything at the top").to_string(),
            Some(p) if p["height"] != r["height"] && p["fps"] != r["fps"] => tr("Fewer frames and lines").to_string(),
            Some(p) if p["height"] != r["height"] => tr("Fewer lines on the live").to_string(),
            Some(p) if p["fps"] != r["fps"] => tr("Fewer frames a second on the live").to_string(),
            Some(_) => tr("Less bitrate").to_string(),
        };
        out.push((title, what));
    }
    out
}

/// The right column: the bandwidth test and the quality governor.
#[derive(Clone)]
struct Side {
    root: gtk::Box,
    sub: gtk::Label,
    head: gtk::Label,
    bar: gtk::LevelBar,
    line: gtk::Label,
    use_it: gtk::Button,
    auto: gtk::Switch,
    gtext: gtk::Label,
    ladder: gtk::Box,
    rec_text: gtk::Label,
}

impl Side {
    fn new() -> Side {
        let root = vbox(0);
        root.add_css_class("dir-side");
        root.set_size_request(440, -1);
        root.set_hexpand(false);
        let title = |text: &str, top: i32| {
            let l = label(text, &["t14", "semibold"]);
            line_height(&l, 17);
            l.set_margin_top(top);
            l
        };
        root.append(&title(tr("Bandwidth test"), 0));
        let sub = wrap(tr("Not done yet · every destination that goes live, at the same time, for 6 s"), &["t11", "muted"]);
        sub.set_margin_top(3);
        root.append(&sub);
        // the result's box of the design (84 px)
        let result = vbox(6);
        result.add_css_class("perf-panel");
        result.set_size_request(-1, 84);
        result.set_margin_top(11);
        let head = label("—", &["t16", "semibold"]);
        head.set_halign(gtk::Align::Start);
        result.append(&head);
        let bar = gtk::LevelBar::builder().min_value(0.0).max_value(1.0).value(0.0).css_classes(["bw-bar"]).build();
        result.append(&bar);
        let line = wrap("", &["t11", "muted"]);
        result.append(&line);
        let use_it = gtk::Button::builder().css_classes(["after-btn"]).halign(gtk::Align::Start).visible(false).build();
        result.append(&use_it);
        root.append(&result);
        let gov = hbox(8);
        gov.set_margin_top(20);
        let gt = title(tr("Quality governor"), 0);
        gt.set_hexpand(true);
        gov.append(&gt);
        gov.append(&label(tr("Automatic"), &["t12", "medium", "text2"]));
        let auto = gtk::Switch::builder().valign(gtk::Align::Center).css_classes(["toggle30"]).build();
        gov.append(&auto);
        root.append(&gov);
        let gtext = wrap("", &["t11", "muted"]);
        gtext.set_margin_top(9);
        root.append(&gtext);
        let ladder = vbox(6);
        ladder.set_margin_top(12);
        root.append(&ladder);
        let rec = vbox(4);
        rec.add_css_class("perf-panel");
        rec.add_css_class("perf-capacity");
        rec.set_margin_top(16);
        rec.append(&label(tr("Recording untouched"), &["t12", "semibold"]));
        let rec_text = wrap(tr("The recording keeps its own quality and encoder, whatever the live does."), &["t11", "text2"]);
        rec.append(&rec_text);
        root.append(&rec);
        Side { root, sub, head, bar, line, use_it, auto, gtext, ladder, rec_text }
    }

    /// The governor's text and its ladder: the engine's rungs (`at` the one in use) while a governed live runs, the
    /// steps in words otherwise; nothing but the text when it is off.
    fn show_governor(&self, on: bool, live: Option<&Value>) {
        while let Some(c) = self.ladder.first_child() {
            self.ladder.remove(&c);
        }
        if !on {
            self.gtext.set_label(tr(
                "Off: the live carries the recording's own video (one encoder), and a slow connection loses frames up to the next keyframe.",
            ));
            return;
        }
        self.gtext.set_label(tr("When the connection is short, the live lowers its bitrate first, then its picture, and goes back up once the connection held. The recording is never touched."));
        let (rows, at) = match live.filter(|g| g["rungs"].is_array()) {
            Some(g) => (ladder_rows(g["rungs"].as_array().map_or(&[][..], |v| v.as_slice())), g["at"].as_u64().map(|a| a as usize)),
            None => (ladder_rows_generic(), None),
        };
        for (i, (t, d)) in rows.iter().enumerate() {
            let r = hbox(10);
            r.add_css_class("gov-row");
            if at == Some(i) {
                r.add_css_class("active");
            }
            let n = label(&i.to_string(), &["t11", "semibold", "gov-num"]);
            n.set_valign(gtk::Align::Center);
            r.append(&n);
            let col = vbox(2);
            col.append(&label(t, &["t12", "medium"]));
            let what = if at == Some(i) { format!("{d} · {}", tr("in use now")) } else { d.clone() };
            col.append(&label(&what, &["t11", "muted"]));
            r.append(&col);
            self.ladder.append(&r);
        }
        if live.is_some_and(|g| g["short"] == json!(true)) {
            self.gtext.set_label(tr("The connection carries less than the live's last step: the live loses frames now (the recording does not). Fewer destinations, or another network."));
        }
        if let Some(why) = live.and_then(|g| g["error"].as_str()) {
            self.gtext.set_label(&trf(
                "The live's own encoder could not run, the live carries the recording's video: {why}",
                &[("why", cast_core::text::escape_unsafe(why))],
            ));
        }
    }

    /// The result's box from a test report (and when it was made).
    fn show_test(&self, report: &Value, live_kbps: u32, governor: bool) {
        let (head, line, share, suggested) = test_summary(report, live_kbps);
        self.head.set_label(&head);
        self.head.remove_css_class("dim");
        self.bar.set_value(share.min(1.0));
        self.line.set_label(&line);
        // the suggestion is the governor's top rate (without it the live carries the recording's own video)
        self.use_it.set_visible(governor && suggested > 0 && suggested != live_kbps);
        self.use_it.set_label(&trf("Use {rate} on the live", &[("rate", rate_text(u64::from(suggested)))]));
        let when = report["at"]
            .as_i64()
            .and_then(|s| glib::DateTime::from_unix_local(s).ok())
            .and_then(|d| d.format("%H:%M").ok())
            .map(|s| s.to_string())
            .unwrap_or_default();
        let n = report["destinations"].as_array().map_or(0, Vec::len);
        let secs = report["seconds"].as_f64().unwrap_or(0.0).round() as u64;
        let args = [("when", when), ("s", secs.to_string()), ("n", n.to_string())];
        self.sub.set_label(&if n == 1 {
            trf("Done at {when} · {s} s · one destination", &args)
        } else {
            trf("Done at {when} · {s} s · {n} destinations at the same time", &args)
        });
    }
}

/// Asks the engine for a bandwidth test of `destinations` (blocking: run off the GTK thread).
fn bandwidth_test(destinations: Value) -> Result<Value, String> {
    let socket = crate::client::default_socket().ok_or_else(|| tr("not connected to the service").to_string())?;
    crate::client::call(&socket, "live.test", json!({"destinations": destinations, "seconds": 6}), Duration::from_secs(30)).map_err(|e| e.message())
}

/// Whether the platform of `url` publishes the test where people could see it (every one but Twitch, which has a test
/// mode).
pub fn test_is_visible(url: &str) -> bool {
    let host = url.split("://").nth(1).unwrap_or("").split(['/', ':']).next().unwrap_or("").to_ascii_lowercase();
    !(host == "twitch.tv" || host.ends_with(".twitch.tv") || host.ends_with(".contribute.live-video.net"))
}

pub fn page(ask: async_channel::Sender<Ask>) -> (gtk::Box, LiveControls) {
    let chip = label(tr("Off the air"), &["t11", "medium", "perf-chip"]);
    let test = gtk::Button::builder().css_classes(["after-btn"]).build();
    let test_label = label(tr("Test bandwidth"), &["t12", "medium"]);
    {
        let r = hbox(6);
        r.append(&icon("gauge", 14, &["text2"]));
        r.append(&test_label);
        test.set_child(Some(&r));
    }
    let go = gtk::Button::builder().css_classes(["after-btn", "primary"]).name("go-live").build();
    let go_label = label(tr("Go live"), &["t12", "medium"]);
    GO.with(|g| *g.borrow_mut() = Some(go.clone()));
    {
        let r = hbox(6);
        r.append(&icon("broadcast", 14, &[]));
        r.append(&go_label);
        go.set_child(Some(&r));
    }
    let root = page_root(header(
        tr("Streaming"),
        tr("One output, several destinations at once · the keys stay on this computer, in a private file"),
        &[chip.clone().upcast(), test.clone().upcast(), go.clone().upcast()],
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
        (tr("Encode once"), tr("Every destination gets the same video, the live's own encoder's (the recording's with the governor off); the sound is mixed and encoded to AAC once.")),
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

    let side = Side::new();
    main.append(&side.root);
    let right = side.root.clone();
    crate::ui::widgets::reflow(&main, 1200, vec![(right.clone().upcast(), 440)]);
    root.append(&main);

    let rows: Rc<RefCell<Vec<Row>>> = Rc::new(RefCell::new(Vec::new()));
    // the governor's choice and the last test, kept beside the destinations
    let spath = settings_path();
    let settings = Rc::new(RefCell::new(load_settings_from(&spath)));
    {
        let s = settings.borrow();
        side.auto.set_active(s.governor);
        side.show_governor(s.governor, None);
        if let Some(t) = &s.last_test {
            side.show_test(t, s.kbps, s.governor);
        }
    }
    let keep_settings = {
        let (settings, spath) = (settings.clone(), spath.clone());
        Rc::new(move || {
            let _ = save_settings_to(&spath, &settings.borrow());
        })
    };
    {
        let (settings, keep_settings, side2) = (settings.clone(), keep_settings.clone(), side.clone());
        side.auto.connect_active_notify(move |w| {
            settings.borrow_mut().governor = w.is_active();
            keep_settings();
            side2.show_governor(w.is_active(), None);
            let s = settings.borrow();
            if let Some(t) = &s.last_test {
                side2.show_test(t, s.kbps, s.governor);
            }
        });
    }
    {
        let (settings, keep_settings) = (settings.clone(), keep_settings.clone());
        let side2 = side.clone();
        side.use_it.connect_clicked(move |_| {
            let Some(t) = settings.borrow().last_test.clone() else { return };
            let suggested = t["suggested_kbps"].as_u64().unwrap_or(0) as u32;
            if suggested == 0 {
                return;
            }
            settings.borrow_mut().kbps = suggested;
            keep_settings();
            side2.show_test(&t, suggested, true);
        });
    }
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
        let (side, test, settings) = (side.clone(), test.clone(), settings.clone());
        Rc::new(move |on: bool| {
            live_on.set(on);
            set_badge(on);
            // the governor applies at the next live; a test would share the live's connection
            side.auto.set_sensitive(!on);
            test.set_sensitive(!on);
            if !on {
                side.show_governor(settings.borrow().governor, None);
                side.rec_text.set_label(tr("The recording keeps its own quality and encoder, whatever the live does."));
            }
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
        let (rows, set_live, live_on, side) = (rows.clone(), set_live.clone(), live_on.clone(), side.clone());
        Rc::new(move |v: &Value| {
            // the governor of a live under way: its rungs, the one in use, the live's own encoder
            if let Some(g) = v.get("governor").filter(|g| g.is_object()) {
                side.show_governor(true, Some(g));
                if let Some(a) = g.get("applied").filter(|a| a.is_object()) {
                    side.rec_text.set_label(&trf(
                        "The recording keeps its own encoder and quality; the live has its own ({encoder}), now {pic} at {rate}.",
                        &[
                            ("encoder", g["encoder"].as_str().unwrap_or("").to_string()),
                            ("pic", format!("{}p{}", a["height"].as_u64().unwrap_or(0), a["fps"].as_u64().unwrap_or(0))),
                            ("rate", rate_text(a["kbps"].as_u64().unwrap_or(0))),
                        ],
                    ));
                }
            }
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
        let settings = settings.clone();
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
            let governor = {
                let s = settings.borrow();
                s.governor.then(|| json!({"kbps": s.kbps}))
            };
            if ask.try_send(Ask { destinations, governor, reply: tx }).is_err() {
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
    // the bandwidth test: every destination that goes live, at once (the engine publishes a test picture to each)
    {
        let (rows, save, side, settings, keep_settings, test_label, note) =
            (rows.clone(), save.clone(), side.clone(), settings.clone(), keep_settings.clone(), test_label.clone(), note.clone());
        test.connect_clicked(move |btn| {
            save();
            let chosen: Vec<Dest> = rows.borrow().iter().map(Row::dest).filter(|d| d.on).collect();
            if chosen.is_empty() || chosen.iter().any(|d| d.key.is_empty() || d.url.len() <= "rtmp://".len()) {
                note.set_label(tr("Each destination that goes live needs its address and its stream key."));
                return;
            }
            let shown: Vec<String> = chosen.iter().filter(|d| test_is_visible(&d.url)).map(|d| if d.name.is_empty() { d.url.clone() } else { d.name.clone() }).collect();
            let destinations = json!(chosen
                .iter()
                .map(|d| json!({"name": if d.name.is_empty() { d.url.clone() } else { d.name.clone() }, "url": d.url, "key": d.key}))
                .collect::<Vec<_>>());
            btn.set_sensitive(false);
            test_label.set_label(tr("Testing…"));
            side.head.set_label(tr("Testing for 6 s…"));
            side.bar.set_value(0.0);
            side.use_it.set_visible(false);
            side.line.set_label(&if shown.is_empty() {
                tr("Twitch receives the test in its test mode: nothing is shown.").to_string()
            } else {
                trf(
                    "{names} receive a short test publication (a still test picture, no sound): a platform set to go live by itself on a stream shows it.",
                    &[("names", cast_core::text::escape_unsafe(&shown.join(", ")))],
                )
            });
            let (tx, rx) = async_channel::bounded(1);
            std::thread::spawn(move || {
                let _ = tx.send_blocking(bandwidth_test(destinations));
            });
            let (btn, side, settings, keep_settings, test_label) = (btn.clone(), side.clone(), settings.clone(), keep_settings.clone(), test_label.clone());
            glib::spawn_future_local(async move {
                match rx.recv().await {
                    Ok(Ok(mut report)) => {
                        report["at"] = json!(glib::DateTime::now_local().map(|d| d.to_unix()).unwrap_or(0));
                        let (kbps, governor) = (settings.borrow().kbps, settings.borrow().governor);
                        side.show_test(&report, kbps, governor);
                        settings.borrow_mut().last_test = Some(report);
                        keep_settings();
                    }
                    Ok(Err(e)) => {
                        side.head.set_label(tr("The test did not get through"));
                        side.line.set_label(&cast_core::text::escape_unsafe(&e));
                    }
                    Err(_) => {}
                }
                test_label.set_label(tr("Test bandwidth"));
                btn.set_sensitive(true);
            });
        });
    }
    (root, LiveControls { go, note })
}

/// The page's own rules: the governor's ladder (the rung in use as the design marks it) and the test's bar.
pub const CSS: &str = r#"
.gov-row { padding: 7px 10px; border-radius: 6px; border: 1px solid transparent; }
.gov-row.active { border-color: @k_gold; background: alpha(@k_gold, 0.08); }
.gov-row.active label.muted { color: @k_gold; }
.gov-num { min-width: 22px; min-height: 22px; border-radius: 11px; background: @k_surface2; }
.gov-row.active .gov-num { background: @k_gold; color: @k_bg; }
levelbar.bw-bar trough { min-height: 6px; border-radius: 3px; background: @k_surface2; border: none; }
levelbar.bw-bar block.filled { background: @k_accent; border-radius: 3px; border: none; }
levelbar.bw-bar block.empty { background: transparent; border: none; }
"#;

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

    /// The test's box says the engine's report as the design does: the upload, steady or not, the share the live would
    /// use with every destination, the suggestion; "at least" when the test hit its cap; a failed destination by name;
    /// nothing at all got through says why.
    #[test]
    fn a_test_report_reads_like_the_design() {
        let report = json!({"total_kbps": 20_000, "suggested_kbps": 7_300, "seconds": 6.2, "destinations": [
            {"name": "YouTube", "kbps": 12_000, "stable": true, "capped": false, "error": null},
            {"name": "Twitch", "kbps": 8_000, "stable": true, "capped": false, "error": null},
        ]});
        let (head, line, share, sug) = test_summary(&report, 6000);
        assert_eq!(head, trf("{rate} of upload · {how}", &[("rate", "20,0 Mbit/s".into()), ("how", tr("steady").into())]));
        assert!((share - 2.0 * 6160.0 / 20_000.0).abs() < 1e-9, "{share}");
        assert_eq!(sug, 7_300);
        assert!(line.contains("12,3 Mbit/s") && line.contains("62") && line.contains("7,3 Mbit/s"), "{line}");
        let capped = json!({"total_kbps": 54_000, "suggested_kbps": 40_000, "destinations": [{"name": "A", "kbps": 54_000, "stable": false, "capped": true, "error": null}]});
        assert_eq!(
            test_summary(&capped, 0).0,
            trf("At least {rate} of upload · {how}", &[("rate", "54,0 Mbit/s".into()), ("how", tr("unsteady").into())])
        );
        let half = json!({"total_kbps": 3_000, "suggested_kbps": 2_000, "destinations": [
            {"name": "A", "kbps": 3_000, "stable": true, "error": null}, {"name": "<b>B</b>", "kbps": 0, "error": "refused"}]});
        let (_, line, _, _) = test_summary(&half, 0);
        // (a label's text, never markup: a name is shown as it was typed)
        assert!(line.contains("refused") && line.contains("<b>B</b>"), "{line}");
        let none = json!({"total_kbps": 0, "destinations": [{"name": "A", "kbps": 0, "error": "Connection refused"}]});
        let (head, line, share, sug) = test_summary(&none, 0);
        assert_eq!((head.as_str(), share, sug), (tr("The test did not get through"), 0.0, 0));
        assert!(line.contains("Connection refused"));
    }

    /// The ladder of a live under way says each rung's picture and rate, and what changed from the one above.
    #[test]
    fn the_ladder_rows_say_what_each_step_gives() {
        let r = |h: u32, f: u32, k: u32| json!({"width": h * 16 / 9, "height": h, "fps": f, "kbps": k});
        let rows = ladder_rows(&[r(1080, 60, 6000), r(1080, 60, 4200), r(1080, 30, 2400), r(720, 30, 1680), r(540, 30, 1080)]);
        assert_eq!(rows[0], ("1080p60 · 6,0 Mbit/s".to_string(), tr("Everything at the top").to_string()));
        assert_eq!(rows[1].1, tr("Less bitrate"));
        assert_eq!(rows[2].1, tr("Fewer frames a second on the live"));
        assert_eq!(rows[3].1, tr("Fewer lines on the live"));
        assert_eq!(rows[4].0, "540p30 · 1,1 Mbit/s");
        assert_eq!(ladder_rows_generic().len(), 5);
    }

    #[test]
    fn only_twitch_tests_where_nobody_sees_it() {
        assert!(!test_is_visible("rtmps://live.twitch.tv:443/app"));
        assert!(!test_is_visible("rtmp://sao03.contribute.live-video.net/app"));
        assert!(test_is_visible("rtmps://a.rtmps.youtube.com:443/live2"));
        assert!(test_is_visible("rtmp://twitch.tv.example.net/app"), "a host that only starts like Twitch's");
    }

    /// The page's settings are private like the destinations; a missing or broken file is the defaults (the governor on).
    #[test]
    fn settings_are_kept_in_a_private_file() {
        let dir = std::env::temp_dir().join(format!("kalango-cast-broadcast-settings-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let path = dir.join("kalango").join("cast").join("transmissao-ajustes.json");
        assert_eq!(load_settings_from(&path), Settings::default());
        assert!(Settings::default().governor);
        let s = Settings { governor: false, kbps: 4500, last_test: Some(json!({"total_kbps": 9000})) };
        save_settings_to(&path, &s).unwrap();
        assert_eq!(std::fs::metadata(&path).unwrap().permissions().mode() & 0o777, 0o600);
        assert_eq!(load_settings_from(&path), s);
        std::fs::write(&path, "not json").unwrap();
        assert_eq!(load_settings_from(&path), Settings::default());
        std::fs::remove_file(&path).unwrap();
        std::os::unix::fs::symlink("/etc/passwd", &path).unwrap();
        assert_eq!(load_settings_from(&path), Settings::default(), "a link in its place is not followed");
        let _ = std::fs::remove_dir_all(&dir);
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
