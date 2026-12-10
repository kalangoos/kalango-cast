//! "Ajustes": the app's own choices — the theme (dark by default, light, or the system's), the studio mode, the
//! panic key's safe scene, the AI Director's and the live captions' (with their translations) — kept in `$XDG_CONFIG_HOME/kalango/cast/ajustes.json` (a private file), and the way to the
//! page where each other setting acts (the output folder and the profile on the Studio, the sound on Audio, the keys
//! on Control, and so on).

use std::cell::RefCell;
use std::collections::BTreeMap;
use std::io::Write;
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::rc::Rc;

use cast_core::{tr, trf};
use gtk::prelude::*;
use gtk::{gdk, gio, glib};
use serde_json::{json, Value};

use crate::model::Profile;
use crate::studio::Section;
use crate::ui::widgets::{hbox, label, line_height, vbox};

/// The window's theme.
#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub enum Theme {
    /// The KalangoOS default, whatever the system says.
    #[default]
    Dark,
    Light,
    /// The system's choice (the desktop portal's colour scheme), followed as it changes.
    System,
}

impl Theme {
    pub const ALL: [Theme; 3] = [Theme::Dark, Theme::Light, Theme::System];

    pub fn key(self) -> &'static str {
        match self {
            Theme::Dark => "dark",
            Theme::Light => "light",
            Theme::System => "system",
        }
    }

    fn from_key(s: &str) -> Option<Theme> {
        Theme::ALL.into_iter().find(|t| t.key() == s)
    }

    pub fn title(self) -> &'static str {
        match self {
            Theme::Dark => tr("Dark (default)"),
            Theme::Light => tr("Light"),
            Theme::System => tr("Follow the system"),
        }
    }
}

/// The app's own choices.
#[derive(Clone, Debug, PartialEq)]
pub struct Prefs {
    pub theme: Theme,
    /// Preview and Program apart: a scene picked goes to the Preview and on the air with Switch (on), or on the air at
    /// once (off).
    pub studio_mode: bool,
    /// Each profile's safe scene (by the profile's key): the scene the panic key puts on the air, by its name.
    pub safe_scene: BTreeMap<String, String>,
    /// The AI Director's page, as the person left it.
    pub director: DirectorPrefs,
    /// The live captions' page, as the person left it.
    pub captions: CaptionPrefs,
    /// The Custom profile's frame rate, bitrate and sounds.
    pub custom: CustomProfile,
    /// Where the recordings go (None: the person's Videos folder), as picked on the Studio.
    pub folder: Option<PathBuf>,
}

/// The Custom profile's frame rate (one of [`CUSTOM_FPS`]), bitrate (kbit/s, within [`CUSTOM_KBPS`]) and the sounds
/// the person left on the Studio's switches.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CustomProfile {
    pub fps: u32,
    pub kbps: u32,
    pub desktop_audio: bool,
    pub mic: bool,
}

/// The frame rates the Custom profile offers.
pub const CUSTOM_FPS: [u32; 4] = [24, 30, 50, 60];
/// The bitrates the Custom profile takes (kbit/s): what the encoders and a live take.
pub const CUSTOM_KBPS: std::ops::RangeInclusive<u32> = 1_000..=50_000;

impl Default for CustomProfile {
    /// The Work profile's: 30 fps at 6 Mbit/s, the computer's sound and the microphone.
    fn default() -> Self {
        CustomProfile { fps: 30, kbps: 6_000, desktop_audio: true, mic: true }
    }
}

impl CustomProfile {
    fn from_json(v: &Value) -> CustomProfile {
        let d = CustomProfile::default();
        let fps = v["fps"].as_u64().and_then(|f| u32::try_from(f).ok()).filter(|f| CUSTOM_FPS.contains(f)).unwrap_or(d.fps);
        let kbps = v["kbps"].as_u64().and_then(|k| u32::try_from(k).ok()).filter(|k| CUSTOM_KBPS.contains(k)).unwrap_or(d.kbps);
        CustomProfile { fps, kbps, desktop_audio: v["desktop_audio"].as_bool().unwrap_or(d.desktop_audio), mic: v["mic"].as_bool().unwrap_or(d.mic) }
    }

    fn to_json(self) -> Value {
        json!({"fps": self.fps, "kbps": self.kbps, "desktop_audio": self.desktop_audio, "mic": self.mic})
    }
}

/// The Custom profile as kept (what [`Profile::preset`] gives it).
pub fn custom_profile() -> CustomProfile {
    prefs().custom
}

/// The recording folder kept (an absolute path; whether it can still be used is checked where it is used).
fn kept_folder(v: &Value) -> Option<PathBuf> {
    let p = PathBuf::from(v.as_str().filter(|s| !s.is_empty() && s.len() <= 4096)?);
    p.is_absolute().then_some(p)
}

impl Default for Prefs {
    fn default() -> Self {
        Prefs {
            theme: Theme::Dark,
            studio_mode: true,
            safe_scene: BTreeMap::new(),
            director: DirectorPrefs::default(),
            captions: CaptionPrefs::default(),
            custom: CustomProfile::default(),
            folder: None,
        }
    }
}

/// The AI Director's choices: whether the person turned it on, the level it goes to when on (kept while it is off: what
/// turning Manual mode off asks for) and what it may deal with.
#[derive(Clone, Debug, PartialEq)]
pub struct DirectorPrefs {
    pub on: bool,
    /// Never Manual (that is `on: false`).
    pub level: crate::director::Autonomy,
    pub marks: bool,
    pub clips: bool,
    pub scenes: bool,
    pub mutes: bool,
}

impl Default for DirectorPrefs {
    /// As drawn: off, "Proposes" beside the switch; marks and clips allowed, scenes and mutes not.
    fn default() -> Self {
        DirectorPrefs { on: false, level: crate::director::Autonomy::Proposes, marks: true, clips: true, scenes: false, mutes: false }
    }
}

/// The live captions' choices: whether the person turned them on (they come on alone at the start only with an «Always»
/// permission for the microphone: [`crate::captions::may_start_alone`]), the language spoken, the ones translated into,
/// and the outputs that are not the scenes' (the .vtt beside the recording, the live's track).
#[derive(Clone, Debug, PartialEq)]
pub struct CaptionPrefs {
    pub on: bool,
    pub language: String,
    pub translations: Vec<String>,
    pub vtt: bool,
    pub live_track: bool,
}

