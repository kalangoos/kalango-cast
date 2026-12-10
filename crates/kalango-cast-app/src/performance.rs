//! "Desempenho" (page "34 · Kalango Cast", frame "Desempenho"): what the recording costs, read live. The indicators and
//! the frame path come from the engine's `record.status` while it records; GPU and VRAM from NVML, CPU from
//! `/proc/stat` (sampled each second while the page is open); the encoders from `cast_encode::probe`; the capacity
//! test runs real encoder sessions (`cast_encode::capacity`); the energy profile is power-profiles-daemon's, or (with no
//! such service) the app's own: how fast the Studio's preview runs.

use std::cell::{Cell, RefCell};
use std::collections::VecDeque;
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

use cast_core::{tr, trf, EncoderKind, VideoCodec};
use cast_encode::capacity::{self, Verdict};
use gtk::prelude::*;
use gtk::{gio, glib};
use serde_json::{json, Value};

use crate::ui::widgets::{hbox, icon, label, line_height, spacer, vbox};

/// One second of readings.
#[derive(Clone, Debug, Default)]
struct Sample {
    cpu: Option<f64>,
    gpu: Option<u32>,
    vram: Option<(u64, u64)>,
    gpu_name: String,
    /// The engine's `record.status` while it records.
    status: Option<Value>,
    /// Its `live.status` while it records.
    live: Option<Value>,
}

/// The whole machine's CPU use between two `/proc/stat` reads.
struct CpuMeter {
    last: Option<(u64, u64)>,
}

impl CpuMeter {
    fn read() -> Option<(u64, u64)> {
        let stat = std::fs::read_to_string("/proc/stat").ok()?;
        let line = stat.lines().next()?;
        let v: Vec<u64> = line.split_whitespace().skip(1).filter_map(|x| x.parse().ok()).collect();
        let idle = v.get(3)? + v.get(4).copied().unwrap_or(0);
        Some((v.iter().sum(), idle))
    }

    fn sample(&mut self) -> Option<f64> {
        let now = Self::read()?;
        let out = self.last.and_then(|(t0, i0)| {
            let (dt, di) = (now.0.saturating_sub(t0), now.1.saturating_sub(i0));
            (dt > 0).then(|| 100.0 * (dt - di.min(dt)) as f64 / dt as f64)
        });
        self.last = Some(now);
        out
    }
}

fn engine_status() -> Option<Value> {
    let socket = crate::client::default_socket()?;
    let v = crate::client::call(&socket, "record.status", json!({}), Duration::from_millis(800)).ok()?;
    (v.get("recording") == Some(&json!(true))).then_some(v)
}

fn live_status() -> Option<Value> {
    let socket = crate::client::default_socket()?;
    crate::client::call(&socket, "live.status", json!({}), Duration::from_millis(800)).ok()
}

/// Samples every second until `stop`.
fn sampler(stop: Arc<AtomicBool>, tx: async_channel::Sender<Sample>) {
    std::thread::spawn(move || {
        let nvml = cast_encode::nvml::Nvml::open();
        let mut cpu = CpuMeter { last: None };
        cpu.sample();
        while !stop.load(Ordering::Acquire) {
            std::thread::sleep(Duration::from_secs(1));
            let (gpu, _) = nvml.as_ref().map(|n| n.sample()).unwrap_or((None, None));
            let status = engine_status();
            let s = Sample {
                live: status.as_ref().and_then(|_| live_status()),
                cpu: cpu.sample(),
                gpu,
                vram: nvml.as_ref().and_then(|n| n.memory()),
                gpu_name: nvml.as_ref().map(|n| n.name.clone()).unwrap_or_default(),
                status,
            };
            if tx.send_blocking(s).is_err() {
                break;
            }
        }
    });
}

fn codec_name(c: &VideoCodec) -> &'static str {
    match c {
        VideoCodec::H264 => "H.264",
        _ => "HEVC",
    }
}

fn kind_name(k: EncoderKind) -> &'static str {
    match k {
        EncoderKind::Nvenc => "NVENC",
        EncoderKind::Vaapi => "VA-API",
        EncoderKind::Openh264 => "OpenH264",
    }
}

fn s(v: &Value, k: &str) -> String {
    v.get(k).and_then(Value::as_str).unwrap_or_default().to_string()
}

fn f(v: &Value, k: &str) -> f64 {
    v.get(k).and_then(Value::as_f64).unwrap_or(0.0)
}

fn decimal(x: f64, places: usize) -> String {
    format!("{x:.places$}").replace('.', ",")
}

fn gb(bytes: u64) -> String {
    decimal(bytes as f64 / 1e9, 1)
}

fn wrap(text: &str, classes: &[&str]) -> gtk::Label {
    let l = label(text, classes);
    l.set_wrap(true);
    l.set_max_width_chars(1);
    l.set_hexpand(true);
    l
}

fn caps(text: &str) -> gtk::Label {
    label(&text.to_uppercase(), &["t11", "semibold", "muted", "caps"])
}

/// An indicator card: (value, sub) labels to update.
fn indicator(title: &str, ic: &'static str) -> (gtk::Box, gtk::Label, gtk::Label) {
    let c = vbox(0);
    c.add_css_class("perf-card");
    c.set_hexpand(true);
    let h = hbox(8);
    h.append(&icon(ic, 16, &["muted-fg"]));
    let t = label(title, &["t11", "medium", "muted"]);
    line_height(&t, 13);
    h.append(&t);
    c.append(&h);
    let value = label("—", &["t20", "semibold"]);
    line_height(&value, 24);
    value.set_margin_top(8);
    c.append(&value);
    let sub = label("", &["t11", "muted"]);
    line_height(&sub, 13);
    sub.set_margin_top(4);
    // whole, on two lines in a narrow window
    sub.set_wrap(true);
    sub.set_wrap_mode(gtk::pango::WrapMode::WordChar);
    sub.set_xalign(0.0);
    sub.set_max_width_chars(1);
    sub.set_hexpand(true);
    c.append(&sub);
    (c, value, sub)
}

/// A frame path stage: (card, sub, value).
fn stage(title: &str) -> (gtk::Box, gtk::Label, gtk::Label) {
    let c = vbox(0);
    c.add_css_class("perf-stage");
    c.set_hexpand(true);
    // every text ellipsizes and asks for one character: the five stages share the row equally, as drawn
    let fit = |l: &gtk::Label, h: i32| {
        line_height(l, h);
        l.set_ellipsize(gtk::pango::EllipsizeMode::End);
        l.set_max_width_chars(1);
        l.set_hexpand(true);
    };
    let t = label(title, &["t13", "semibold"]);
    fit(&t, 16);
    c.append(&t);
    let sub = label("", &["t11", "muted"]);
    fit(&sub, 13);
    sub.set_margin_top(4);
    c.append(&sub);
    let value = label("—", &["t12", "semibold", "mono"]);
    fit(&value, 16);
    value.set_margin_top(5);
    c.append(&value);
    (c, sub, value)
}

/// A 60-second line chart in the widget's CSS colour; values 0…`max`.
fn chart(data: Rc<RefCell<VecDeque<f64>>>, max: Rc<Cell<f64>>, color_class: &str) -> gtk::DrawingArea {
    let d = gtk::DrawingArea::new();
    d.add_css_class(color_class);
    d.set_vexpand(true);
    d.set_draw_func(move |w, cr, width, height| {
        let c = w.color();
        let (wf, hf) = (f64::from(width), f64::from(height));
        let data = data.borrow();
        if data.len() < 2 {
            return;
        }
        let top = max.get().max(1e-6);
        cr.set_source_rgba(f64::from(c.red()), f64::from(c.green()), f64::from(c.blue()), 1.0);
        cr.set_line_width(1.5);
        let step = wf / 59.0;
        let x0 = wf - step * (data.len() - 1) as f64;
        for (i, v) in data.iter().enumerate() {
            let (x, y) = (x0 + step * i as f64, hf - 2.0 - (v / top).clamp(0.0, 1.0) * (hf - 4.0));
            if i == 0 {
                cr.move_to(x, y);
            } else {
                cr.line_to(x, y);
            }
        }
        let _ = cr.stroke();
    });
    d
}

/// A minute of readings.
type Series = Rc<RefCell<VecDeque<f64>>>;
/// Lists the encoders, marking the one in use.
type FillEncoders = Rc<dyn Fn(Option<&str>)>;
/// Shows the Composition and Live stages: (sources as GPU memory, the `live.status` answer).
type ShowStages = Rc<dyn Fn(bool, Option<&Value>)>;