impl Default for CaptionPrefs {
    fn default() -> Self {
        CaptionPrefs { on: false, language: String::from("pt"), translations: Vec::new(), vtt: true, live_track: true }
    }
}

impl DirectorPrefs {
    fn from_json(v: &Value) -> DirectorPrefs {
        let d = DirectorPrefs::default();
        let flag = |k: &str, d: bool| v[k].as_bool().unwrap_or(d);
        DirectorPrefs {
            on: flag("on", d.on),
            level: v["level"].as_str().and_then(crate::director::level_of).unwrap_or(d.level),
            marks: flag("marks", d.marks),
            clips: flag("clips", d.clips),
            scenes: flag("scenes", d.scenes),
            mutes: flag("mutes", d.mutes),
        }
    }

    fn to_json(&self) -> Value {
        json!({"on": self.on, "level": crate::director::level_key(self.level), "marks": self.marks, "clips": self.clips,
               "scenes": self.scenes, "mutes": self.mutes})
    }
}

impl CaptionPrefs {
    fn from_json(v: &Value) -> CaptionPrefs {
        let d = CaptionPrefs::default();
        let language = v["language"].as_str().filter(|l| crate::captions::SPOKEN_LANGUAGES.contains(l)).map_or(d.language.clone(), str::to_string);
        // only languages the page has, each once, never the one spoken
        let mut translations: Vec<String> = Vec::new();
        for l in v["translations"].as_array().into_iter().flatten().filter_map(Value::as_str) {
            if crate::captions::TRANSLATION_LANGUAGES.iter().any(|(c, _)| *c == l) && l != language && !translations.iter().any(|t| t == l) {
                translations.push(l.to_string());
            }
        }
        CaptionPrefs {
            on: v["on"].as_bool().unwrap_or(d.on),
            language,
            translations,
            vtt: v["vtt"].as_bool().unwrap_or(d.vtt),
            live_track: v["live_track"].as_bool().unwrap_or(d.live_track),
        }
    }

    fn to_json(&self) -> Value {
        json!({"on": self.on, "language": self.language, "translations": self.translations, "vtt": self.vtt, "live_track": self.live_track})
    }
}

/// The most a settings file can be: anything bigger is not one (read as the defaults).
const MAX_FILE: u64 = 64 * 1024;
/// The most characters of a scene's name kept as the safe scene.
const MAX_NAME: usize = 200;

impl Prefs {
    /// What a file holds, each value checked on its own: what is missing, unknown or of the wrong kind is the default.
    pub fn from_json(v: &Value) -> Prefs {
        let d = Prefs::default();
        let safe_scene = v["safe_scene"]
            .as_object()
            .map(|m| {
                m.iter()
                    .filter(|(k, _)| Profile::ALL.iter().any(|p| crate::scenes::profile_key(*p) == k.as_str()))
                    .filter_map(|(k, v)| v.as_str().filter(|s| !s.is_empty() && s.chars().count() <= MAX_NAME).map(|s| (k.clone(), s.to_string())))
                    .collect()
            })
            .unwrap_or_default();
        Prefs {
            theme: v["theme"].as_str().and_then(Theme::from_key).unwrap_or(d.theme),
            studio_mode: v["studio_mode"].as_bool().unwrap_or(d.studio_mode),
            safe_scene,
            director: DirectorPrefs::from_json(&v["director"]),
            captions: CaptionPrefs::from_json(&v["captions"]),
            custom: CustomProfile::from_json(&v["custom"]),
            folder: kept_folder(&v["folder"]),
        }
    }

    pub fn to_json(&self) -> Value {
        let mut v = json!({"theme": self.theme.key(), "studio_mode": self.studio_mode, "safe_scene": self.safe_scene,
               "director": self.director.to_json(), "captions": self.captions.to_json()});
        v["custom"] = self.custom.to_json();
        if let Some(f) = &self.folder {
            v["folder"] = json!(f.to_string_lossy());
        }
        v
    }

    /// The safe scene of `profile`, by name.
    pub fn safe_scene_of(&self, profile: Profile) -> Option<&str> {
        self.safe_scene.get(crate::scenes::profile_key(profile)).map(String::as_str)
    }
}

/// `$XDG_CONFIG_HOME/kalango/cast/ajustes.json`.
#[cfg_attr(test, allow(dead_code))]
pub fn store_path() -> PathBuf {
    glib::user_config_dir().join("kalango").join("cast").join("ajustes.json")
}

/// The choices kept in `path` (the defaults when there are none, or what is there is not a settings file).
pub fn load_from(path: &Path) -> Prefs {
    let text = match std::fs::metadata(path) {
        Ok(m) if m.is_file() && m.len() <= MAX_FILE => std::fs::read_to_string(path).ok(),
        _ => None,
    };
    Prefs::from_json(&text.and_then(|t| serde_json::from_str(&t).ok()).unwrap_or(Value::Null))
}

/// Keeps `prefs` in `path`: a private file (0600), written beside and renamed, never through a link.
pub fn save_to(path: &Path, prefs: &Prefs) -> std::io::Result<()> {
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let tmp = path.with_extension("json.tmp");
    let _ = std::fs::remove_file(&tmp);
    let mut f = std::fs::OpenOptions::new().write(true).create_new(true).mode(0o600).custom_flags(libc::O_NOFOLLOW).open(&tmp)?;
    f.write_all(prefs.to_json().to_string().as_bytes())?;
    f.sync_all()?;
    std::fs::rename(tmp, path)
}

thread_local! {
    /// Where the choices are kept ([`store_path`]; a test's own file in the tests).
    static STORE: RefCell<Option<PathBuf>> = const { RefCell::new(None) };
    /// The choices in use (read once, on the GTK thread).
    static PREFS: RefCell<Option<Prefs>> = const { RefCell::new(None) };
    /// The window's style sheet: its provider and what makes it for a theme (light or not).
    static SHEET: RefCell<Option<(gtk::CssProvider, Sheet)>> = const { RefCell::new(None) };
    /// The light-or-dark the sheet has now, and the system's last word (the portal's colour scheme).
    static SHOWN: std::cell::Cell<Option<bool>> = const { std::cell::Cell::new(None) };
    static SYSTEM: std::cell::Cell<Option<bool>> = const { std::cell::Cell::new(None) };
    /// What wants to know when a choice changes (the pages that show it).
    static WATCHERS: RefCell<Vec<Watcher>> = const { RefCell::new(Vec::new()) };
}

/// What makes the window's style sheet for a theme (light or not).
type Sheet = Rc<dyn Fn(bool) -> String>;
/// Who wants to know when a choice changes.
type Watcher = Rc<dyn Fn(&Prefs)>;

/// Where the choices are kept (in the tests, a file of the test process's own until one says where: never the person's).
fn store() -> PathBuf {
    #[cfg(test)]
    let person = || cast_core::testing::path("ajustes.json");
    #[cfg(not(test))]
    let person = store_path;
    STORE.with(|s| s.borrow().clone()).unwrap_or_else(person)
}

/// The tests keep the choices in a file of their own (never the person's), read again from it.
#[cfg(test)]
pub fn keep_in(path: PathBuf) {
    STORE.with(|s| *s.borrow_mut() = Some(path));
    PREFS.with(|p| *p.borrow_mut() = None);
}

/// The choices in use.
pub fn prefs() -> Prefs {
    PREFS.with(|p| p.borrow_mut().get_or_insert_with(|| load_from(&store())).clone())
}

/// Changes the choices, keeps them (off the GTK thread, the latest wins) and tells whoever watches; the theme is put
/// on at once.
pub fn change(f: impl FnOnce(&mut Prefs)) {
    let mut next = prefs();
    let before = next.clone();
    f(&mut next);
    if next == before {
        return;
    }
    PREFS.with(|p| *p.borrow_mut() = Some(next.clone()));
    save_soon(next.clone());
    if next.theme != before.theme {
        apply_theme();
    }
    let watchers = WATCHERS.with(|w| w.borrow().clone());
    for w in watchers {
        w(&next);
    }
}

/// Calls `f` with the choices whenever they change.
pub fn watch(f: impl Fn(&Prefs) + 'static) {
    WATCHERS.with(|w| w.borrow_mut().push(Rc::new(f)));
}

/// Writes the choices on a thread of its own: the latest asked is what ends on disk (never a stuck disk on the GTK
/// thread).
fn save_soon(p: Prefs) {
    use std::sync::{mpsc, Mutex, OnceLock};
    static TX: OnceLock<Mutex<mpsc::Sender<(PathBuf, Prefs)>>> = OnceLock::new();
    let tx = TX.get_or_init(|| {
        let (tx, rx) = mpsc::channel::<(PathBuf, Prefs)>();
        std::thread::Builder::new()
            .name("cast-settings".into())
            .spawn(move || {
                while let Ok(mut last) = rx.recv() {
                    while let Ok(newer) = rx.try_recv() {
                        last = newer;
                    }
                    if let Err(e) = save_to(&last.0, &last.1) {
                        crate::say!("kalango-cast-app: {}", trf("The settings could not be kept: {why}", &[("why", e.to_string())]));
                    }
                }
            })
            .ok();
        Mutex::new(tx)
    });
    if let Ok(tx) = tx.lock() {
        let _ = tx.send((store(), p));
    }
}

/// What `KALANGO_CAST_TEMA` asks (captures and tests): claro/light, escuro/dark or sistema/system.
fn asked_by_env() -> Option<Theme> {
    match std::env::var("KALANGO_CAST_TEMA").ok().as_deref() {
        Some("claro" | "light") => Some(Theme::Light),
        Some("escuro" | "dark") => Some(Theme::Dark),
        Some("sistema" | "system") => Some(Theme::System),
        _ => None,
    }
}

/// The theme in use: `KALANGO_CAST_TEMA` if set, else the person's choice.
pub fn theme_in_use() -> Theme {
    asked_by_env().unwrap_or_else(|| prefs().theme)
}

/// Whether a theme is light: the system's word for "follow the system" (light when it said so, dark when it said dark
/// or said nothing: the KalangoOS default).
pub fn is_light(theme: Theme, system: Option<bool>) -> bool {
    match theme {
        Theme::Dark => false,
        Theme::Light => true,
        Theme::System => system.unwrap_or(false),
    }
}

/// Whether the window is light now.
pub fn light_now() -> bool {
    is_light(theme_in_use(), SYSTEM.with(|s| s.get()))
}

/// The portal's colour scheme as light or not (1: prefers dark, 2: prefers light, 0: no preference = the system's
/// default appearance, light on the desktops that say 0); None for anything else.
pub fn scheme_is_light(v: u32) -> Option<bool> {
    match v {
        0 | 2 => Some(true),
        1 => Some(false),
        _ => None,
    }
}

/// What a value holds once its variants are opened (`v` inside `v`...).
fn unwrapped(mut v: glib::Variant) -> glib::Variant {
    while v.type_() == glib::VariantTy::VARIANT {
        match v.as_variant() {
            Some(inner) => v = inner,
            None => break,
        }
    }
    v
}

/// The `u` inside an answer of the portal (`ReadOne` gives `(v)`, the older `Read` `(v)` holding a `v`).
fn scheme_of(answer: &glib::Variant) -> Option<u32> {
    if !answer.is_container() || answer.n_children() == 0 {
        return None;
    }
    unwrapped(answer.child_value(0)).get::<u32>()
}

/// Puts the style sheet on the display: made by `sheet` for the theme in use, and made again when the theme changes
/// (the choice here, or the system's when it is followed).
pub fn install_theme(display: &gdk::Display, sheet: impl Fn(bool) -> String + 'static) {
    let provider = gtk::CssProvider::new();
    gtk::style_context_add_provider_for_display(display, &provider, gtk::STYLE_PROVIDER_PRIORITY_USER + 1);
    SHEET.with(|s| *s.borrow_mut() = Some((provider, Rc::new(sheet))));
    apply_theme();
    // (the tests never ask the person's desktop)
    #[cfg(not(test))]
    follow_the_system();
}