fn graph_panel(title: &str, color_class: &str) -> (gtk::Box, gtk::Label, Series, Rc<Cell<f64>>, gtk::DrawingArea) {
    let p = vbox(0);
    p.add_css_class("perf-panel");
    p.add_css_class("perf-graph");
    p.set_hexpand(true);
    p.set_size_request(-1, 150);
    let h = hbox(8);
    let t = label(title, &["t13", "semibold"]);
    line_height(&t, 16);
    h.append(&t);
    h.append(&spacer());
    let value = label("—", &["t13", "semibold", color_class]);
    line_height(&value, 16);
    h.append(&value);
    p.append(&h);
    let data = Rc::new(RefCell::new(VecDeque::with_capacity(60)));
    let max = Rc::new(Cell::new(100.0));
    let d = chart(data.clone(), max.clone(), color_class);
    d.add_css_class("perf-chart");
    d.set_vexpand(false);
    d.set_content_height(60);
    d.set_margin_top(32);
    p.append(&d);
    let last = label(tr("last 60 s"), &["t10", "dim"]);
    line_height(&last, 12);
    last.set_margin_top(10);
    p.append(&last);
    (p, value, data, max, d)
}

fn push(data: &Rc<RefCell<VecDeque<f64>>>, v: f64) {
    let mut d = data.borrow_mut();
    if d.len() == 60 {
        d.pop_front();
    }
    d.push_back(v);
}

/// The capacity test's sizes and session counts (+0, +2, +4 ISO tracks).
const SIZES: [(u32, u32, &str); 3] = [(1280, 720, "720p60"), (1920, 1080, "1080p60"), (2560, 1440, "1440p60")];
const SESSIONS: [u32; 3] = [1, 3, 5];

/// A capacity test's result, kept between runs.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Capacity {
    pub when: i64,
    pub encoder: String,
    /// (size index, sessions index) → frames per second per session.
    pub fps: Vec<(usize, usize, f64)>,
    /// GPU use while testing, %.
    pub gpu_peak: Option<u32>,
}

fn capacity_path() -> std::path::PathBuf {
    glib::user_config_dir().join("kalango").join("cast").join("capacidade.json")
}

impl Capacity {
    fn to_json(&self) -> Value {
        json!({"when": self.when, "encoder": self.encoder, "gpu_peak": self.gpu_peak,
               "fps": self.fps.iter().map(|(a, b, v)| json!([a, b, v])).collect::<Vec<_>>()})
    }

    fn from_json(v: &Value) -> Option<Capacity> {
        let fps = v.get("fps")?.as_array()?.iter().filter_map(|c| {
            let a = c.as_array()?;
            Some((a.first()?.as_u64()? as usize, a.get(1)?.as_u64()? as usize, a.get(2)?.as_f64()?))
        });
        Some(Capacity {
            when: v.get("when")?.as_i64()?,
            encoder: v.get("encoder")?.as_str()?.to_string(),
            fps: fps.filter(|(a, b, _)| *a < SIZES.len() && *b < SESSIONS.len()).collect(),
            gpu_peak: v.get("gpu_peak").and_then(Value::as_u64).map(|g| g as u32),
        })
    }

    fn load() -> Option<Capacity> {
        Capacity::from_json(&serde_json::from_str(&std::fs::read_to_string(capacity_path()).ok()?).ok()?)
    }

    fn save(&self) {
        let p = capacity_path();
        if let Some(dir) = p.parent() {
            let _ = std::fs::create_dir_all(dir);
        }
        let _ = std::fs::write(p, self.to_json().to_string());
    }

    pub(crate) fn verdict(&self, size: usize, sessions: usize) -> Option<Verdict> {
        self.fps.iter().find(|(a, b, _)| *a == size && *b == sessions).map(|(_, _, v)| capacity::verdict(*v, 60))
    }

    /// "1080p60 + 2 ISO": the largest number of sessions with room at the largest size that has room alone.
    pub fn summary(&self) -> Option<String> {
        let size = (0..SIZES.len()).rev().find(|&i| self.verdict(i, 0) == Some(Verdict::Ample))?;
        let extra = (0..SESSIONS.len()).rev().find(|&j| self.verdict(size, j) == Some(Verdict::Ample)).unwrap_or(0);
        Some(if extra == 0 { SIZES[size].2.to_string() } else { format!("{} + {} ISO", SIZES[size].2, SESSIONS[extra] - 1) })
    }
}

/// Messages from the capacity test's thread.
pub(crate) enum Test {
    /// The cell (size, sessions) being measured now.
    Step(usize, usize),
    /// A cell measured: frames per second per session (0: the encoder took no more sessions).
    Cell(usize, usize, f64),
    /// Each second while it runs: the whole machine's CPU use, % (None: not read yet) and the GPU's (None: no NVML).
    Reading(Option<f64>, Option<u32>),
    Done(Result<Capacity, String>),
}

/// A capacity test runs (one at a time: two would measure each other).
static TESTING: AtomicBool = AtomicBool::new(false);

/// Runs the capacity test on a thread of its own (the encoder `cast_encode::choose` picks; about 40 s), saving the
/// result; `stop` ends it after the cell being measured (nothing saved then). The readings come each second meanwhile.
pub(crate) fn run_capacity(tx: async_channel::Sender<Test>, stop: Arc<AtomicBool>) {
    if TESTING.swap(true, Ordering::AcqRel) {
        let _ = tx.send_blocking(Test::Done(Err(tr("A capacity test is already running.").into())));
        return;
    }
    // the readings, each second, until the test ends
    let done = Arc::new(AtomicBool::new(false));
    {
        let (tx, done) = (tx.clone(), done.clone());
        std::thread::spawn(move || {
            let nvml = cast_encode::nvml::Nvml::open();
            let mut cpu = CpuMeter { last: None };
            cpu.sample();
            while !done.load(Ordering::Acquire) {
                std::thread::sleep(Duration::from_secs(1));
                let gpu = nvml.as_ref().and_then(|n| n.sample().0);
                if done.load(Ordering::Acquire) || tx.send_blocking(Test::Reading(cpu.sample(), gpu)).is_err() {
                    break;
                }
            }
        });
    }
    std::thread::spawn(move || {
        let out = capacity_cells(&tx, &stop);
        done.store(true, Ordering::Release);
        TESTING.store(false, Ordering::Release);
        if let Ok(c) = &out {
            c.save();
        }
        let _ = tx.send_blocking(Test::Done(out));
    });
}

/// The test's cells, measured in turn (each told as it starts and as it ends).
fn capacity_cells(tx: &async_channel::Sender<Test>, stop: &AtomicBool) -> Result<Capacity, String> {
    let caps = cast_encode::probe();
    let kind = cast_encode::choose(&caps, None, VideoCodec::H264).ok_or_else(|| tr("No encoder is available on this machine.").to_string())?;
    let nvml = cast_encode::nvml::Nvml::open();
    let mut out = Capacity { encoder: kind_name(kind).into(), ..Capacity::default() };
    for (i, (w, h, _)) in SIZES.iter().enumerate() {
        for (j, n) in SESSIONS.iter().enumerate() {
            if stop.load(Ordering::Acquire) {
                return Err(tr("The capacity test was stopped.").into());
            }
            let _ = tx.send_blocking(Test::Step(i, j));
            // about 4 s of frames per cell: 9 cells ≈ 40 s
            let fps = match capacity::measure(kind, *w, *h, 60, *n, 240) {
                Ok(fps) => fps,
                // the first session of a size failing is the encoder failing
                Err(e) if j == 0 => return Err(e.0),
                // more sessions than the encoder allows: the remaining cells of this size are "no"
                Err(_) => 0.0,
            };
            out.fps.push((i, j, fps));
            let _ = tx.send_blocking(Test::Cell(i, j, fps));
            if let Some(g) = nvml.as_ref().and_then(|n| n.sample().0) {
                out.gpu_peak = Some(out.gpu_peak.unwrap_or(0).max(g));
            }
        }
    }
    out.when = glib::DateTime::now_local().map(|d| d.to_unix()).unwrap_or(0);
    Ok(out)
}

/// The names of the sizes the capacity test measures ("720p60"…), in order.
pub(crate) fn capacity_sizes() -> [&'static str; 3] {
    SIZES.map(|(_, _, name)| name)
}

/// How many sizes and session counts the test measures.
pub(crate) const CAPACITY_SHAPE: (usize, usize) = (SIZES.len(), SESSIONS.len());

/// The verdict of a measured rate (frames per second per session) against the 60 fps the test asks for.
pub(crate) fn capacity_verdict(fps: f64) -> Verdict {
    capacity::verdict(fps, 60)
}

/// While the window is not in focus and the person keeps the preview light: a picture read at most this often (10 a
/// second instead of the engine's 20). Measured recording 1080p60 (the window drawn on the CPU): the app from 52–55 % to
/// 44 % of a core, the service from 17 to 15,5 %; without it, out of focus, 51 % and 17 %…
pub const SLOW_PREVIEW_EVERY_NS: u64 = 100_000_000;
/// …and the engine asked for pictures only this long after each read (it scales and reads back none in between).
pub const SLOW_PREVIEW_WANT_NS: u64 = 60_000_000;

/// Where the page's own choices are kept (`$XDG_CONFIG_HOME/kalango/cast/desempenho.json`).
fn prefs_path() -> std::path::PathBuf {
    glib::user_config_dir().join("kalango").join("cast").join("desempenho.json")
}

/// The page's choices kept in `path` (nothing kept, or a broken file: none).
fn load_prefs(path: &std::path::Path) -> serde_json::Map<String, Value> {
    std::fs::read_to_string(path).ok().and_then(|t| serde_json::from_str::<Value>(&t).ok()).and_then(|v| v.as_object().cloned()).unwrap_or_default()
}

/// Keeps `key` as `value` in `path`, the other choices as they were (a new file renamed over it: never half written).
fn save_pref(path: &std::path::Path, key: &str, value: Value) -> std::io::Result<()> {
    let dir = path.parent().ok_or_else(|| std::io::Error::other("no folder"))?;
    std::fs::create_dir_all(dir)?;
    let mut all = load_prefs(path);
    all.insert(key.to_string(), value);
    let tmp = dir.join(format!(".desempenho-{}", std::process::id()));
    std::fs::write(&tmp, Value::Object(all).to_string())?;
    std::fs::rename(&tmp, path).inspect_err(|_| {
        let _ = std::fs::remove_file(&tmp);
    })
}

/// Whether the preview is kept light out of focus, as kept in `path` (on when nothing says otherwise, as drawn).
fn load_light(path: &std::path::Path) -> bool {
    load_prefs(path).get("light_preview").and_then(Value::as_bool).unwrap_or(true)
}

/// Keeps the choice in `path`.
fn save_light(path: &std::path::Path, on: bool) -> std::io::Result<()> {
    save_pref(path, "light_preview", json!(on))
}

/// The replay buffer as the person left it for `profile` in `path` (None: never changed there: the profile's own).
fn load_replay(path: &std::path::Path, profile: crate::model::Profile) -> Option<bool> {
    load_prefs(path).get("replay")?.get(crate::scenes::profile_key(profile))?.as_bool()
}

/// Keeps the replay buffer's choice for `profile` in `path` (X09: it went back off at the next start).
fn save_replay(path: &std::path::Path, profile: crate::model::Profile, on: bool) -> std::io::Result<()> {
    let mut by_profile = load_prefs(path).get("replay").and_then(Value::as_object).cloned().unwrap_or_default();
    by_profile.insert(crate::scenes::profile_key(profile).to_string(), json!(on));
    save_pref(path, "replay", Value::Object(by_profile))
}

/// Reduced animations as the person chose them in `path` (None: never chosen: the system's).
fn load_reduced(path: &std::path::Path) -> Option<bool> {
    load_prefs(path).get("reduced_animations").and_then(Value::as_bool)
}

/// The app's own energy profile kept in `path`, used while the system has no energy profiles service.
fn load_energy(path: &std::path::Path) -> Option<String> {
    load_prefs(path).get("energy").and_then(Value::as_str).filter(|k| PROFILES.contains(k)).map(str::to_string)
}

/// The replay buffer as the person left it for `profile` (None: the profile's own).
pub fn kept_replay(profile: crate::model::Profile) -> Option<bool> {
    load_replay(&prefs_path(), profile)
}

/// Runs `f` (the profile's switches being set) without taking what it sets for the person's choice.
pub fn applying_profile(f: impl FnOnce()) {
    APPLYING.with(|a| a.set(true));
    f();
    APPLYING.with(|a| a.set(false));
}

fn keep(what: std::io::Result<()>) {
    if let Err(e) = what {
        crate::say!("kalango-cast-app: {}: {e}", prefs_path().display());
    }
}

thread_local! {
    static LIGHT: Cell<Option<bool>> = const { Cell::new(None) };
    /// The profile's switches are being set (not the person's choice).
    static APPLYING: Cell<bool> = const { Cell::new(false) };
    /// The app's own energy profile, while the system has no energy profiles service (None: the system has one, or
    /// not known yet).
    static OWN_ENERGY: RefCell<Option<String>> = const { RefCell::new(None) };
}

/// The app's own energy profile when the system's is missing (X07: the three buttons were off with a tooltip): what
/// the light-preview switch and the Saver choice make of it.
fn own_profile(saver: bool, light: bool) -> &'static str {
    if saver {
        "power-saver"
    } else if light {
        "balanced"
    } else {
        "performance"
    }
}

/// Whether the Studio's preview gets lighter while the window is not in focus (the page's switch; read once).
pub fn light_preview() -> bool {
    LIGHT.with(|l| {
        l.get().unwrap_or_else(|| {
            let v = load_light(&prefs_path());
            l.set(Some(v));
            v
        })
    })
}

fn set_light_preview(on: bool) {
    LIGHT.with(|l| l.set(Some(on)));
    keep(save_light(&prefs_path(), on));
}

/// Whether the preview runs slow now: the window out of focus (`active` false) and the person keeps it light; or,
/// with the app's own energy profile, Saver (always).
pub fn preview_is_slow(active: bool) -> bool {
    let saver = OWN_ENERGY.with(|e| e.borrow().as_deref() == Some("power-saver"));
    saver || (!active && light_preview())
}

/// The Composition stage of a recording started now with the collection of `profile`: its number of scenes and the
/// layers of the one on the air (None: one screen whole, recorded as it is, nothing composed).
fn composition(scenes: &crate::scenes::Scenes, profile: crate::model::Profile) -> Option<(usize, usize)> {
    let c = scenes.collections.get(crate::scenes::profile_key(profile))?;
    if c.is_single_source() {
        return None;
    }
    Some((c.scenes.len(), c.current().map_or(0, |s| s.layers.iter().filter(|l| l.visible).count())))
}

/// The Live stage: (destinations on, their bitrate in kbit/s) of a `live.status` answer (None: off the air).
fn live_stage(v: &Value) -> Option<(usize, u64)> {
    let on: Vec<&Value> = v["live"].as_array()?.iter().filter(|d| d["state"].as_str().is_some_and(|s| s != "stopped")).collect();
    (!on.is_empty()).then(|| (on.len(), on.iter().map(|d| d["kbps"].as_u64().unwrap_or(0)).sum()))
}

/// power-profiles-daemon's profiles, in the design's order.
const PROFILES: [&str; 3] = ["performance", "balanced", "power-saver"];

fn profile_name(key: &str) -> &'static str {
    match key {
        "performance" => tr("Performance"),
        "balanced" => tr("Balanced"),
        _ => tr("Saver (battery)"),
    }
}
const PPD: [(&str, &str, &str); 2] = [
    ("net.hadess.PowerProfiles", "/net/hadess/PowerProfiles", "net.hadess.PowerProfiles"),
    ("org.freedesktop.UPower.PowerProfiles", "/org/freedesktop/UPower/PowerProfiles", "org.freedesktop.UPower.PowerProfiles"),
];

async fn get_property(conn: &gio::DBusConnection, name: &str, path: &str, iface: &str, prop: &str) -> Option<glib::Variant> {
    let r = conn
        .call_future(
            Some(name),
            path,
            "org.freedesktop.DBus.Properties",
            "Get",
            Some(&(iface, prop).to_variant()),
            None,
            gio::DBusCallFlags::NONE,
            1500,
        )
        .await
        .ok()?;
    r.child_value(0).as_variant()
}

/// (active profile, on battery).
async fn power_state() -> (Option<String>, Option<bool>) {
    let Ok(conn) = gio::bus_get_future(gio::BusType::System).await else { return (None, None) };
    let mut profile = None;
    for (n, p, i) in PPD {
        if let Some(v) = get_property(&conn, n, p, i, "ActiveProfile").await {
            profile = v.get::<String>();
            break;
        }
    }
    let battery = get_property(&conn, "org.freedesktop.UPower", "/org/freedesktop/UPower", "org.freedesktop.UPower", "OnBattery")
        .await
        .and_then(|v| v.get::<bool>());
    (profile, battery)
}

async fn set_profile(profile: &str) -> Result<(), String> {
    let conn = gio::bus_get_future(gio::BusType::System).await.map_err(|e| e.to_string())?;
    let mut last = String::new();
    for (n, p, i) in PPD {
        let args = (i, "ActiveProfile", profile.to_variant()).to_variant();
        match conn.call_future(Some(n), p, "org.freedesktop.DBus.Properties", "Set", Some(&args), None, gio::DBusCallFlags::NONE, 3000).await {
            Ok(_) => return Ok(()),
            Err(e) => last = e.to_string(),
        }
    }
    Err(last)
}