/// Makes the sheet again if the light-or-dark changed (and GTK's own widgets with it).
fn apply_theme() {
    let light = light_now();
    if SHOWN.with(|s| s.replace(Some(light))) == Some(light) {
        return;
    }
    if let Some(settings) = gtk::Settings::default() {
        // GTK's own theme, never the desktop's (a theme like "Lunar" from the session would round, pad and size the
        // widgets the sheet does not set): the design is drawn on GTK's defaults; a dark GTK theme under light tokens
        // leaves the buttons' text white on white
        settings.set_gtk_theme_name(Some("Default"));
        settings.set_gtk_application_prefer_dark_theme(!light);
    }
    SHEET.with(|s| {
        if let Some((provider, sheet)) = s.borrow().as_ref() {
            provider.load_from_string(&sheet(light));
        }
    });
}

/// Asks the desktop portal for the system's colour scheme (never blocking the window: the answer comes later) and
/// listens for its changes; each answer puts the theme on again when the system is followed.
#[cfg_attr(test, allow(dead_code))]
fn follow_the_system() {
    let Ok(bus) = gio::bus_get_sync(gio::BusType::Session, gio::Cancellable::NONE) else { return };
    let heard = |light: Option<bool>| {
        if let Some(l) = light {
            SYSTEM.with(|s| s.set(Some(l)));
            apply_theme();
        }
    };
    bus.call(
        Some("org.freedesktop.portal.Desktop"),
        "/org/freedesktop/portal/desktop",
        "org.freedesktop.portal.Settings",
        "ReadOne",
        Some(&("org.freedesktop.appearance", "color-scheme").to_variant()),
        None,
        gio::DBusCallFlags::NONE,
        2000,
        gio::Cancellable::NONE,
        move |r| heard(r.ok().as_ref().and_then(scheme_of).and_then(scheme_is_light)),
    );
    // (kept for the window's life: the subscription ends with the process)
    let _id = bus.signal_subscribe(
        Some("org.freedesktop.portal.Desktop"),
        Some("org.freedesktop.portal.Settings"),
        Some("SettingChanged"),
        Some("/org/freedesktop/portal/desktop"),
        None,
        gio::DBusSignalFlags::NONE,
        move |_, _, _, _, _, params| {
            let ns = params.child_value(0).get::<String>();
            let key = params.child_value(1).get::<String>();
            if ns.as_deref() == Some("org.freedesktop.appearance") && key.as_deref() == Some("color-scheme") && params.n_children() > 2 {
                heard(unwrapped(params.child_value(2)).get::<u32>().and_then(scheme_is_light));
            }
        },
    );
}

/// What the Ajustes page needs from the window.
pub struct PageDeps {
    pub window: gtk::ApplicationWindow,
    /// Goes to a page of the rail.
    pub go: Rc<dyn Fn(Section)>,
    /// Every profile's scenes (the safe scene is picked among the current profile's).
    pub scenes: Rc<RefCell<crate::scenes::Scenes>>,
    /// The profiles' toggles (the one on is the current profile).
    pub profiles: Vec<(Profile, gtk::ToggleButton)>,
}

/// The width of the page's column, and what the rail and the page's margins take from the window.
const PAGE_W: i32 = 720;
const RAIL_AND_MARGINS: i32 = 64 + 48;
/// The room between the two columns, when there are two.
const COLUMN_GAP: i32 = 24;

/// For a window `w` px wide: whether the page has two columns, and each one's width.
fn columns(w: i32) -> (bool, i32) {
    let room = w - RAIL_AND_MARGINS;
    if room >= 2 * PAGE_W + COLUMN_GAP {
        (true, (room - COLUMN_GAP) / 2)
    } else {
        (false, PAGE_W.min(room).max(280))
    }
}

/// A section's title in capitals, 16 px above it.
fn section(text: &str) -> gtk::Label {
    let l = crate::planned::caps(text);
    l.set_margin_top(16);
    l
}

/// A row of a panel: its title and what it does, then `end` at the right.
fn row(title: &str, sub: &str, end: &impl IsA<gtk::Widget>) -> gtk::Box {
    let r = hbox(12);
    r.add_css_class("set-row");
    let c = vbox(3);
    c.set_hexpand(true);
    c.set_valign(gtk::Align::Center);
    let t = label(title, &["t12", "medium"]);
    line_height(&t, 15);
    c.append(&t);
    if !sub.is_empty() {
        c.append(&crate::planned::wrap(sub, &["t11", "muted"]));
    }
    r.append(&c);
    end.set_valign(gtk::Align::Center);
    r.append(end);
    r
}

/// The current profile (the toggle that is on).
fn current_profile(profiles: &[(Profile, gtk::ToggleButton)]) -> Profile {
    profiles.iter().find(|(_, b)| b.is_active()).map(|(p, _)| *p).unwrap_or(Profile::Work)
}

/// The names of `profile`'s scenes.
fn scene_names(scenes: &RefCell<crate::scenes::Scenes>, profile: Profile) -> Vec<String> {
    scenes
        .borrow()
        .collections
        .get(crate::scenes::profile_key(profile))
        .map(|c| c.scenes.iter().map(|s| s.name.clone()).collect())
        .unwrap_or_default()
}

/// The Custom profile's row: its frame rate (a drop-down of [`CUSTOM_FPS`]) and bitrate (Mbit/s), kept at once.
fn custom_rate_row() -> gtk::Box {
    let now = prefs().custom;
    let names: Vec<String> = CUSTOM_FPS.iter().map(|f| trf("{n} fps", &[("n", f.to_string())])).collect();
    let fps = gtk::DropDown::from_strings(&names.iter().map(String::as_str).collect::<Vec<_>>());
    fps.add_css_class("studio-dd");
    fps.set_widget_name("settings-custom-fps");
    fps.set_selected(CUSTOM_FPS.iter().position(|f| *f == now.fps).unwrap_or(1) as u32);
    let (lo, hi) = (f64::from(*CUSTOM_KBPS.start()) / 1000.0, f64::from(*CUSTOM_KBPS.end()) / 1000.0);
    let mbps = gtk::SpinButton::with_range(lo, hi, 0.5);
    mbps.set_digits(1);
    mbps.set_widget_name("settings-custom-mbps");
    mbps.set_value(f64::from(now.kbps) / 1000.0);
    mbps.set_tooltip_text(Some(tr("Bitrate in Mbit/s")));
    let unit = label(tr("Mbit/s"), &["t11", "muted"]);
    let end = hbox(8);
    end.append(&fps);
    end.append(&mbps);
    end.append(&unit);
    fps.connect_selected_notify(|dd| {
        if let Some(f) = CUSTOM_FPS.get(dd.selected() as usize).copied() {
            change(|p| p.custom.fps = f);
        }
    });
    mbps.connect_value_changed(|s| {
        let kbps = ((s.value() * 1000.0).round() as u32).clamp(*CUSTOM_KBPS.start(), *CUSTOM_KBPS.end());
        change(|p| p.custom.kbps = kbps);
    });
    row(
        tr("Custom profile"),
        tr("The frame rate and the bitrate the Custom profile records with; the sound is what the Studio's switches say."),
        &end,
    )
}

/// The page.
pub fn page(d: PageDeps) -> gtk::Box {
    let root = crate::planned::page_root(crate::planned::header(
        tr("Settings"),
        tr("The app's own choices; every other setting is on the page where it acts"),
        &[],
    ));
    // two columns of choices where the window has room for both (the app's own choices; where every other one is),
    // else one under the other
    let cols = vbox(0);
    cols.add_css_class("perf-body");
    cols.add_css_class("set-body");
    cols.set_halign(gtk::Align::Start);
    let body = vbox(0);
    let right = vbox(0);
    cols.append(&body);
    cols.append(&right);

    // ---- appearance
    let appearance = crate::planned::caps(tr("Appearance"));
    appearance.set_margin_top(3);
    body.append(&appearance);
    let panel = vbox(0);
    panel.add_css_class("perf-panel");
    panel.set_margin_top(8);
    let seg = hbox(2);
    seg.add_css_class("approve-seg");
    seg.add_css_class("seg32");
    seg.set_widget_name("theme-choice");
    let mut theme_btns: Vec<(Theme, gtk::Button)> = Vec::new();
    for t in Theme::ALL {
        let b = gtk::Button::builder().label(t.title()).css_classes(["approve-opt"]).build();
        b.set_widget_name(&format!("theme-{}", t.key()));
        seg.append(&b);
        theme_btns.push((t, b));
    }
    let theme_note = label("", &["t11", "muted"]);
    theme_note.set_xalign(0.0);
    let theme_row = row(tr("Theme"), tr("Kalango Cast opens dark unless you choose otherwise."), &seg);
    panel.append(&theme_row);
    panel.append(&theme_note);
    body.append(&panel);
    let show_theme = {
        let (btns, note) = (theme_btns.clone(), theme_note.clone());
        Rc::new(move || {
            let chosen = prefs().theme;
            for (t, b) in &btns {
                if *t == chosen {
                    b.add_css_class("on");
                } else {
                    b.remove_css_class("on");
                }
            }
            let forced = asked_by_env().filter(|t| *t != chosen);
            note.set_label(&match (forced, chosen) {
                (Some(t), _) => trf("KALANGO_CAST_TEMA asks for “{theme}” in this window.", &[("theme", t.title().to_string())]),
                (None, Theme::System) => match SYSTEM.with(|s| s.get()) {
                    Some(true) => tr("The system asks for light now.").to_string(),
                    Some(false) => tr("The system asks for dark now.").to_string(),
                    None => tr("The system says nothing (no desktop portal): dark, the KalangoOS default.").to_string(),
                },
                _ => String::new(),
            });
            note.set_visible(!note.label().is_empty());
        })
    };
    show_theme();
    for (t, b) in &theme_btns {
        let t = *t;
        b.connect_clicked(move |_| change(|p| p.theme = t));
    }

    // ---- the Studio's switching and the panic key
    body.append(&section(tr("Studio")));
    let studio = vbox(0);
    studio.add_css_class("perf-panel");
    studio.set_margin_top(8);
    let mode = gtk::Switch::builder().css_classes(["toggle30"]).name("settings-studio-mode").build();
    mode.set_active(prefs().studio_mode);
    mode.connect_active_notify(|s| {
        let on = s.is_active();
        change(|p| p.studio_mode = on);
    });
    studio.append(&row(
        tr("Studio mode"),
        tr("Preview and Program apart: while recording, the scene you pick goes to the Preview and on the air with Switch. Off, it goes on the air at once."),
        &mode,
    ));
    let safe_dd = gtk::DropDown::from_strings(&[]);
    safe_dd.add_css_class("studio-dd");
    safe_dd.set_widget_name("settings-safe-scene");
    safe_dd.set_size_request(220, -1);
    let safe_row = row(
        tr("Panic: safe scene"),
        tr("Ctrl+Shift+P puts this scene on the air at once (a cut) and mutes the microphone and the computer sound."),
        &safe_dd,
    );
    studio.append(&safe_row);
    let safe_note = label("", &["t11", "muted"]);
    safe_note.set_xalign(0.0);
    safe_note.set_wrap(true);
    studio.append(&safe_note);
    body.append(&studio);
    // the drop-down lists "None" and the current profile's scenes, the safe one picked (filled again when the page
    // shows and when a profile or a choice changes; while it is filled, picking decides nothing)
    let filling = Rc::new(std::cell::Cell::new(false));
    let fill_safe = {
        let (dd, scenes, profiles, filling, note) = (safe_dd.clone(), d.scenes.clone(), d.profiles.clone(), filling.clone(), safe_note.clone());
        Rc::new(move || {
            let profile = current_profile(&profiles);
            let names = scene_names(&scenes, profile);
            let safe = prefs().safe_scene_of(profile).map(str::to_string);
            let mut items: Vec<String> = vec![tr("None").to_string()];
            items.extend(names.iter().cloned());
            let at = safe.as_ref().and_then(|s| names.iter().position(|n| n == s)).map_or(0, |i| i + 1);
            filling.set(true);
            // the list made again only when the scenes changed (never under the person's own pick)
            let shown: Vec<String> = dd
                .model()
                .and_downcast::<gtk::StringList>()
                .map(|l| (0..l.n_items()).filter_map(|i| l.string(i)).map(|s| s.to_string()).collect())
                .unwrap_or_default();
            if shown != items {
                let list = gtk::StringList::new(&items.iter().map(String::as_str).collect::<Vec<_>>());
                dd.set_model(Some(&list));
            }
            if dd.selected() != at as u32 {
                dd.set_selected(at as u32);
            }
            filling.set(false);
            note.set_label(&match (&safe, at) {
                (Some(s), 0) => trf("The safe scene “{name}” is not in this profile's scenes any more: pick another.", &[("name", s.clone())]),
                (None, _) => tr("With no safe scene, the panic key only mutes.").to_string(),
                _ => String::new(),
            });
            note.set_visible(!note.label().is_empty());
        })
    };
    {
        let (profiles, filling, scenes) = (d.profiles.clone(), filling.clone(), d.scenes.clone());
        safe_dd.connect_selected_notify(move |dd| {
            if filling.get() {
                return;
            }
            let profile = current_profile(&profiles);
            let key = crate::scenes::profile_key(profile).to_string();
            let pick = dd.selected() as usize;
            let name = pick.checked_sub(1).and_then(|i| scene_names(&scenes, profile).get(i).cloned());
            change(|p| match name {
                Some(n) => {
                    p.safe_scene.insert(key, n);
                }
                None => {
                    p.safe_scene.remove(&key);
                }
            });
        });
    }
    fill_safe();
    for (_, b) in &d.profiles {
        let fill = fill_safe.clone();
        b.connect_toggled(move |b| {
            if b.is_active() {
                fill();
            }
        });
    }

    // ---- the Custom profile's frame rate and bitrate (the other profiles set their own)
    let custom = custom_rate_row();
    studio.append(&custom);

    // ---- where each other setting is
    let where_title = section(tr("Where each setting is"));
    right.append(&where_title);
    let links = vbox(0);
    links.add_css_class("perf-panel");
    links.set_margin_top(8);
    for (title, sub, to) in [
        (tr("Output folder, profile and cursor"), tr("On the Studio: the output health card and the collection"), Section::Studio),
        (tr("Microphone, computer sound and ISO tracks"), tr("Audio: what the recording takes, and Kalango Audio for effects"), Section::Audio),
        (tr("Shortcuts, obs-websocket and configuration as code"), tr("Control"), Section::Control),
        (tr("Streaming destinations"), tr("Streaming: the keys stay in a private file on this computer"), Section::Broadcast),
        (tr("Captions"), tr("Language, style, size and burning them into the video"), Section::Captions),
        (tr("Replay buffer and performance"), tr("Performance"), Section::Performance),
        (tr("What the AI Director may do alone"), tr("AI Director"), Section::Director),
    ] {
        let open = gtk::Button::builder().label(tr("Open")).css_classes(["after-btn"]).build();
        let go = d.go.clone();
        open.connect_clicked(move |_| go(to));
        links.append(&row(title, sub, &open));
    }
    {
        // the recording service's consent: a file of its own, beside the app's
        let folder = gtk::Button::builder().label(tr("Show the folder")).css_classes(["after-btn"]).build();
        let window = d.window.clone();
        folder.connect_clicked(move |_| {
            let dir = glib::user_config_dir().join("kalango");
            crate::dialogs::reveal(window.upcast_ref(), crate::dialogs::Reveal::Folder(dir));
        });
        links.append(&row(
            tr("Who may record without asking"),
            tr("The recording service's consent: ~/.config/kalango/cast.toml; the programs allowed for longer are on Control"),
            &folder,
        ));
    }
    right.append(&links);

    // ---- about
    right.append(&section(tr("About")));
    let about = vbox(0);
    about.add_css_class("perf-panel");
    about.set_margin_top(8);
    let about_btn = gtk::Button::builder().label(tr("About Kalango Cast")).css_classes(["after-btn"]).build();
    {
        let window = d.window.clone();
        about_btn.connect_clicked(move |_| crate::dialogs::about(window.upcast_ref()));
    }
    about.append(&row(
        &trf("Kalango Cast {version}", &[("version", env!("CARGO_PKG_VERSION").to_string())]),
        tr("GPL-3.0 · the code is public"),
        &about_btn,
    ));
    right.append(&about);
    // the design's column: 720 px, or what a narrower window has (never wider than the window); two columns sharing
    // the room once it holds two
    {
        let (cols, body, right, where_title) = (cols.downgrade(), body.downgrade(), right.downgrade(), where_title.downgrade());
        crate::ui::widgets::on_window_width(move |w| {
            let (Some(cols), Some(body), Some(right), Some(where_title)) = (cols.upgrade(), body.upgrade(), right.upgrade(), where_title.upgrade())
            else {
                return;
            };
            let (two, width) = columns(w);
            cols.set_orientation(if two { gtk::Orientation::Horizontal } else { gtk::Orientation::Vertical });
            cols.set_spacing(if two { COLUMN_GAP } else { 0 });
            body.set_size_request(width, -1);
            right.set_size_request(width, -1);
            // side by side, both columns start at the same line
            where_title.set_margin_top(if two { 3 } else { 16 });
        });
    }
    root.append(&cols);

    // what changes elsewhere (the session bar's switch, the theme) shows here too
    {
        let (mode, show_theme, fill) = (mode.downgrade(), show_theme.clone(), fill_safe.clone());
        watch(move |p| {
            if let Some(m) = mode.upgrade() {
                if m.is_active() != p.studio_mode {
                    m.set_active(p.studio_mode);
                }
            }
            show_theme();
            fill();
        });
    }
    {
        let (show_theme, fill) = (show_theme.clone(), fill_safe.clone());
        root.connect_map(move |_| {
            show_theme();
            fill();
        });
    }
    root
}