/// The page. `replay` is the Studio's replay buffer choice; `scenes` and `profiles` (the Studio's profile toggles)
/// say what the recording composes.
pub fn page(
    replay: gtk::CheckButton,
    scenes: Rc<RefCell<crate::scenes::Scenes>>,
    profiles: Vec<(crate::model::Profile, gtk::ToggleButton)>,
) -> gtk::Box {
    let root = vbox(0);
    root.add_css_class("after-page");
    // header
    let head = hbox(8);
    head.add_css_class("after-head");
    let titles = vbox(3);
    titles.set_valign(gtk::Align::Center);
    let title = label(tr("Performance"), &["t16", "semibold"]);
    line_height(&title, 19);
    titles.append(&title);
    titles.append(&crate::ui::widgets::subtitle(tr("The lightest way: capture and encoding on the GPU, with no copies through the CPU")));
    head.append(&titles);
    head.append(&spacer());
    let power_chip = hbox(6);
    power_chip.add_css_class("perf-chip");
    power_chip.set_valign(gtk::Align::Center);
    power_chip.append(&icon("bolt", 14, &["text2"]));
    let power_l = label(tr("Energy: …"), &["t11", "medium"]);
    power_chip.append(&power_l);
    head.append(&power_chip);
    let test_btn = {
        let r = hbox(6);
        r.append(&icon("gauge", 14, &["text2"]));
        r.append(&label(tr("Run capacity test (40 s)"), &["t12", "medium"]));
        gtk::Button::builder().child(&r).css_classes(["after-btn"]).valign(gtk::Align::Center).build()
    };
    head.append(&test_btn);
    root.append(&head);
    let line = hbox(0);
    line.add_css_class("hline");
    root.append(&line);

    let body = vbox(0);
    body.add_css_class("perf-body");
    let scroll = gtk::ScrolledWindow::builder().hscrollbar_policy(gtk::PolicyType::Never).vexpand(true).child(&body).build();
    root.append(&scroll);

    // indicators
    // the six indicators wrap into rows on narrow windows
    let cards = gtk::FlowBox::builder()
        .homogeneous(true)
        .min_children_per_line(2)
        .max_children_per_line(6)
        .selection_mode(gtk::SelectionMode::None)
        .column_spacing(12)
        .row_spacing(12)
        .build();
    let (c1, path_v, path_s) = indicator(tr("Path"), "check");
    let (c2, enc_v, enc_s) = indicator(tr("Encoder"), "cpu");
    let (c3, lat_v, lat_s) = indicator(tr("Latency to the file"), "clock");
    let (c4, fps_v, fps_s) = indicator(tr("Frame rate"), "gauge");
    let (c5, drop_v, drop_s) = indicator(tr("Dropped frames"), "video");
    let (c6, game_v, game_s) = indicator(tr("Impact on the game"), "bolt");
    game_s.set_label(tr("not measured yet: needs the game's own counter"));
    let _ = &game_v;
    for c in [&c1, &c2, &c3, &c4, &c5, &c6] {
        cards.append(c);
    }
    body.append(&cards);

    // frame path
    let path_caps = caps(tr("Frame path (now)"));
    path_caps.set_margin_top(16);
    body.append(&path_caps);
    let path_row = hbox(0);
    path_row.set_margin_top(8);
    let (st_cap, capt_sub, cap_val) = stage(tr("Capture"));
    let (st_comp, comp_sub, comp_val) = stage(tr("Composition"));
    let (st_enc, enc_sub, enc_val) = stage(tr("Encoder"));
    let (st_rec, rec_sub, rec_val) = stage(tr("Recording session"));
    let (st_live, live_sub, live_val) = stage(tr("Live"));
    // what a recording composes (the profile's scenes) and whether it goes live, as they are now
    let show_stages: ShowStages = {
        let (st_comp, comp_sub, comp_val, st_live, live_sub, live_val) =
            (st_comp.clone(), comp_sub.clone(), comp_val.clone(), st_live.clone(), live_sub.clone(), live_val.clone());
        let profiles = profiles.clone();
        Rc::new(move |dmabuf: bool, live: Option<&Value>| {
            let profile = profiles.iter().find(|(_, b)| b.is_active()).map_or(crate::model::Profile::Work, |(p, _)| *p);
            match composition(&scenes.borrow(), profile) {
                Some((n, layers)) => {
                    comp_sub.set_label(&if n == 1 {
                        tr("1 scene · on the GPU").to_string()
                    } else {
                        trf("{n} scenes · on the GPU", &[("n", n.to_string())])
                    });
                    comp_val.set_label(&if layers == 1 {
                        tr("1 layer on the air").to_string()
                    } else {
                        trf("{n} layers on the air", &[("n", layers.to_string())])
                    });
                    st_comp.remove_css_class("dim-stage");
                }
                None => {
                    comp_sub.set_label(tr("none: one screen whole, as it is"));
                    comp_val.set_label("—");
                    st_comp.add_css_class("dim-stage");
                }
            }
            // no frame of a scene passes through the CPU when its sources come as GPU memory
            if dmabuf && !st_comp.has_css_class("dim-stage") {
                st_comp.add_css_class("zero");
            } else {
                st_comp.remove_css_class("zero");
            }
            match live.and_then(live_stage) {
                Some((n, kbps)) => {
                    live_sub.set_label(&if n == 1 {
                        tr("RTMP · 1 destination").to_string()
                    } else {
                        trf("RTMP · {n} destinations", &[("n", n.to_string())])
                    });
                    live_val.set_label(&format!("{} Mbit/s", decimal(kbps as f64 / 1000.0, 1)));
                    st_live.remove_css_class("dim-stage");
                }
                None => {
                    live_sub.set_label(tr("Off the air"));
                    live_val.set_label("—");
                    st_live.add_css_class("dim-stage");
                }
            }
        })
    };
    show_stages(false, None);
    for (i, st) in [&st_cap, &st_comp, &st_enc, &st_rec, &st_live].into_iter().enumerate() {
        if i > 0 {
            // the arrow in the middle of a 40 px gap
            let arrow = icon("next", 14, &["muted-fg"]);
            arrow.set_size_request(40, -1);
            path_row.append(&arrow);
        }
        path_row.append(st);
    }
    body.append(&path_row);
    let path_note = label(tr("Stages in green do not pass through the CPU (shared video memory). Values appear while recording."), &["t11", "dim"]);
    line_height(&path_note, 13);
    path_note.set_margin_top(8);
    body.append(&path_note);

    // graphs
    let graphs = hbox(16);
    graphs.set_homogeneous(true);
    graphs.set_margin_top(18);
    let (g_gpu, gpu_v, gpu_data, _, gpu_d) = graph_panel("GPU", "accent-fg");
    let (g_cpu, cpu_v, cpu_data, _, cpu_d) = graph_panel("CPU", "teal-fg");
    let (g_vram, vram_v, vram_data, vram_max, vram_d) = graph_panel("VRAM", "gold-fg");
    graphs.append(&g_gpu);
    graphs.append(&g_cpu);
    graphs.append(&g_vram);
    body.append(&graphs);

    // encode time per frame + encoders
    let mid = hbox(16);
    mid.set_homogeneous(true);
    mid.set_margin_top(16);
    let hist = vbox(10);
    hist.add_css_class("perf-panel");
    hist.set_size_request(-1, 210);
    let hh = hbox(20);
    let ht = label(tr("Encode time per frame"), &["t13", "semibold"]);
    line_height(&ht, 16);
    hh.append(&ht);
    let hs = label(tr("goal 16,7 ms (60 fps)"), &["t11", "muted"]);
    line_height(&hs, 13);
    hs.set_valign(gtk::Align::End);
    hh.append(&hs);
    hist.append(&hh);
    let encode_ms: Rc<RefCell<VecDeque<f64>>> = Rc::new(RefCell::new(VecDeque::with_capacity(60)));
    let hist_d = gtk::DrawingArea::new();
    hist_d.add_css_class("teal-fg");
    hist_d.set_vexpand(true);
    {
        let encode_ms = encode_ms.clone();
        hist_d.set_draw_func(move |w, cr, width, height| {
            let data = encode_ms.borrow();
            let (wf, hf) = (f64::from(width), f64::from(height));
            // 40 bins of 0,5 ms (0…20 ms); the 16,7 ms goal line
            let mut bins = [0u32; 40];
            for v in data.iter() {
                bins[((v / 0.5) as usize).min(39)] += 1;
            }
            let top = (*bins.iter().max().unwrap_or(&0)).max(1) as f64;
            let c = w.color();
            let bw = wf / 40.0;
            cr.set_source_rgba(f64::from(c.red()), f64::from(c.green()), f64::from(c.blue()), 0.85);
            for (i, n) in bins.iter().enumerate() {
                let bh = if *n == 0 { 1.0 } else { (f64::from(*n) / top) * (hf - 8.0) };
                cr.rectangle(i as f64 * bw + 1.0, hf - bh, bw - 2.0, bh);
            }
            let _ = cr.fill();
            cr.set_source_rgba(0.95, 0.55, 0.5, 0.9);
            let gx = 16.67 / 20.0 * wf;
            cr.rectangle(gx, 0.0, 1.5, hf);
            let _ = cr.fill();
        });
    }
    hist.append(&hist_d);
    let hist_note = label(tr("Appears while recording: each second's average encode time."), &["t11", "muted"]);
    hist.append(&hist_note);
    mid.append(&hist);
    let encs = vbox(0);
    encs.add_css_class("perf-panel");
    let et = label(tr("Available encoders"), &["t13", "semibold"]);
    line_height(&et, 16);
    encs.append(&et);
    let enc_rows = vbox(22);
    enc_rows.set_margin_top(14);
    encs.append(&enc_rows);
    mid.append(&encs);
    body.append(&mid);

    // capacity + energy
    let bottom = hbox(16);
    bottom.set_homogeneous(true);
    bottom.set_margin_top(16);
    let cap = vbox(0);
    cap.add_css_class("perf-panel");
    cap.add_css_class("perf-capacity");
    cap.set_size_request(-1, 185);
    // the icon beside the title and its line, as drawn
    let ct = hbox(8);
    let cic = icon("gauge", 16, &["teal-fg"]);
    cic.set_valign(gtk::Align::Start);
    cic.set_margin_top(2);
    ct.append(&cic);
    let ctexts = vbox(3);
    ctexts.set_hexpand(true);
    let cap_title = label(tr("Capacity not measured yet"), &["t14", "semibold"]);
    line_height(&cap_title, 17);
    ctexts.append(&cap_title);
    let cap_sub =
        wrap(tr("Run the capacity test: real encoder sessions at 720p, 1080p and 1440p, alone and with 2 or 4 ISO tracks."), &["t11", "muted"]);
    ctexts.append(&cap_sub);
    ct.append(&ctexts);
    cap.append(&ct);
    // the table: sizes in a 126 px column, the three verdicts 120 px apart, rows 24 px apart
    let grid = gtk::Grid::builder().row_spacing(4).margin_top(15).build();
    let first = vbox(0);
    first.set_size_request(126, -1);
    grid.attach(&first, 0, 0, 1, 1);
    for (j, n) in SESSIONS.iter().enumerate() {
        let h = label(&format!("+{} ISO", n - 1), &["t11", "semibold", "muted"]);
        line_height(&h, 13);
        h.set_size_request(120, -1);
        h.set_margin_bottom(2);
        grid.attach(&h, j as i32 + 1, 0, 1, 1);
    }
    let mut cells: Vec<Vec<gtk::Label>> = Vec::new();
    for (i, (_, _, name)) in SIZES.iter().enumerate() {
        let n = label(name, &["t12", "mono"]);
        n.set_valign(gtk::Align::Center);
        grid.attach(&n, 0, i as i32 + 1, 1, 1);
        let mut row = Vec::new();
        for j in 0..SESSIONS.len() {
            let c = label("—", &["t11", "medium", "perf-verdict"]);
            c.set_halign(gtk::Align::Start);
            grid.attach(&c, j as i32 + 1, i as i32 + 1, 1, 1);
            row.push(c);
        }
        cells.push(row);
    }
    cap.append(&grid);
    bottom.append(&cap);
    let energy = vbox(0);
    energy.add_css_class("perf-panel");
    energy.set_size_request(-1, 185);
    let ent = label(tr("Energy and lightness"), &["t13", "semibold"]);
    line_height(&ent, 16);
    energy.append(&ent);
    let seg = hbox(2);
    seg.add_css_class("approve-seg");
    seg.add_css_class("seg28");
    seg.set_halign(gtk::Align::Start);
    seg.set_margin_top(10);
    let mut seg_btns: Vec<(&'static str, gtk::Button)> = Vec::new();
    for key in PROFILES {
        let b = gtk::Button::builder().label(profile_name(key)).css_classes(["approve-opt"]).build();
        seg.append(&b);
        seg_btns.push((key, b));
    }
    energy.append(&seg);
    // without the system's energy profiles, the three choices are the app's own: what the preview costs
    let own_note = wrap(
        tr("This system has no energy profiles service: these three choices are Kalango Cast's own. Performance: the preview at 20 fps always; Balanced: 10 fps out of focus; Saver: 10 fps always."),
        &["t11", "muted"],
    );
    own_note.set_margin_top(8);
    own_note.set_visible(false);
    energy.append(&own_note);
    // the rows 26 px apart from 14 px under the choice (the design has three, 30 apart; the replay buffer is a fourth)
    let first_row = Cell::new(true);
    let switch_row = |text: &str, on: bool, live: bool, why: &str| {
        let r = hbox(12);
        r.set_margin_top(if first_row.replace(false) { 13 } else { 8 });
        let l = label(text, &["t12", "text2"]);
        line_height(&l, 15);
        l.set_ellipsize(gtk::pango::EllipsizeMode::End);
        l.set_max_width_chars(1);
        l.set_hexpand(true);
        l.set_tooltip_text(Some(text));
        r.append(&l);
        let sw = gtk::Switch::builder().active(on).sensitive(live).valign(gtk::Align::Center).css_classes(["toggle30"]).build();
        if !live {
            r.set_tooltip_text(Some(why));
        }
        r.append(&sw);
        energy.append(&r);
        sw
    };
    // the Studio's preview: 10 pictures a second instead of 20 while the window is not in focus (the engine draws fewer
    // too); the scenes' thumbnails are drawings of their layout, never live, so there is nothing of theirs to pause
    let light = switch_row(tr("Preview at 10 fps when the window is not in focus"), light_preview(), true, "");
    light.set_widget_name("perf-light-preview");
    light.connect_active_notify(|sw| set_light_preview(sw.is_active()));
    // measured (docs/DESEMPENHO.md): the full buffer takes ~110 MB at 6 Mbit/s and ~270 MB at 15 Mbit/s
    let replay_sw = switch_row(
        tr("Replay buffer: the last 2 min in memory to save as a clip (~110 MB at 6 Mbit/s, ~270 MB at 15 Mbit/s)"),
        replay.is_active(),
        true,
        "",
    );
    replay.bind_property("active", &replay_sw, "active").bidirectional().sync_create().build();
    {
        // the person's choice, for the profile in use, is kept (the profile's own start is not a choice)
        let profiles = profiles.clone();
        replay_sw.connect_active_notify(move |sw| {
            if APPLYING.with(Cell::get) {
                return;
            }
            if let Some((p, _)) = profiles.iter().find(|(_, b)| b.is_active()) {
                keep(save_replay(&prefs_path(), *p, sw.is_active()));
            }
        });
    }
    let settings = gtk::Settings::default();
    // a choice made here is kept (X10: back on the system's at the next start); none made: the system's
    if let (Some(s), Some(r)) = (settings.as_ref(), load_reduced(&prefs_path())) {
        s.set_gtk_enable_animations(!r);
    }
    let reduced =
        switch_row(tr("Reduced animations (follows the system)"), settings.as_ref().is_some_and(|s| !s.is_gtk_enable_animations()), true, "");
    if let Some(s) = settings {
        reduced.connect_active_notify(move |sw| {
            s.set_gtk_enable_animations(!sw.is_active());
            keep(save_pref(&prefs_path(), "reduced_animations", json!(sw.is_active())));
        });
    }
    bottom.append(&energy);
    body.append(&bottom);
    // (windows' widths: the rail and the paddings counted, the page fits; `no_page_asks_for_more_than_the_window`)
    crate::ui::widgets::reflow(&mid, 1150, vec![]);
    crate::ui::widgets::reflow(&bottom, 1150, vec![]);
    crate::ui::widgets::reflow(&graphs, 900, vec![]);

    // capacity results
    let show_capacity: Rc<dyn Fn(&Capacity)> = {
        let (cap_title, cap_sub, cells) = (cap_title.clone(), cap_sub.clone(), cells.clone());
        Rc::new(move |c: &Capacity| {
            cap_title.set_label(&match c.summary() {
                Some(s) => trf("This machine holds {what}", &[("what", s)]),
                None => tr("This machine does not hold 720p60 with room").to_string(),
            });
            let when =
                glib::DateTime::from_unix_local(c.when).ok().and_then(|d| d.format("%d/%m %H:%M").ok()).map(|s| s.to_string()).unwrap_or_default();
            let mut sub = trf(
                "Test of {when} · {encoder} · synthetic frames sent by the CPU (the real path is lighter)",
                &[("when", when), ("encoder", c.encoder.clone())],
            );
            if let Some(g) = c.gpu_peak {
                sub.push_str(&trf(" · GPU at up to {p} %", &[("p", g.to_string())]));
            }
            cap_sub.set_label(&sub);
            for (i, row) in cells.iter().enumerate() {
                for (j, cell) in row.iter().enumerate() {
                    for k in ["ample", "limit", "no"] {
                        cell.remove_css_class(k);
                    }
                    let (text, class) = match c.verdict(i, j) {
                        Some(Verdict::Ample) => (tr("room"), "ample"),
                        Some(Verdict::AtLimit) => (tr("at the limit"), "limit"),
                        Some(Verdict::No) => (tr("no"), "no"),
                        None => ("—", ""),
                    };
                    cell.set_label(text);
                    if !class.is_empty() {
                        cell.add_css_class(class);
                    }
                    if let Some((_, _, fps)) = c.fps.iter().find(|(a, b, _)| *a == i && *b == j) {
                        cell.set_tooltip_text(Some(&trf("{fps} fps per session", &[("fps", decimal(*fps, 0))])));
                    }
                }
            }
        })
    };
    if let Some(c) = Capacity::load() {
        show_capacity(&c);
    }
    let recording = Rc::new(Cell::new(false));
    {
        let (cap_title, cap_sub, show_capacity, recording) = (cap_title.clone(), cap_sub.clone(), show_capacity.clone(), recording.clone());
        test_btn.connect_clicked(move |b| {
            if recording.get() {
                cap_sub.set_label(tr("Stop the recording first: the test uses the same encoder."));
                return;
            }
            b.set_sensitive(false);
            let (tx, rx) = async_channel::unbounded::<Test>();
            run_capacity(tx, Arc::new(AtomicBool::new(false)));
            let (b, cap_title, cap_sub, show_capacity) = (b.clone(), cap_title.clone(), cap_sub.clone(), show_capacity.clone());
            glib::spawn_future_local(async move {
                while let Ok(m) = rx.recv().await {
                    match m {
                        Test::Step(i, j) => {
                            cap_title.set_label(&trf(
                                "Testing {size} + {n} ISO…",
                                &[("size", SIZES[i].2.to_string()), ("n", (SESSIONS[j] - 1).to_string())],
                            ));
                        }
                        Test::Cell(..) | Test::Reading(..) => {}
                        Test::Done(r) => {
                            match r {
                                Ok(c) => show_capacity(&c),
                                Err(e) => {
                                    cap_title.set_label(tr("The capacity test could not run"));
                                    cap_sub.set_label(&cast_core::text::escape_unsafe(&e));
                                }
                            }
                            b.set_sensitive(true);
                            break;
                        }
                    }
                }
            });
        });
    }

    // encoders (once, off the GTK thread)
    let probe_result: Rc<RefCell<Vec<cast_encode::Capability>>> = Rc::new(RefCell::new(Vec::new()));
    let fill_encoders: FillEncoders = {
        let (enc_rows, probe_result) = (enc_rows.clone(), probe_result.clone());
        Rc::new(move |in_use: Option<&str>| {
            while let Some(c) = enc_rows.first_child() {
                enc_rows.remove(&c);
            }
            let caps = probe_result.borrow();
            let best = caps.iter().find(|c| c.available && c.hardware).map(|c| c.kind);
            for c in caps.iter() {
                let r = hbox(0);
                let col = vbox(2);
                col.set_hexpand(true);
                let mut name = kind_name(c.kind).to_string();
                if !c.device.is_empty() {
                    name.push_str(&format!(" ({})", cast_core::text::escape_unsafe(&c.device)));
                }
                col.append(&label(&name, &["t12", "medium"]));
                let codecs = c.codecs.iter().map(codec_name).collect::<Vec<_>>().join(" · ");
                let sub = match (&c.reason, c.available) {
                    (Some(why), false) => cast_core::text::escape_unsafe(why),
                    _ if !c.hardware => trf("{codecs} · uses the CPU · only without a hardware encoder", &[("codecs", codecs)]),
                    _ => codecs,
                };
                let sl = wrap(&sub, &["t11", "muted"]);
                col.append(&sl);
                r.append(&col);
                let (text, class) = if in_use.is_some_and(|u| u.eq_ignore_ascii_case(c.kind.name())) {
                    (tr("In use"), "ample")
                } else if !c.available {
                    (tr("Unavailable"), "no")
                } else if Some(c.kind) == best {
                    (tr("Ready"), "ample")
                } else if c.hardware {
                    (tr("Spare"), "")
                } else {
                    (tr("Last resort"), "limit")
                };
                let badge = label(text, &["t11", "medium", "perf-verdict"]);
                if !class.is_empty() {
                    badge.add_css_class(class);
                }
                badge.add_css_class("tall");
                badge.set_valign(gtk::Align::Center);
                badge.set_halign(gtk::Align::Start);
                // the chips start in a column, as drawn (not at the right edge)
                let chip_col = hbox(0);
                chip_col.set_size_request(106, -1);
                chip_col.append(&badge);
                r.append(&chip_col);
                enc_rows.append(&r);
            }
        })
    };
    {
        let (probe_result, fill_encoders, enc_v, enc_s) = (probe_result.clone(), fill_encoders.clone(), enc_v.clone(), enc_s.clone());
        let (tx, rx) = async_channel::bounded::<Vec<cast_encode::Capability>>(1);
        std::thread::spawn(move || {
            let _ = tx.send_blocking(cast_encode::probe());
        });
        glib::spawn_future_local(async move {
            let Ok(caps) = rx.recv().await else { return };
            if let Some(best) = caps.iter().find(|c| c.available) {
                enc_v.set_label(kind_name(best.kind));
                enc_s.set_label(&trf("{codecs} · ready", &[("codecs", best.codecs.iter().map(codec_name).collect::<Vec<_>>().join(" · "))]));
            }
            *probe_result.borrow_mut() = caps;
            fill_encoders(None);
        });
    }

    // energy: the system's profiles (power-profiles-daemon); without them, the app's own (what its preview costs)
    {
        // the system's profiles answered last time (the buttons set theirs), else the app's own
        let system = Rc::new(Cell::new(false));
        let battery_now: Rc<Cell<Option<bool>>> = Rc::new(Cell::new(None));
        let show_own: Rc<dyn Fn()> = {
            let (power_l, seg_btns, light, battery_now) = (power_l.clone(), seg_btns.clone(), light.clone(), battery_now.clone());
            Rc::new(move || {
                let saver = OWN_ENERGY.with(|e| e.borrow().as_deref() == Some("power-saver"));
                let own = own_profile(saver, light.is_active());
                let plug = if battery_now.get() == Some(true) { tr("on battery") } else { tr("plugged in") };
                power_l.set_label(&trf(
                    "Energy: {profile} (Kalango Cast) · {plug}",
                    &[("profile", profile_name(own).to_string()), ("plug", plug.to_string())],
                ));
                for (k, b) in &seg_btns {
                    if *k == own {
                        b.add_css_class("on");
                    } else {
                        b.remove_css_class("on");
                    }
                }
            })
        };
        let refresh: Rc<dyn Fn()> = {
            let (power_l, seg_btns, own_note, system, show_own, battery_now) =
                (power_l.clone(), seg_btns.clone(), own_note.clone(), system.clone(), show_own.clone(), battery_now.clone());
            Rc::new(move || {
                let (power_l, seg_btns, own_note, system, show_own, battery_now) =
                    (power_l.clone(), seg_btns.clone(), own_note.clone(), system.clone(), show_own.clone(), battery_now.clone());
                glib::spawn_future_local(async move {
                    let (profile, battery) = power_state().await;
                    battery_now.set(battery);
                    system.set(profile.is_some());
                    own_note.set_visible(profile.is_none());
                    let Some(profile) = profile else {
                        // the app's own, as kept (Balanced or Performance follow the light-preview switch)
                        OWN_ENERGY.with(|e| *e.borrow_mut() = Some(load_energy(&prefs_path()).unwrap_or_else(|| "balanced".into())));
                        return show_own();
                    };
                    OWN_ENERGY.with(|e| *e.borrow_mut() = None);
                    let name = Some(profile.as_str()).filter(|p| PROFILES.contains(p)).map(profile_name).unwrap_or(tr("unknown"));
                    let plug = if battery == Some(true) { tr("on battery") } else { tr("plugged in") };
                    power_l.set_label(&trf("Energy: {profile} · {plug}", &[("profile", name.to_string()), ("plug", plug.to_string())]));
                    for (k, b) in &seg_btns {
                        if *k == profile {
                            b.add_css_class("on");
                        } else {
                            b.remove_css_class("on");
                        }
                    }
                });
            })
        };
        for (key, b) in &seg_btns {
            let (key, refresh, system, show_own, light) = (*key, refresh.clone(), system.clone(), show_own.clone(), light.clone());
            b.connect_clicked(move |_| {
                if !system.get() {
                    // the app's own: Saver kept as such; Performance and Balanced are the light-preview switch
                    OWN_ENERGY.with(|e| *e.borrow_mut() = Some(key.to_string()));
                    keep(save_pref(&prefs_path(), "energy", json!(key)));
                    light.set_active(key != "performance");
                    return show_own();
                }
                let refresh = refresh.clone();
                glib::spawn_future_local(async move {
                    let _ = set_profile(key).await;
                    refresh();
                });
            });
        }
        {
            let (system, show_own) = (system.clone(), show_own.clone());
            light.connect_active_notify(move |_| {
                if !system.get() {
                    show_own();
                }
            });
        }
        let r2 = refresh.clone();
        root.connect_map(move |_| r2());
        refresh();
    }

    // live readings while the page is open
    let stop: Rc<RefCell<Option<Arc<AtomicBool>>>> = Rc::new(RefCell::new(None));
    {
        let stop = stop.clone();
        root.connect_unmap(move |_| {
            if let Some(s) = stop.borrow_mut().take() {
                s.store(true, Ordering::Release);
            }
        });
    }
    {
        let stop = stop.clone();
        root.connect_map(move |_| {
            if stop.borrow().is_some() {
                return;
            }
            let flag = Arc::new(AtomicBool::new(false));
            *stop.borrow_mut() = Some(flag.clone());
            let (tx, rx) = async_channel::bounded::<Sample>(2);
            sampler(flag, tx);
            let (path_v, path_s, enc_v, enc_s, lat_v, lat_s, fps_v, fps_s, drop_v, drop_s) = (
                path_v.clone(),
                path_s.clone(),
                enc_v.clone(),
                enc_s.clone(),
                lat_v.clone(),
                lat_s.clone(),
                fps_v.clone(),
                fps_s.clone(),
                drop_v.clone(),
                drop_s.clone(),
            );
            let (capt_sub, cap_val, enc_sub, enc_val, rec_sub, rec_val, st_cap, st_enc) = (
                capt_sub.clone(),
                cap_val.clone(),
                enc_sub.clone(),
                enc_val.clone(),
                rec_sub.clone(),
                rec_val.clone(),
                st_cap.clone(),
                st_enc.clone(),
            );
            let (gpu_v, cpu_v, vram_v, gpu_data, cpu_data, vram_data, vram_max, gpu_d, cpu_d, vram_d) = (
                gpu_v.clone(),
                cpu_v.clone(),
                vram_v.clone(),
                gpu_data.clone(),
                cpu_data.clone(),
                vram_data.clone(),
                vram_max.clone(),
                gpu_d.clone(),
                cpu_d.clone(),
                vram_d.clone(),
            );
            let (encode_ms, hist_d, hist_note, recording, fill_encoders, show_stages) =
                (encode_ms.clone(), hist_d.clone(), hist_note.clone(), recording.clone(), fill_encoders.clone(), show_stages.clone());
            glib::spawn_future_local(async move {
                let mut was_recording = None;
                while let Ok(sm) = rx.recv().await {
                    match sm.gpu {
                        Some(g) => {
                            gpu_v.set_label(&trf("{n} %", &[("n", g.to_string())]));
                            push(&gpu_data, f64::from(g));
                        }
                        None => gpu_v.set_label(tr("no reading")),
                    }
                    if let Some(c) = sm.cpu {
                        cpu_v.set_label(&trf("{n} %", &[("n", c.round().to_string())]));
                        push(&cpu_data, c);
                    }
                    match sm.vram {
                        Some((used, total)) => {
                            vram_v.set_label(&trf("{used} of {total} GB", &[("used", gb(used)), ("total", gb(total))]));
                            vram_max.set(total as f64);
                            push(&vram_data, used as f64);
                        }
                        None => vram_v.set_label(tr("no reading")),
                    }
                    let _ = &sm.gpu_name;
                    gpu_d.queue_draw();
                    cpu_d.queue_draw();
                    vram_d.queue_draw();
                    let on = sm.status.is_some();
                    recording.set(on);
                    if was_recording != Some(on) {
                        fill_encoders(sm.status.as_ref().map(|v| s(v, "encoder")).as_deref());
                        was_recording = Some(on);
                    }
                    let Some(st) = sm.status else {
                        show_stages(false, None);
                        for l in [&path_v, &lat_v, &fps_v, &drop_v, &cap_val, &enc_val, &rec_val] {
                            l.set_label("—");
                        }
                        for l in [&path_s, &lat_s, &fps_s, &drop_s] {
                            l.set_label(tr("appears while recording"));
                        }
                        capt_sub.set_label(tr("PipeWire screen-cast"));
                        enc_sub.set_label(tr("one session per recording"));
                        rec_sub.set_label(tr("fragmented MP4 · your folder"));
                        st_cap.remove_css_class("zero");
                        st_enc.remove_css_class("zero");
                        continue;
                    };
                    let zero = st.get("zero_copy") == Some(&json!(true));
                    let dmabuf = st.get("dmabuf") == Some(&json!(true));
                    show_stages(dmabuf, sm.live.as_ref());
                    path_v.set_label(if zero && dmabuf {
                        tr("Zero-copy")
                    } else if dmabuf {
                        tr("GPU")
                    } else {
                        tr("CPU")
                    });
                    path_v.remove_css_class("teal-fg");
                    if zero && dmabuf {
                        path_v.add_css_class("teal-fg");
                    }
                    path_s.set_label(if zero && dmabuf {
                        tr("capture → GPU → encoder, no CPU")
                    } else if dmabuf {
                        tr("captured on the GPU, copied to encode")
                    } else {
                        tr("the frames pass through the CPU")
                    });
                    let encoder = crate::first_use::encoder_name(&s(&st, "encoder"));
                    enc_v.set_label(&encoder);
                    enc_s.set_label(&format!("{} · {}", s(&st, "codec").to_uppercase(), cast_core::text::escape_unsafe(&s(&st, "device"))));
                    lat_v.set_label(&format!("{} ms", decimal(f(&st, "latency_ms_avg"), 0)));
                    lat_s.set_label(&trf("frame → file · at most {max} ms", &[("max", decimal(f(&st, "latency_ms_max"), 0))]));
                    fps_v.set_label(&format!("{} fps", decimal(f(&st, "fps"), 1)));
                    let frames = f(&st, "frames") as u64;
                    fps_s.set_label(&if frames == 1 {
                        tr("1 frame recorded").to_string()
                    } else {
                        trf("{n} frames recorded", &[("n", frames.to_string())])
                    });
                    let (dv, da) = (f(&st, "dropped") as u64, f(&st, "audio_dropped") as u64);
                    drop_v.set_label(&(dv + da).to_string());
                    drop_s.set_label(&trf("video {v} · sound {a}", &[("v", dv.to_string()), ("a", da.to_string())]));
                    capt_sub.set_label(if dmabuf { "PipeWire · DMA-BUF" } else { tr("PipeWire · memory") });
                    cap_val.set_label(&format!("{}×{}", f(&st, "width") as u32, f(&st, "height") as u32));
                    enc_sub.set_label(&trf("{encoder} · 1 session", &[("encoder", encoder)]));
                    enc_val.set_label(&format!("{} ms", decimal(f(&st, "encode_ms_avg"), 1)));
                    let pieces = f(&st, "fragments") as u64;
                    rec_sub.set_label(&if pieces == 1 {
                        tr("fMP4 · 1 piece").to_string()
                    } else {
                        trf("fMP4 · {n} pieces", &[("n", pieces.to_string())])
                    });
                    rec_val.set_label(&format!("{} Mbit/s", decimal(f(&st, "bitrate_kbps") / 1000.0, 1)));
                    for (stg, z) in [(&st_cap, dmabuf), (&st_enc, zero)] {
                        if z {
                            stg.add_css_class("zero");
                        } else {
                            stg.remove_css_class("zero");
                        }
                    }
                    push(&encode_ms, f(&st, "encode_ms_avg"));
                    hist_note.set_label(&trf("{n} s recorded · each second's average encode time", &[("n", encode_ms.borrow().len().to_string())]));
                    hist_d.queue_draw();
                }
            });
        });
    }
    root
}

/// The page's rules.
pub const CSS: &str = r#"
.perf-body { padding: 16px 16px 16px 16px; }
.perf-card { padding: 13px 13px 16px 13px; border-radius: 6px; background: @k_surface; border: 1px solid @k_border; }
.t20 { font-size: 20px; }
.perf-stage { padding: 11px 13px 9px 13px; border-radius: 6px; background: @k_surface; border: 1px solid @k_border; }
.perf-stage.zero { border-color: alpha(@k_teal, 0.7); }
.perf-stage.dim-stage { opacity: 0.55; }
.perf-panel { padding: 11px 13px; border-radius: 6px; background: @k_surface; border: 1px solid @k_border; }
.perf-capacity { border-color: alpha(@k_teal, 0.5); }
.perf-chip { min-height: 28px; padding: 0 8px; border-radius: 4px; background: @k_surface2; border: 1px solid @k_border; }
.perf-verdict { min-height: 19px; padding: 0 8px; border-radius: 4px; background: @k_surface2; }
.perf-verdict.tall { min-height: 21px; }
.approve-seg.seg28 { padding: 1px; }
.approve-seg.seg28 button.approve-opt { min-height: 24px; }
.perf-graph { padding: 11px 13px 7px 13px; }
.perf-chart { background-image: linear-gradient(to bottom, transparent 4px, @k_border 4px, @k_border 5px, transparent 5px, transparent 28px, @k_border 28px, @k_border 29px, transparent 29px, transparent 52px, @k_border 52px, @k_border 53px, transparent 53px); }
.perf-verdict.ample { color: @k_teal; background: alpha(@k_teal, 0.12); }
.perf-verdict.limit { color: @k_gold; background: alpha(@k_gold, 0.12); }
.perf-verdict.no { color: @k_coral; background: alpha(@k_coral, 0.12); }
.gold-fg { color: @k_gold; }
switch { background: @k_control2; border: 1px solid @k_border; border-radius: 99px; }
switch:checked { background: @k_accent; border-color: @k_accent; }
switch slider { background: @k_text2; border-radius: 99px; min-width: 16px; min-height: 16px; }
switch:checked slider { background: @k_accent_fg; }
switch:disabled { opacity: 0.5; }
"#;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::scenes::{full, Collection, SceneDef, SceneSource, Scenes};

    /// The light preview's choice is on until the person turns it off, and kept as they leave it.
    #[test]
    fn the_light_preview_choice_is_kept() {
        let dir = cast_core::testing::path("kalango-cast-app-perf-prefs");
        let _ = std::fs::remove_dir_all(&dir);
        let f = dir.join("kalango").join("cast").join("desempenho.json");
        assert!(load_light(&f), "on when nothing was chosen (as drawn)");
        save_light(&f, false).unwrap();
        assert!(!load_light(&f));
        save_light(&f, true).unwrap();
        assert!(load_light(&f));
        std::fs::write(&f, "not json").unwrap();
        assert!(load_light(&f), "a broken file is the default");
        let left: Vec<_> =
            std::fs::read_dir(f.parent().unwrap()).unwrap().flatten().filter(|e| e.file_name().to_string_lossy().starts_with('.')).collect();
        assert!(left.is_empty(), "no temporary file left");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The Composition stage says what a recording started now composes: nothing for one screen whole, the scenes and the
    /// layers on the air otherwise.
    #[test]
    fn the_composition_stage_follows_the_collection() {
        use crate::model::Profile;
        let screen = SceneSource::Monitor { connector: "DP-1".into() };
        let mut s = Scenes::default();
        assert_eq!(composition(&s, Profile::Work), None, "no collection yet");
        s.collections.insert("work".into(), Collection::starting_with(Some(screen.clone())));
        assert_eq!(composition(&s, Profile::Work), None, "one screen whole: recorded as it is");
        let cam = full(SceneSource::Camera { node: "c".into(), name: String::new() });
        let c = s.collections.get_mut("work").unwrap();
        c.scenes[0].layers.push(cam.clone());
        c.scenes.push(SceneDef::new("B", vec![full(screen)]));
        assert_eq!(composition(&s, Profile::Work), Some((2, 2)));
        s.collections.get_mut("work").unwrap().scenes[0].layers[1].visible = false;
        assert_eq!(composition(&s, Profile::Work), Some((2, 1)), "a hidden layer is not drawn");
        assert_eq!(composition(&s, Profile::Gamer), None, "another profile's");
    }

    #[test]
    fn the_live_stage_counts_the_destinations_on_the_air() {
        assert_eq!(live_stage(&json!({"live": []})), None);
        assert_eq!(live_stage(&json!({"live": [{"state": "stopped", "kbps": 9}]})), None);
        let v = json!({"live": [{"state": "live", "kbps": 6000}, {"state": "reconnecting", "kbps": 0}, {"state": "stopped", "kbps": 9}]});
        assert_eq!(live_stage(&v), Some((2, 6000)));
        assert_eq!(live_stage(&json!({})), None, "an old engine's answer");
    }

    /// Out of focus and kept light: slow; in focus, or the choice off: the whole rate. With the app's own energy
    /// profile (no system service), Saver is slow even in focus.
    #[test]
    fn the_preview_is_slow_only_out_of_focus_and_when_chosen() {
        LIGHT.with(|l| l.set(Some(true)));
        assert!(preview_is_slow(false));
        assert!(!preview_is_slow(true));
        LIGHT.with(|l| l.set(Some(false)));
        assert!(!preview_is_slow(false));
        OWN_ENERGY.with(|e| *e.borrow_mut() = Some("power-saver".into()));
        assert!(preview_is_slow(true), "Saver: slow always");
        OWN_ENERGY.with(|e| *e.borrow_mut() = Some("performance".into()));
        assert!(!preview_is_slow(false));
        OWN_ENERGY.with(|e| *e.borrow_mut() = None);
        assert_eq!(own_profile(true, false), "power-saver");
        assert_eq!(own_profile(false, true), "balanced");
        assert_eq!(own_profile(false, false), "performance");
    }

    /// Every choice of the page is kept, each beside the others (X09, X10: the replay buffer and reduced animations
    /// were not; writing one never drops another).
    #[test]
    fn every_choice_of_the_page_is_kept_beside_the_others() {
        use crate::model::Profile;
        let dir = cast_core::testing::path("kalango-cast-app-perf-all");
        let _ = std::fs::remove_dir_all(&dir);
        let f = dir.join("desempenho.json");
        assert_eq!(load_replay(&f, Profile::Gamer), None, "never changed: the profile's own");
        assert_eq!(load_reduced(&f), None, "never chosen: the system's");
        save_replay(&f, Profile::Gamer, true).unwrap();
        save_light(&f, false).unwrap();
        save_pref(&f, "reduced_animations", json!(true)).unwrap();
        save_pref(&f, "energy", json!("power-saver")).unwrap();
        save_replay(&f, Profile::Work, false).unwrap();
        assert_eq!(load_replay(&f, Profile::Gamer), Some(true));
        assert_eq!(load_replay(&f, Profile::Work), Some(false));
        assert_eq!(load_replay(&f, Profile::Podcast), None);
        assert!(!load_light(&f));
        assert_eq!(load_reduced(&f), Some(true));
        assert_eq!(load_energy(&f).as_deref(), Some("power-saver"));
        save_pref(&f, "energy", json!("turbo")).unwrap();
        assert_eq!(load_energy(&f), None, "a profile that does not exist is none");
        let _ = std::fs::remove_dir_all(&dir);
    }

    fn cap(fps: &[[f64; 3]; 3]) -> Capacity {
        let mut c = Capacity { when: 1, encoder: "NVENC".into(), ..Capacity::default() };
        for (i, row) in fps.iter().enumerate() {
            for (j, v) in row.iter().enumerate() {
                c.fps.push((i, j, *v));
            }
        }
        c
    }

    #[test]
    fn the_summary_names_the_largest_size_and_iso_count_with_room() {
        // what this RTX 3090 measured at 1080p: 194 / 102 / 62 fps per session
        assert_eq!(cap(&[[400.0, 200.0, 120.0], [194.0, 102.0, 62.0], [110.0, 58.0, 30.0]]).summary().as_deref(), Some("1440p60"));
        assert_eq!(cap(&[[400.0, 200.0, 120.0], [194.0, 102.0, 62.0], [70.0, 40.0, 20.0]]).summary().as_deref(), Some("1080p60 + 2 ISO"));
        assert_eq!(cap(&[[50.0, 20.0, 10.0], [30.0, 10.0, 5.0], [20.0, 5.0, 1.0]]).summary(), None);
    }

    #[test]
    fn a_result_survives_saving_and_loading() {
        let c = Capacity { gpu_peak: Some(66), ..cap(&[[1.0, 2.0, 3.0], [4.0, 5.0, 6.0], [7.0, 8.0, 9.0]]) };
        assert_eq!(Capacity::from_json(&c.to_json()), Some(c));
        // cells out of the table are dropped
        assert!(Capacity::from_json(&json!({"when": 1, "encoder": "x", "fps": [[9, 9, 1.0]]})).unwrap().fps.is_empty());
    }

    #[test]
    fn cpu_use_is_read_from_proc_stat() {
        let mut m = CpuMeter { last: None };
        assert!(m.sample().is_none(), "the first read has nothing to compare to");
        std::thread::sleep(Duration::from_millis(50));
        let v = m.sample().unwrap_or(0.0);
        assert!((0.0..=100.0).contains(&v));
    }
}