/// The page's rules.
pub const CSS: &str = r#"
.set-row { min-height: 40px; padding: 6px 0; }
.set-row + .set-row { border-top: 1px solid @k_border; }
"#;

#[cfg(test)]
mod tests {
    use super::*;

    /// Ajustes takes the window's room: one column of the design's 720 px (or what a narrower window has), two side
    /// by side once the window holds two, sharing all of it.
    #[test]
    fn the_page_takes_the_windows_room() {
        assert_eq!(columns(1280), (false, 720));
        assert_eq!(columns(600), (false, 600 - RAIL_AND_MARGINS));
        assert_eq!(columns(300), (false, 280));
        let (two, width) = columns(1920);
        assert!(two);
        assert_eq!(2 * width + COLUMN_GAP + RAIL_AND_MARGINS, 1920);
        assert!(!columns(2 * PAGE_W + COLUMN_GAP + RAIL_AND_MARGINS - 1).0);
    }

    #[test]
    fn the_defaults_are_dark_and_studio_mode() {
        let p = Prefs::default();
        assert_eq!(p.theme, Theme::Dark, "the app opens dark unless the person chose otherwise");
        assert!(p.studio_mode);
        assert_eq!(Prefs::from_json(&Value::Null), p, "no file: the defaults");
        assert!(!is_light(Theme::Dark, Some(true)), "dark stays dark whatever the system says");
        assert!(is_light(Theme::Light, Some(false)));
        assert!(is_light(Theme::System, Some(true)) && !is_light(Theme::System, Some(false)));
        assert!(!is_light(Theme::System, None), "a system that says nothing: dark, the KalangoOS default");
    }

    /// The Director's and the captions' choices are kept and come back as they were; what is not theirs (an unknown
    /// level or language, a translation into the language spoken, the same one twice, a value of the wrong kind) is the
    /// default, each value on its own.
    #[test]
    fn the_director_and_captions_choices_come_back_as_they_were_left() {
        use crate::director::Autonomy;
        let d = Prefs::default();
        assert_eq!(
            (d.director.on, d.director.level, d.director.marks, d.director.clips, d.director.scenes, d.director.mutes),
            (false, Autonomy::Proposes, true, true, false, false)
        );
        assert_eq!(
            (d.captions.on, d.captions.language.as_str(), d.captions.translations.len(), d.captions.vtt, d.captions.live_track),
            (false, "pt", 0, true, true)
        );
        for level in [Autonomy::Watches, Autonomy::Proposes, Autonomy::Acts] {
            let p = Prefs {
                director: DirectorPrefs { on: true, level, marks: false, clips: false, scenes: true, mutes: true },
                captions: CaptionPrefs {
                    on: true,
                    language: "es".into(),
                    translations: vec!["de".into(), "en".into()],
                    vtt: false,
                    live_track: false,
                },
                ..Prefs::default()
            };
            let back = Prefs::from_json(&serde_json::from_str(&p.to_json().to_string()).unwrap());
            assert_eq!(back, p, "{level:?}");
        }
        let odd = json!({
            "director": {"on": "yes", "level": "manual", "marks": 0, "scenes": true},
            "captions": {"on": true, "language": "en", "translations": ["en", "fr", "fr", "xx", 3, "it"], "vtt": "no", "live_track": false},
        });
        let p = Prefs::from_json(&odd);
        assert_eq!(p.director, DirectorPrefs { scenes: true, ..DirectorPrefs::default() }, "Manual is no level; the rest is the default");
        assert_eq!(
            p.captions,
            CaptionPrefs { on: true, language: "en".into(), translations: vec!["fr".into(), "it".into()], vtt: true, live_track: false }
        );
        let p = Prefs::from_json(&json!({"captions": {"language": "xx"}, "director": {"level": "acts"}}));
        assert_eq!((p.captions.language.as_str(), p.director.level, p.director.on), ("pt", Autonomy::Acts, false));
    }

    #[test]
    fn the_portal_scheme_is_read() {
        assert_eq!(scheme_is_light(1), Some(false));
        assert_eq!(scheme_is_light(2), Some(true));
        assert_eq!(scheme_is_light(0), Some(true), "no preference is the desktop's default appearance");
        assert_eq!(scheme_is_light(7), None);
        // ReadOne's (v) and Read's (v) holding a v
        let one = glib::Variant::tuple_from_iter([glib::Variant::from_variant(&2u32.to_variant())]);
        let old = glib::Variant::tuple_from_iter([glib::Variant::from_variant(&glib::Variant::from_variant(&1u32.to_variant()))]);
        assert_eq!(scheme_of(&one), Some(2));
        assert_eq!(scheme_of(&old), Some(1));
        assert_eq!(scheme_of(&2u32.to_variant()), None, "not an answer of the portal");
        assert_eq!(scheme_of(&glib::Variant::tuple_from_iter(["dark".to_variant()])), None);
    }

    #[test]
    fn the_custom_profile_and_the_folder_come_back_as_they_were_left() {
        let dir = cast_core::testing::path("settings-custom");
        let _ = std::fs::remove_dir_all(&dir);
        let path = dir.join("ajustes.json");
        let p = Prefs {
            custom: CustomProfile { fps: 50, kbps: 12_500, desktop_audio: false, mic: true },
            folder: Some(PathBuf::from("/srv/gravações")),
            ..Prefs::default()
        };
        save_to(&path, &p).unwrap();
        assert_eq!(load_from(&path), p);
        // a rate it does not offer, a bitrate out of range, a relative folder: the defaults, each on its own
        let odd = json!({"custom": {"fps": 1000, "kbps": 900_000, "desktop_audio": "no", "mic": false}, "folder": "Vídeos"});
        let read = Prefs::from_json(&odd);
        assert_eq!(read.custom, CustomProfile { mic: false, ..CustomProfile::default() });
        assert_eq!(read.folder, None);
        // what the Custom profile records with is what is kept
        keep_in(path.clone());
        let preset = Profile::Custom.preset();
        assert_eq!((preset.fps, preset.bitrate_kbps, preset.desktop_audio, preset.mic), (50, 12_500, false, true));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn the_file_round_trips_and_refuses_what_is_not_its_own() {
        let dir = cast_core::testing::path("settings-file");
        let _ = std::fs::remove_dir_all(&dir);
        let path = dir.join("kalango").join("cast").join("ajustes.json");
        let mut p = Prefs { theme: Theme::System, studio_mode: false, ..Prefs::default() };
        p.safe_scene.insert(crate::scenes::profile_key(Profile::Gamer).to_string(), "Intervalo".into());
        save_to(&path, &p).unwrap();
        assert_eq!(load_from(&path), p);
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(std::fs::metadata(&path).unwrap().permissions().mode() & 0o777, 0o600, "a private file");
        // values of the wrong kind or unknown are the defaults, each on its own
        let odd = json!({"theme": "neon", "studio_mode": "yes", "safe_scene": {"nope": "x", "gamer": 3, "work": "Tela"}});
        let read = Prefs::from_json(&odd);
        assert_eq!((read.theme, read.studio_mode), (Theme::Dark, true));
        assert_eq!(read.safe_scene.len(), 1, "only a known profile with a name: {:?}", read.safe_scene);
        assert_eq!(read.safe_scene_of(Profile::Work), Some("Tela"));
        // a file too big to be settings is not read
        std::fs::write(&path, vec![b' '; (MAX_FILE + 1) as usize]).unwrap();
        assert_eq!(load_from(&path), Prefs::default());
        // nor through a link put in the temporary file's place
        let _ = std::fs::remove_file(&path);
        std::os::unix::fs::symlink(dir.join("elsewhere"), path.with_extension("json.tmp")).unwrap();
        save_to(&path, &p).unwrap();
        assert!(!dir.join("elsewhere").exists(), "never written through a link");
        assert_eq!(load_from(&path), p);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// Waits (bounded) for `f`, turning the GTK main loop meanwhile.
    fn until(what: &str, f: impl Fn() -> bool) {
        let end = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while !f() {
            assert!(std::time::Instant::now() < end, "{what}");
            while glib::MainContext::default().iteration(false) {}
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
    }

    /// The widget named `name` under `w`.
    fn named(w: &gtk::Widget, name: &str) -> Option<gtk::Widget> {
        if w.widget_name() == name {
            return Some(w.clone());
        }
        let mut c = w.first_child();
        while let Some(x) = c {
            if let Some(f) = named(&x, name) {
                return Some(f);
            }
            c = x.next_sibling();
        }
        None
    }

    /// The page's choices are the person's: the theme's three buttons, the studio mode's switch and the safe scene
    /// (picked among the current profile's scenes) change what is used and are kept in the file; each "Open" goes to
    /// its page; the theme is put on the display at once.
    #[test]
    #[ignore = "needs a display: DISPLAY (the page is built)"]
    fn the_page_changes_and_keeps_the_choices() {
        crate::gtk_thread::on_gtk(|| {
            let path = cast_core::testing::path("settings-page").join("ajustes.json");
            keep_in(path.clone());
            assert_eq!(prefs(), Prefs::default(), "no file: dark, studio mode on");
            // the sheet as the window puts it, recorded
            let sheets: Rc<RefCell<Vec<bool>>> = Rc::default();
            let s2 = sheets.clone();
            install_theme(&gdk::Display::default().expect("a display"), move |light| {
                s2.borrow_mut().push(light);
                String::new()
            });
            assert_eq!(*sheets.borrow(), vec![false], "dark from the start");
            let mut scenes = crate::scenes::Scenes::default();
            {
                let c = scenes.collection(Profile::Work, || None);
                c.scenes = vec![crate::scenes::SceneDef::new("Tela", Vec::new()), crate::scenes::SceneDef::new("Intervalo", Vec::new())];
            }
            let profiles: Vec<(Profile, gtk::ToggleButton)> = Profile::ALL.iter().map(|p| (*p, gtk::ToggleButton::new())).collect();
            for (p, b) in &profiles {
                if *p == Profile::Work {
                    b.set_active(true);
                }
            }
            let went: Rc<RefCell<Vec<Section>>> = Rc::default();
            let w2 = went.clone();
            let window = gtk::ApplicationWindow::builder().build();
            let page = page(PageDeps {
                window: window.clone(),
                go: Rc::new(move |s| w2.borrow_mut().push(s)),
                scenes: Rc::new(RefCell::new(scenes)),
                profiles,
            });
            window.set_child(Some(&page));
            window.present();
            let root: gtk::Widget = page.clone().upcast();
            // the theme: light, then the system's (no portal on this bus: dark), then dark again
            named(&root, "theme-light").and_downcast::<gtk::Button>().unwrap().emit_clicked();
            assert_eq!(prefs().theme, Theme::Light);
            assert_eq!(sheets.borrow().last(), Some(&true), "the window turned light at once");
            until("the choice kept in the file", || load_from(&path).theme == Theme::Light);
            named(&root, "theme-system").and_downcast::<gtk::Button>().unwrap().emit_clicked();
            assert_eq!(prefs().theme, Theme::System);
            named(&root, "theme-dark").and_downcast::<gtk::Button>().unwrap().emit_clicked();
            assert_eq!(sheets.borrow().last(), Some(&false));
            // the studio mode
            let mode = named(&root, "settings-studio-mode").and_downcast::<gtk::Switch>().unwrap();
            assert!(mode.is_active());
            mode.set_active(false);
            assert!(!prefs().studio_mode);
            // and from elsewhere (the session bar's switch): the page follows
            change(|p| p.studio_mode = true);
            assert!(mode.is_active());
            // the safe scene: "None", then the profile's scenes
            let dd = named(&root, "settings-safe-scene").and_downcast::<gtk::DropDown>().unwrap();
            assert_eq!(dd.model().unwrap().n_items(), 3);
            assert_eq!(dd.selected(), 0);
            dd.set_selected(2);
            assert_eq!(prefs().safe_scene_of(Profile::Work), Some("Intervalo"));
            dd.set_selected(0);
            assert_eq!(prefs().safe_scene_of(Profile::Work), None);
            dd.set_selected(1);
            until("all of it kept", || {
                let kept = load_from(&path);
                kept.safe_scene_of(Profile::Work) == Some("Tela") && kept.studio_mode && kept.theme == Theme::Dark
            });
            // each "Open" goes where the setting is
            fn buttons(w: &gtk::Widget, out: &mut Vec<gtk::Button>) {
                if let Some(b) = w.downcast_ref::<gtk::Button>() {
                    if b.label().as_deref() == Some(tr("Open")) {
                        out.push(b.clone());
                    }
                }
                let mut c = w.first_child();
                while let Some(x) = c {
                    buttons(&x, out);
                    c = x.next_sibling();
                }
            }
            let mut opens = Vec::new();
            buttons(&root, &mut opens);
            for b in &opens {
                b.emit_clicked();
            }
            assert_eq!(
                *went.borrow(),
                vec![
                    Section::Studio,
                    Section::Audio,
                    Section::Control,
                    Section::Broadcast,
                    Section::Captions,
                    Section::Performance,
                    Section::Director
                ]
            );
            window.destroy();
            keep_in(cast_core::testing::path("settings-after"));
        });
    }
}
