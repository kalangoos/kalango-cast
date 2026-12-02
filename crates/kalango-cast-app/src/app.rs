//! The GTK4 window: builds the widgets, renders the [`Model`] into them, and runs the effects (socket calls on worker
//! threads whose answers come back to the main loop as [`Msg`]s).

use std::cell::{Cell, RefCell};
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use async_channel::Sender;
use cast_core::{tr, trf, Source};
use gtk::prelude::*;
use gtk::{gdk, glib};
use serde_json::json;

use crate::client::{self, CallError, EventLink};
use crate::daemon::{self, Service};
use crate::model::{format_timer, CaptureState, DaemonState, Effect, Model, Msg, Phase, Profile, SourceList, StartConfig};
use crate::motion::{self, Spring};
use crate::style;

/// The app's identity: the application id, the `.desktop` file's name and the icon's name.
pub const APP_ID: &str = "os.kalango.Cast";

pub(crate) static LOGO: &[u8] = include_bytes!("../../../assets/logo-kalango-cast.png");

/// Which source row is chosen (a monitor's connector or a window's id).
#[derive(Clone, Debug, PartialEq, Eq)]
enum SourceKey {
    Monitor(String),
    Window(u64),
}

impl SourceKey {
    fn source(&self) -> Source {
        match self {
            SourceKey::Monitor(c) => Source::Monitor { connector: c.clone() },
            SourceKey::Window(id) => Source::Window { id: *id },
        }
    }
}

/// The springs the window animates.
struct Anim {
    /// The recording dot's size (pops in with a little overshoot when a recording starts).
    dot: Spring,
    cpu: Spring,
    gpu: Spring,
    dialog_opacity: Spring,
}

pub(crate) struct Widgets {
    pub(crate) window: gtk::ApplicationWindow,
    pub(crate) dot: gtk::DrawingArea,
    pub(crate) state_label: gtk::Label,
    pub(crate) timer_label: gtk::Label,
    pub(crate) service_chip: gtk::Label,
    pub(crate) record_btn: gtk::Button,
    /// The Program: its empty state or the live picture.
    pub(crate) program_stack: gtk::Stack,
    pub(crate) program_picture: gtk::Picture,
    pub(crate) banner: gtk::Revealer,
    pub(crate) banner_box: gtk::Box,
    pub(crate) banner_label: gtk::Label,
    pub(crate) banner_dismiss: gtk::Button,
    pub(crate) banner_relink: gtk::Button,
    pub(crate) banner_icon: gtk::DrawingArea,
    pub(crate) banner_done_icon: gtk::DrawingArea,
    pub(crate) profile_btns: Vec<(Profile, gtk::ToggleButton)>,
    /// The collection's scenes (rebuilt from `scenes`), its "+", and the collection's and transition's choices.
    pub(crate) scene_list: gtk::Box,
    pub(crate) add_scene: gtk::Button,
    pub(crate) collection_dd: gtk::DropDown,
    pub(crate) transition_dd: gtk::DropDown,
    pub(crate) transition_btns: Vec<(crate::scenes::TransitionKind, gtk::Button)>,
    /// Under the transitions: how the switch moves ("800 ms · mola suave").
    pub(crate) transition_note: gtk::Label,
    pub(crate) swap_btn: gtk::Button,
    /// The Prévia's title ("Next scene" or the scene's name).
    pub(crate) preview_name: gtk::Label,
    /// The Prévia's drawing of the next scene (while recording scenes).
    pub(crate) next_scene: gtk::DrawingArea,
    /// Every profile's scenes (kept in a private file).
    pub(crate) scenes: Rc<RefCell<crate::scenes::Scenes>>,
    /// What reading the scenes' file lost and where the file as it was is kept (said once, when the window opens).
    pub(crate) scenes_note: Option<String>,
    /// Writes the scenes when they change (a moment after the last change, and when the window closes).
    pub(crate) scene_saver: Rc<crate::scenes::Saver>,
    pub(crate) scene_editor: Rc<crate::scene_editor::Editor>,
    pub(crate) sources_list: gtk::ListBox,
    /// The first use's list of what the compositor offers (filled with the Studio's, never selectable).
    pub(crate) first_sources: gtk::ListBox,
    pub(crate) sources_empty: gtk::Label,
    pub(crate) preview_title: gtk::Label,
    /// "Show the preview", and the Prévia's empty state or live picture.
    pub(crate) preview_btn: gtk::Button,
    pub(crate) preview_stack: gtk::Stack,
    pub(crate) preview_picture: gtk::Picture,
    /// Over the Prévia's picture when it shows the vertical format.
    pub(crate) preview_caption: gtk::Label,
    /// The formats a recording makes (the Prévia's menu): its button, what it says, a check per format.
    pub(crate) formats_btn: gtk::MenuButton,
    pub(crate) formats_label: gtk::Label,
    pub(crate) format_checks: Vec<gtk::CheckButton>,
    /// Output health: its numbers' grid, and a row per other format's file while recording.
    pub(crate) stats_grid: gtk::Grid,
    pub(crate) outputs_box: gtk::Box,
    pub(crate) preview_body: gtk::Label,
    pub(crate) stat_values: Vec<gtk::Label>,
    pub(crate) cpu_bar: gtk::LevelBar,
    pub(crate) gpu_bar: gtk::LevelBar,
    pub(crate) stats_hint: gtk::Label,
    /// Marks the moment (record.mark), on while recording.
    pub(crate) flag_btn: gtk::Button,
    /// What the obs-websocket server asks of the studio.
    pub(crate) obs_ask: async_channel::Receiver<crate::obsws::Ask>,
    pub(crate) live_ask: async_channel::Receiver<crate::broadcast::Ask>,
    /// Pauses and resumes the recording (record.pause / record.resume).
    pub(crate) pause_btn: gtk::Button,
    /// The Studio's markers panel: the list, its scroll and the hint shown when there are none.
    pub(crate) markers_list: gtk::Box,
    pub(crate) markers_scroll: gtk::ScrolledWindow,
    pub(crate) markers_hint: gtk::Label,
    pub(crate) folder_label: gtk::Label,
    pub(crate) folder_btn: gtk::Button,
    pub(crate) desktop_switch: gtk::Switch,
    pub(crate) mic_switch: gtk::Switch,
    /// "Capture the cursor" (the Add source dialog): sent as `record.start`'s `cursor`.
    pub(crate) cursor_check: gtk::CheckButton,
    /// Each sound also in a file of its own (bound to the Audio page's "Own ISO track").
    pub(crate) iso_check: gtk::CheckButton,
    /// The replay buffer's choice (bound to Performance › Energy and lightness).
    pub(crate) replay_check: gtk::CheckButton,
    /// Dims the window while a dialog is open.
    pub(crate) scrim: gtk::Box,
    /// The output folder, shared with the "After recording" page.
    pub(crate) out_folder: Rc<RefCell<PathBuf>>,
    pub(crate) file_label: gtk::Label,
}

struct UiState {
    selected: Option<SourceKey>,
    rendered_sources: Option<SourceList>,
    /// The rows' keys the recording had lost when the list was last drawn (a row says it is lost).
    rendered_lost: Vec<String>,
    last_config: Option<StartConfig>,
    dialog: Option<gtk::Window>,
    /// The request the open dialog shows, and whether as our own (a different one, or the same one known to be
    /// ours only now, means a new dialog: its words say who asks).
    dialog_request: Option<(String, bool)>,
    dialog_countdown: Option<gtk::Label>,
    dialog_buttons: Vec<gtk::Button>,
    /// A row selection made by the code (a list rebuild) must not count as the person's choice.
    rebuilding: bool,
    /// The transition choice's texts are being rewritten (its selection then is not the person's).
    filling_transitions: bool,
    /// While recording scenes: the scene on the air, the one picked to go next, a switch sent and not answered, and
    /// each scene's index in what the recording was started with (or why it was left out: its sources were not there).
    on_air: Option<usize>,
    next_scene: Option<usize>,
    pending_switch: Option<usize>,
    /// The preview was refused while a picture of its scene was being read: asked for again once it is ready.
    preview_after_picture: bool,
    scene_index: Vec<Result<usize, String>>,
}

struct App {
    model: RefCell<Model>,
    w: Widgets,
    st: RefCell<UiState>,
    anim: RefCell<Anim>,
    animating: Cell<bool>,
    tx: Sender<Msg>,
    link: EventLink,
    socket: PathBuf,
    service: Arc<Mutex<Option<Service>>>,
    secret: Arc<Mutex<Option<String>>>,
    sources_busy: Arc<AtomicBool>,
    status_busy: Arc<AtomicBool>,
    /// A `preview.status` is under way (the editor's background blur's time).
    blur_busy: Arc<AtomicBool>,
    /// The seconds counted (things asked every other second).
    tick: Cell<u64>,
    /// The preview asked for again once the scene's changes rest (see [`App::preview_follows_soon`]).
    preview_timer: RefCell<Option<glib::SourceId>>,
}

/// How long the scene's changes rest before the preview is asked for again.
const PREVIEW_AFTER: Duration = Duration::from_millis(250);

fn label(text: &str, classes: &[&str]) -> gtk::Label {
    gtk::Label::builder()
        .label(text)
        .halign(gtk::Align::Start)
        .hexpand(true)
        .xalign(0.0)
        .wrap(true)
        .max_width_chars(44)
        .css_classes(classes.to_vec())
        .build()
}

fn vbox(spacing: i32) -> gtk::Box {
    gtk::Box::builder().orientation(gtk::Orientation::Vertical).spacing(spacing).build()
}

fn hbox(spacing: i32) -> gtk::Box {
    gtk::Box::builder().orientation(gtk::Orientation::Horizontal).spacing(spacing).build()
}

/// The person's Videos folder (`~/Videos`; the folder the engine requires to be theirs).
pub fn default_folder() -> PathBuf {
    glib::user_special_dir(glib::UserDirectory::Videos).unwrap_or_else(|| glib::home_dir().join("Videos"))
}

/// Whether the folder exists and is the person's own (the engine refuses anything else), with the reason if not.
pub fn check_folder(dir: &std::path::Path) -> Result<(), String> {
    use std::os::unix::fs::MetadataExt;
    let meta = std::fs::metadata(dir)
        .map_err(|e| trf("The folder {dir} cannot be used: {why}", &[("dir", dir.display().to_string()), ("why", e.to_string())]))?;
    // SAFETY: getuid has no preconditions.
    let me = unsafe { libc::getuid() };
    if !meta.is_dir() || meta.uid() != me {
        return Err(trf("The folder {dir} is not yours: pick one of your own (for example Videos).", &[("dir", dir.display().to_string())]));
    }
    Ok(())
}

pub fn run() -> glib::ExitCode {
    let mut builder = gtk::Application::builder().application_id(APP_ID);
    // captures and tests run their own window next to the person's (one window per run)
    if std::env::var_os("KALANGO_CAST_NON_UNIQUE").is_some() {
        builder = builder.flags(gtk::gio::ApplicationFlags::NON_UNIQUE);
    }
    let app = builder.build();
    app.connect_activate(|app| {
        if let Some(win) = app.active_window() {
            win.present();
            return;
        }
        build(app);
    });
    app.run()
}

/// The texts and boxes on screen under `w`, with their place in `window` (for comparing the screens with the design).
fn dump_labels(w: &gtk::Widget, window: &gtk::ApplicationWindow, out: &mut String) {
    if !w.is_mapped() {
        return;
    }
    if let Some(b) = w.compute_bounds(window) {
        let line = match w.downcast_ref::<gtk::Label>() {
            Some(l) => serde_json::json!({"text": l.text().as_str(), "x": b.x(), "y": b.y(), "w": b.width(), "h": b.height(), "xalign": l.xalign()}),
            // the boxes too (no text): what each is and its CSS classes, to measure sizes and gaps
            None => serde_json::json!({
                "kind": w.type_().name(),
                "name": w.widget_name().as_str(),
                "classes": w.css_classes().iter().map(|c| c.as_str()).collect::<Vec<_>>(),
                "x": b.x(), "y": b.y(), "w": b.width(), "h": b.height(),
            }),
        };
        out.push_str(&line.to_string());
        out.push('\n');
    }
    let mut c = w.first_child();
    while let Some(x) = c {
        dump_labels(&x, window, out);
        c = x.next_sibling();
    }
}

fn build(application: &gtk::Application) {
    // decide the theme first (it reads the system's preference), then put GTK's own widgets in the same one: a dark
    // GTK theme under light tokens leaves the buttons' text white on white
    let light = crate::ui::style::wants_light();
    if let Some(settings) = gtk::Settings::default() {
        // GTK's own theme, never the desktop's (a theme like "Lunar" from the session would round, pad and size the
        // widgets the sheet does not set): the design is drawn on GTK's defaults
        settings.set_gtk_theme_name(Some("Default"));
        settings.set_gtk_application_prefer_dark_theme(!light);
    }
    let provider = gtk::CssProvider::new();
    // the sibling apps' sheet and the Studio's; of the first window's sheet only the consent dialog's rules stay
    let dialog_rules: String = style::CSS.lines().filter(|l| l.contains("cast-dialog")).collect::<Vec<_>>().join("\n");
    provider.load_from_string(&format!(
        "{}\n{}\n{}\n{}\n{}\n{}\n{}\n{}\n{}\n{}\n{}\n{}\n{}\n{}",
        crate::ui::style::css(light),
        crate::studio::CSS,
        crate::first_use::CSS,
        crate::after_recording::CSS,
        crate::recovery::CSS,
        crate::performance::CSS,
        crate::iso::CSS,
        crate::levels::CSS,
        crate::audio::CSS,
        crate::control::CSS,
        crate::planned::CSS,
        crate::scene_editor::CSS,
        crate::add_source::CSS,
        dialog_rules
    ));
    if let Some(display) = gdk::Display::default() {
        gtk::style_context_add_provider_for_display(&display, &provider, gtk::STYLE_PROVIDER_PRIORITY_USER + 1);
    }

    let (tx, rx) = async_channel::unbounded::<Msg>();
    let Some(socket) = client::default_socket() else {
        eprintln!("kalango-cast-app: XDG_RUNTIME_DIR is not set");
        application.quit();
        return;
    };
    let secret = Arc::new(Mutex::new(None));
    let link = client::spawn_events(socket.clone(), tx.clone(), secret.clone());
    let w = crate::studio::build_widgets(application);
    let app = Rc::new(App {
        model: RefCell::new(Model::default()),
        w,
        st: RefCell::new(UiState {
            selected: None,
            rendered_sources: None,
            rendered_lost: Vec::new(),
            last_config: None,
            dialog: None,
            dialog_request: None,
            dialog_countdown: None,
            dialog_buttons: Vec::new(),
            rebuilding: false,
            filling_transitions: false,
            on_air: None,
            next_scene: None,
            pending_switch: None,
            preview_after_picture: false,
            scene_index: Vec::new(),
        }),
        anim: RefCell::new(Anim {
            dot: Spring::new(0.0, motion::ELASTIC),
            cpu: Spring::new(0.0, motion::SMOOTH),
            gpu: Spring::new(0.0, motion::SMOOTH),
            dialog_opacity: Spring::new(0.0, motion::FAST),
        }),
        animating: Cell::new(false),
        tx,
        link,
        socket,
        service: Arc::new(Mutex::new(None)),
        secret,
        sources_busy: Arc::new(AtomicBool::new(false)),
        status_busy: Arc::new(AtomicBool::new(false)),
        blur_busy: Arc::new(AtomicBool::new(false)),
        tick: Cell::new(0),
        preview_timer: RefCell::new(None),
    });
    app.wire();
    app.wire_captions();
    if let Some(note) = app.w.scenes_note.clone() {
        eprintln!("kalango-cast-app: {note}");
        app.model.borrow_mut().notice = Some(note);
    }
    app.render();
    app.start_service();
    {
        let app = app.clone();
        glib::spawn_future_local(async move {
            while let Ok(msg) = rx.recv().await {
                app.dispatch(msg);
            }
        });
    }
    app.w.window.present();
    // a check of the screens against the design: where every text is, in window coordinates (one JSON line each)
    if let Some(path) = std::env::var_os("KALANGO_CAST_DUMP_LAYOUT") {
        let window = app.w.window.clone();
        let again = (window.clone(), path.clone());
        glib::timeout_add_seconds_local_once(4, move || {
            let mut out = String::new();
            dump_labels(window.upcast_ref(), &window, &mut out);
            let _ = std::fs::write(path, out);
        });
        // and again on SIGUSR1 (a check in another state: recording, a preview showing)
        glib::unix_signal_add_local(libc::SIGUSR1, move || {
            let mut out = String::new();
            dump_labels(again.0.upcast_ref(), &again.0, &mut out);
            let _ = std::fs::write(&again.1, out);
            glib::ControlFlow::Continue
        });
    }
}

impl App {
    /// The captions burned into the video: the pictures drawn again go to the engine (`scene.picture`, with the secret
    /// of the daemon this app spawned: it reads them again and shows them from its next frame); the editor says again
    /// why a captions layer shows nothing when the captions are turned on or off.
    fn wire_captions(self: &Rc<Self>) {
        let (socket, secret) = (self.socket.clone(), self.secret.clone());
        crate::caption_layer::set_notify(move |paths| {
            let Some(s) = secret.lock().ok().and_then(|s| s.clone()) else { return };
            let socket = socket.clone();
            let _ = std::thread::Builder::new().name("cast-captions".into()).spawn(move || {
                // (each call reads the files as they are then: two calls crossing show the newest either way)
                if let Err(e) = client::call(&socket, "scene.picture", json!({"secret": s, "paths": paths}), Duration::from_secs(3)) {
                    eprintln!("{}: {}", tr("Live captions"), e.message());
                }
            });
        });
        let editor = self.w.scene_editor.clone();
        crate::caption_layer::on_state(move || editor.refresh());
    }

    /// The background blur's time per mask in the scene editor's preview (it shows it on the filter's card), asked
    /// every other second while the editor shows the preview with a blur in it.
    fn poll_preview_blur(self: &Rc<Self>) {
        let showing = self.model.borrow().preview == crate::model::PreviewPhase::On;
        if !showing || !self.w.scene_editor.is_watching() || !self.w.scene_editor.blurs() || self.blur_busy.swap(true, Ordering::AcqRel) {
            return;
        }
        let Some(secret) = self.secret.lock().ok().and_then(|s| s.clone()) else {
            self.blur_busy.store(false, Ordering::Release);
            return;
        };
        let (socket, busy) = (self.socket.clone(), self.blur_busy.clone());
        let (tx, rx) = async_channel::bounded::<serde_json::Value>(1);
        let _ = std::thread::Builder::new().name("cast-preview-status".into()).spawn(move || {
            let v = client::call(&socket, "preview.status", json!({"secret": secret}), Duration::from_secs(3)).unwrap_or_default();
            let _ = tx.send_blocking(v);
        });
        let editor = self.w.scene_editor.clone();
        glib::spawn_future_local(async move {
            if let Ok(v) = rx.recv().await {
                editor.set_blur_times(&v["background_blur"]);
            }
            busy.store(false, Ordering::Release);
        });
    }

    fn wire(self: &Rc<Self>) {
        self.wire_live_picture();
        // a picture read in the background is ready: the preview it held back is asked for again
        let weak = Rc::downgrade(self);
        crate::layer_images::on_ready(move || {
            let Some(app) = weak.upgrade() else { return };
            if std::mem::take(&mut app.st.borrow_mut().preview_after_picture) && !crate::layer_images::preparing() {
                app.dispatch(Msg::PreviewClicked);
            }
        });
        let app = self.clone();
        self.w.record_btn.connect_clicked(move |_| app.on_record_clicked());
        let app = self.clone();
        self.w.banner_dismiss.connect_clicked(move |_| app.dispatch(Msg::DismissError));
        let app = self.clone();
        self.w.banner_relink.connect_clicked(move |_| {
            if let Err(e) = app.link.relink() {
                app.dispatch(Msg::Relinked(Err(e)));
            }
        });
        for (p, b) in &self.w.profile_btns {
            let (app, p) = (self.clone(), *p);
            b.connect_toggled(move |b| {
                if b.is_active() {
                    app.dispatch(Msg::SelectProfile(p));
                }
            });
        }
        let app = self.clone();
        self.w.sources_list.connect_row_selected(move |_, row| {
            if app.st.borrow().rebuilding {
                return;
            }
            if let Some(row) = row {
                let key = parse_key(row.widget_name().as_str());
                let changed = app.st.borrow().selected != key;
                // the source picked is the scene's bottom layer (a scene of one screen records it as before)
                if changed {
                    if let Some(k) = &key {
                        app.set_scene_base(k);
                    }
                }
                app.st.borrow_mut().selected = key;
                app.render_output();
                // the preview follows the source (a new source is approved again)
                if changed {
                    app.dispatch(Msg::PreviewSourceChanged);
                }
            }
        });
        let app = self.clone();
        self.w.preview_btn.connect_clicked(move |_| app.dispatch(Msg::PreviewClicked));
        self.wire_scenes();
        let app = self.clone();
        self.w.cursor_check.connect_toggled(move |_| app.dispatch(Msg::PreviewSourceChanged));
        // back on the Studio: a preview the daemon stopped while nobody looked is asked for again (one still showing
        // just answers yes)
        let app = self.clone();
        self.w.preview_stack.connect_map(move |_| app.dispatch(Msg::PreviewSourceChanged));
        let app = self.clone();
        self.w.folder_btn.connect_clicked(move |_| app.choose_folder());
        // the pause button: pauses, or resumes when paused (the next status says which); resuming goes on the
        // registered connection (the daemon takes it from there only)
        let app = self.clone();
        self.w.pause_btn.connect_clicked(move |b| {
            if b.has_css_class("paused") {
                if let Err(e) = app.link.resume() {
                    eprintln!("{e}");
                }
                return;
            }
            std::thread::spawn(|| {
                if let Some(socket) = client::default_socket() {
                    let _ = client::call(&socket, "record.pause", json!({}), Duration::from_secs(3));
                }
            });
        });
        // obs-websocket: what only the studio can do (start and stop through the Record flow, resume on the
        // registered connection, the scenes = the profiles)
        {
            let app = self.clone();
            let rx = self.w.obs_ask.clone();
            glib::spawn_future_local(async move {
                while let Ok(ask) = rx.recv().await {
                    use crate::obsws::code;
                    let (recording, paused) = {
                        let m = app.model.borrow();
                        (m.is_recording(), m.stats.paused)
                    };
                    // capturing (again) is the person's decision: a program on obs-websocket never takes it alone
                    if let Some(detail) = crate::obsws::asks_person(&ask.action, recording, paused) {
                        let starting = !recording;
                        let d = gtk::AlertDialog::builder()
                            .message(if starting { tr("Start recording?") } else { tr("Resume the recording?") })
                            .detail(detail)
                            .buttons(if starting { [tr("Don't record"), tr("Record")] } else { [tr("Keep paused"), tr("Resume")] })
                            .cancel_button(0)
                            .default_button(0)
                            .modal(true)
                            .build();
                        let yes = d.choose_future(Some(&app.w.window)).await == Ok(1);
                        // decided again now: the recording may have started, resumed or ended while the dialog was open
                        let decided = crate::obsws::decide(yes, starting, &app.model.borrow());
                        let answer = match decided {
                            Ok(crate::obsws::AfterYes::Start) => app.obs_answer(crate::obsws::Action::StartRecord),
                            Ok(crate::obsws::AfterYes::Resume) => {
                                app.link.resume().map(|_| serde_json::Value::Null).map_err(|e| (code::REQUEST_FAILED, e))
                            }
                            Ok(crate::obsws::AfterYes::Nothing) => Ok(serde_json::Value::Null),
                            Err(why) => Err((code::REQUEST_FAILED, why.to_string())),
                        };
                        let _ = ask.reply.send(answer);
                        continue;
                    }
                    let _ = ask.reply.send(app.obs_answer(ask.action));
                }
            });
        }
        // going live: on the registered connection (the engine takes it from the app the person uses only)
        {
            let (link, rx) = (self.link.clone(), self.w.live_ask.clone());
            glib::spawn_future_local(async move {
                while let Ok(ask) = rx.recv().await {
                    if let Err(e) = link.live_start(ask.destinations, ask.reply.clone()) {
                        let _ = ask.reply.try_send(Err(e));
                    }
                }
            });
        }
        // the flag marks this moment; the next status shows it
        self.w.flag_btn.connect_clicked(|_| {
            std::thread::spawn(|| {
                if let Some(socket) = client::default_socket() {
                    let _ = client::call(&socket, "record.mark", json!({}), Duration::from_secs(3));
                }
            });
        });
        // a hidden-from-the-list sound choice is the person's: the profile only sets the starting point
        // sizes: the surface tells us when its size changes (no frame clock needed); the Studio follows the design's
        // breakpoints
        self.w.window.connect_realize(move |w| {
            let Some(surface) = w.surface() else { return };
            surface.connect_layout(move |_, width, _| crate::ui::widgets::set_window_width(width));
        });
        // draw the dot from the spring
        let app = self.clone();
        self.w.dot.set_draw_func(move |_, cr, width, height| {
            let recording = app.model.borrow().is_recording();
            let k = app.anim.borrow().dot.value().clamp(0.0, 1.6);
            let (cx, cy) = (f64::from(width) / 2.0, f64::from(height) / 2.0);
            let radius = f64::from(width.min(height)) / 2.0 * 0.62;
            if recording {
                cr.set_source_rgb(0xE0 as f64 / 255.0, 0x6C as f64 / 255.0, 0x75 as f64 / 255.0);
                cr.arc(cx, cy, radius * k, 0.0, std::f64::consts::TAU);
                let _ = cr.fill();
            } else {
                cr.set_source_rgb(0x7A as f64 / 255.0, 0x7B as f64 / 255.0, 0x88 as f64 / 255.0);
                cr.set_line_width(1.5);
                cr.arc(cx, cy, radius, 0.0, std::f64::consts::TAU);
                let _ = cr.stroke();
            }
        });
        // the clock: the timer, the consent countdown, and the status poll while recording
        let app = self.clone();
        glib::timeout_add_local(Duration::from_millis(500), move || {
            app.on_second();
            glib::ControlFlow::Continue
        });
        let app = self.clone();
        glib::timeout_add_seconds_local(4, move || {
            app.refresh_sources_if_idle();
            glib::ControlFlow::Continue
        });
        // closing: finish a running recording first, stop a daemon we started
        let app = self.clone();
        self.w.window.connect_close_request(move |_| {
            app.shutdown();
            glib::Propagation::Proceed
        });
        // a signal (the script stopping us) does the same
        for sig in [libc::SIGTERM, libc::SIGINT] {
            let app = self.clone();
            glib::unix_signal_add_local(sig, move || {
                app.shutdown();
                app.w.window.close();
                glib::ControlFlow::Break
            });
        }
        // the profile's engine settings are the starting point of the two sound switches
        self.apply_profile_switches();
    }

    fn shutdown(&self) {
        // the scenes changed a moment ago are written before the window goes
        self.w.scene_saver.now();
        if self.model.borrow().is_recording() {
            // blocking on purpose: the file must be finished before the window is gone
            let _ = client::call(&self.socket, "record.stop", json!({}), Duration::from_secs(15));
        }
        if let Some(mut s) = self.service.lock().ok().and_then(|mut s| s.take()) {
            s.stop();
        }
    }

    fn apply_profile_switches(&self) {
        let preset = self.model.borrow().profile.preset();
        self.w.desktop_switch.set_active(preset.desktop_audio);
        self.w.mic_switch.set_active(preset.mic);
        self.w.replay_check.set_active(preset.replay);
    }

    /// Starts (or finds) the daemon without blocking the window.
    fn start_service(self: &Rc<Self>) {
        self.dispatch_quiet_connecting();
        let (tx, slot, socket, secret) = (self.tx.clone(), self.service.clone(), self.socket.clone(), self.secret.clone());
        let _ = std::thread::Builder::new().name("cast-service".into()).spawn(move || {
            match Service::ensure_running(&socket, daemon::find_binary().as_deref()) {
                Ok(svc) => {
                    eprintln!(
                        "kalango-cast-app: {}",
                        if svc.started_by_app() { "started kalango-castd (stopped when the app exits)" } else { "using the running kalango-castd" }
                    );
                    // the handler secret is kept in memory only, ready before the first registration attempt
                    if let Ok(mut s) = secret.lock() {
                        *s = svc.secret().map(str::to_string);
                    }
                    if let Ok(mut s) = slot.lock() {
                        *s = Some(svc);
                    }
                    let _ = tx.send_blocking(Msg::DaemonReady);
                }
                Err(e) => {
                    let _ = tx.send_blocking(Msg::DaemonUnavailable(e));
                }
            }
        });
    }

    fn dispatch_quiet_connecting(&self) {
        self.model.borrow_mut().daemon = DaemonState::Connecting;
    }

    fn dispatch(self: &Rc<Self>, msg: Msg) {
        if let Msg::SceneSwitched(r) = &msg {
            let mut st = self.st.borrow_mut();
            let pending = st.pending_switch.take();
            if r.is_ok() {
                st.on_air = pending;
                st.next_scene = None;
            }
        }
        // the scene editor says why its preview did not start (the Studio's banner is not on its page)
        match &msg {
            Msg::PreviewFailed { code, message, .. }
                if *code != crate::model::CONSENT_REQUIRED && self.model.borrow().preview == crate::model::PreviewPhase::Asking =>
            {
                self.w.scene_editor.set_problem(Some(message))
            }
            Msg::PreviewClicked | Msg::PreviewStarted { .. } => self.w.scene_editor.set_problem(None),
            _ => {}
        }
        // the background blur's time per mask, as the recording says it (the editor's filter card shows it)
        if let Msg::Status(v) = &msg {
            self.w.scene_editor.set_blur_times(&v["background_blur"]);
        }
        let daemon_ready = matches!(msg, Msg::DaemonReady);
        let profile_changed = matches!(msg, Msg::SelectProfile(_));
        let effects = self.model.borrow_mut().update(msg);
        // a recording starting or running keeps its captions' pictures up to date (a preview's otherwise)
        crate::caption_layer::set_recording(!self.model.borrow().can_configure());
        if daemon_ready {
            self.refresh_sources();
        }
        if profile_changed {
            self.apply_profile_switches();
        }
        self.render();
        for e in effects {
            self.run(e);
        }
    }

    fn run(self: &Rc<Self>, effect: Effect) {
        let (tx, socket) = (self.tx.clone(), self.socket.clone());
        match effect {
            Effect::StartRecording => {
                let Some(cfg) = self.st.borrow().last_config.clone() else { return };
                let _ = std::thread::Builder::new().name("cast-start".into()).spawn(move || {
                    let t0 = Instant::now();
                    let answer = client::call(&socket, "record.start", cfg.to_params(), Duration::from_secs(40));
                    // (measured, not guessed: how long the engine took to start, when asked for)
                    if std::env::var_os("KALANGO_CASTD_TIMING").is_some() {
                        eprintln!("kalango-cast-app: timing record.start answered: {} ms", t0.elapsed().as_millis());
                    }
                    let msg = match answer {
                        Ok(status) => Msg::Started { at: Instant::now(), status },
                        Err(CallError::Rpc { code, message, request_id }) => Msg::StartFailed { code, message, request_id },
                        Err(CallError::Transport(m)) => {
                            let _ = tx.send_blocking(Msg::DaemonUnavailable(m.clone()));
                            return;
                        }
                    };
                    let _ = tx.send_blocking(msg);
                });
            }
            Effect::StartPreview => {
                let Some(key) = self.st.borrow().selected.clone() else {
                    let _ = tx.send_blocking(Msg::PreviewFailed {
                        code: -32000,
                        message: tr("Choose a screen or a window to record first.").to_string(),
                        request_id: None,
                    });
                    return;
                };
                // a collection of scenes previews a scene (the editor's while it is on screen, else the one that goes on
                // the air); one screen whole previews it alone, as before scenes
                let cursor = self.w.cursor_check.is_active();
                let mut params = match self.preview_scene() {
                    Ok(Some((scene, formats))) => json!({"scene": scene, "cursor": cursor, "formats": formats}),
                    Ok(None) => json!({"source": serde_json::to_value(key.source()).unwrap_or(serde_json::Value::Null), "cursor": cursor}),
                    Err(message) => {
                        // a picture of the scene still being read (never on this thread): the preview comes once it is
                        self.st.borrow_mut().preview_after_picture = crate::layer_images::preparing();
                        let _ = tx.send_blocking(Msg::PreviewFailed { code: -32000, message, request_id: None });
                        return;
                    }
                };
                if let Some(secret) = self.secret.lock().ok().and_then(|s| s.clone()) {
                    params["secret"] = json!(secret);
                }
                let _ = std::thread::Builder::new().name("cast-preview".into()).spawn(move || {
                    let msg = match client::call(&socket, "preview.start", params, Duration::from_secs(20)) {
                        Ok(v) => Msg::PreviewStarted { recording: v["recording"].as_bool().unwrap_or(false) },
                        Err(CallError::Rpc { code, message, request_id }) => Msg::PreviewFailed { code, message, request_id },
                        Err(CallError::Transport(m)) => Msg::PreviewFailed { code: -32000, message: m, request_id: None },
                    };
                    let _ = tx.send_blocking(msg);
                });
            }
            Effect::Approve(token) => {
                if let Err(e) = self.link.approve(&token) {
                    let _ = tx.send_blocking(Msg::ApproveFailed(e));
                }
            }
            Effect::Deny(token) => {
                let _ = self.link.deny(&token);
            }
            Effect::StopRecording => {
                let _ = std::thread::Builder::new().name("cast-stop".into()).spawn(move || {
                    let msg = match client::call(&socket, "record.stop", json!({}), Duration::from_secs(30)) {
                        Ok(v) => crate::model::stopped(&v),
                        Err(e) => Msg::StopFailed(e.message()),
                    };
                    let _ = tx.send_blocking(msg);
                });
            }
        }
    }

    fn refresh_sources_if_idle(self: &Rc<Self>) {
        let (idle, ready) = {
            let m = self.model.borrow();
            (m.can_configure(), m.daemon == DaemonState::Ready)
        };
        if idle && ready {
            self.refresh_sources();
        }
    }

    fn refresh_sources(self: &Rc<Self>) {
        if self.sources_busy.swap(true, Ordering::AcqRel) {
            return;
        }
        let (tx, socket, busy) = (self.tx.clone(), self.socket.clone(), self.sources_busy.clone());
        // the daemon this app spawned hands window titles to whoever holds its secret (the app does)
        let params = match self.secret.lock().ok().and_then(|s| s.clone()) {
            Some(s) => json!({"secret": s}),
            None => json!({}),
        };
        let _ = std::thread::Builder::new().name("cast-sources".into()).spawn(move || {
            let msg = match client::call(&socket, "sources.list", params, Duration::from_secs(10)) {
                Ok(v) => Some(Msg::Sources(Ok(SourceList::from_json(&v)))),
                Err(CallError::Rpc { message, .. }) => Some(Msg::Sources(Err(message))),
                Err(CallError::Transport(m)) => {
                    let _ = tx.send_blocking(Msg::DaemonUnavailable(m));
                    None
                }
            };
            busy.store(false, Ordering::Release);
            if let Some(m) = msg {
                let _ = tx.send_blocking(m);
            }
        });
    }

    fn on_second(self: &Rc<Self>) {
        let now = Instant::now();
        let (recording, awaiting) = {
            let m = self.model.borrow();
            (m.is_recording(), m.phase == Phase::AwaitingConsent)
        };
        if awaiting {
            self.dispatch(Msg::Tick(now));
        }
        if recording {
            self.render_indicator();
            if !self.status_busy.swap(true, Ordering::AcqRel) {
                let (tx, socket, busy) = (self.tx.clone(), self.socket.clone(), self.status_busy.clone());
                let _ = std::thread::Builder::new().name("cast-status".into()).spawn(move || {
                    let msg = match client::call(&socket, "record.status", json!({}), Duration::from_secs(5)) {
                        Ok(v) => Msg::Status(v),
                        // the service answers but says the recording has a problem
                        Err(CallError::Rpc { message, .. }) => Msg::Status(json!({"recording": true, "error": message})),
                        Err(CallError::Transport(m)) => Msg::DaemonUnavailable(m),
                    };
                    busy.store(false, Ordering::Release);
                    let _ = tx.send_blocking(msg);
                });
            }
        }
        self.update_countdown(now);
        if !recording && self.tick.get() % 2 == 0 {
            self.poll_preview_blur();
        }
        self.tick.set(self.tick.get().wrapping_add(1));
    }

    /// An obs-websocket request the studio answers.
    fn obs_answer(self: &Rc<Self>, action: crate::obsws::Action) -> crate::obsws::Answer {
        use crate::obsws::{code, Action};
        let recording = self.model.borrow().is_recording();
        match action {
            Action::StartRecord | Action::ToggleRecord if !recording => {
                if !self.model.borrow().can_start() {
                    return Err((code::REQUEST_FAILED, tr("The studio cannot start now (no source, or the service is not ready).").into()));
                }
                // the same flow as the Record button: the approval is asked as always
                self.on_record_clicked();
                Ok(serde_json::Value::Null)
            }
            Action::StartRecord => Err((code::OUTPUT_RUNNING, tr("Already recording.").into())),
            Action::StopRecord | Action::ToggleRecord if recording => {
                self.on_record_clicked();
                Ok(serde_json::Value::Null)
            }
            Action::StopRecord => Err((code::OUTPUT_NOT_RUNNING, tr("Not recording.").into())),
            Action::ResumeRecord => Err((code::OUTPUT_NOT_PAUSED, tr("Not paused.").into())),
            Action::Scenes => {
                let current = self.model.borrow().profile;
                let scenes: Vec<serde_json::Value> = crate::model::Profile::ALL
                    .iter()
                    .enumerate()
                    .map(|(i, p)| json!({"sceneName": tr(p.title()), "sceneIndex": i, "sceneUuid": format!("kalango-{i}")}))
                    .collect();
                Ok(json!({"currentProgramSceneName": tr(current.title()), "currentPreviewSceneName": null, "scenes": scenes}))
            }
            Action::SetScene(name) if name.trim().is_empty() => Err((code::MISSING_FIELD, "sceneName".into())),
            Action::SetScene(name) => {
                let Some(p) = crate::model::Profile::ALL.into_iter().find(|p| tr(p.title()) == name || p.title() == name) else {
                    return Err((code::RESOURCE_NOT_FOUND, trf("No scene named {name}", &[("name", name)])));
                };
                if recording {
                    return Err((code::OUTPUT_RUNNING, tr("The scene (profile) is chosen before recording.").into()));
                }
                if let Some((_, b)) = self.w.profile_btns.iter().find(|(q, _)| *q == p) {
                    b.set_active(true);
                }
                Ok(serde_json::Value::Null)
            }
            other => Err((code::REQUEST_FAILED, format!("{other:?}"))),
        }
    }

    fn on_record_clicked(self: &Rc<Self>) {
        let phase = self.model.borrow().phase.clone();
        if phase == Phase::Recording {
            self.dispatch(Msg::StopClicked);
            return;
        }
        if !self.model.borrow().can_start() {
            return;
        }
        let t0 = Instant::now();
        let config = self.build_config();
        if std::env::var_os("KALANGO_CASTD_TIMING").is_some() {
            eprintln!("kalango-cast-app: timing Record clicked, the scene resolved: {} ms", t0.elapsed().as_millis());
        }
        match config {
            Ok(cfg) => {
                self.st.borrow_mut().last_config = Some(cfg);
                self.dispatch(Msg::StartClicked);
            }
            Err(why) => {
                // shown as the error banner, like any failed start
                let _ = self.model.borrow_mut().update(Msg::StartClicked);
                self.dispatch(Msg::StartFailed { code: -32000, message: why, request_id: None });
            }
        }
    }

    fn build_config(&self) -> Result<StartConfig, String> {
        let key = self.st.borrow().selected.clone().ok_or_else(|| tr("Choose a screen or a window to record first.").to_string())?;
        let folder = self.w.out_folder.borrow().clone();
        if !folder.exists() && folder == default_folder() {
            std::fs::create_dir_all(&folder)
                .map_err(|e| trf("The folder {dir} cannot be used: {why}", &[("dir", folder.display().to_string()), ("why", e.to_string())]))?;
        }
        check_folder(&folder)?;
        let stamp = glib::DateTime::now_local()
            .ok()
            .and_then(|d| d.format("%Y-%m-%d %H-%M-%S").ok())
            .map(|s| s.to_string())
            .unwrap_or_else(|| "recording".into());
        let path = folder.join(format!("Cast {stamp}.mp4"));
        let mut preset = self.model.borrow().profile.preset();
        preset.desktop_audio = self.w.desktop_switch.is_active();
        preset.mic = self.w.mic_switch.is_active();
        preset.cursor = self.w.cursor_check.is_active();
        preset.iso_audio = self.w.iso_check.is_active();
        preset.replay = self.w.replay_check.is_active();
        // a scene (more than one screen whole): the scene on the air and the ones it may switch to
        let (scene, index) = {
            let sources = self.model.borrow().sources.clone();
            match self.with_collection(|c| crate::scenes::start_params(c, &sources))? {
                Some((v, index)) => (Some(v), index),
                None => (None, Vec::new()),
            }
        };
        {
            let mut st = self.st.borrow_mut();
            st.on_air = scene.is_some().then(|| self.current_scene());
            st.next_scene = None;
            st.pending_switch = None;
            st.scene_index = index;
        }
        // the scenes left out are said with the recording's start (the Studio's column said it before)
        let left_out: Vec<String> = self.st.borrow().scene_index.iter().filter_map(|r| r.as_ref().err().cloned()).collect();
        self.model.borrow_mut().start_note = (!left_out.is_empty()).then(|| {
            let mut t = tr("Left out of this recording (a source was not there when it started)").to_string();
            t.push_str(": ");
            t.push_str(&left_out.join(" · "));
            t
        });
        Ok(StartConfig { source: key.source(), path: path.display().to_string(), preset, scene })
    }

    // ---- scenes -------------------------------------------------------------------------------------------------

    /// The scene on the air (when recording starts) of the profile's collection.
    fn current_scene(&self) -> usize {
        let profile = self.model.borrow().profile;
        self.w.scenes.borrow().collections.get(crate::scenes::profile_key(profile)).map_or(0, |c| c.selected)
    }

    /// The profile's collection, made the first time with the source picked filling its one scene.
    fn with_collection<T>(&self, f: impl FnOnce(&mut crate::scenes::Collection) -> T) -> T {
        let profile = self.model.borrow().profile;
        let sources = self.model.borrow().sources.clone();
        let key = self.st.borrow().selected.clone();
        let (out, filled) = {
            let mut scenes = self.w.scenes.borrow_mut();
            let before = scenes.collections.get(crate::scenes::profile_key(profile)).cloned();
            let c = scenes.collection(profile, || key.as_ref().map(|k| key_scene_source(k, &sources)));
            // the first collection was made before the sources came: its one scene, still empty, takes the source picked
            let mut filled = false;
            if c.scenes.len() == 1 && c.scenes[0].layers.is_empty() {
                if let Some(k) = &key {
                    c.scenes[0].layers.push(crate::scenes::full(key_scene_source(k, &sources)));
                    filled = true;
                }
            }
            let out = f(c);
            // written only when it changed (most calls only read it: the Studio's column every second while recording)
            if before.as_ref() != Some(&*c) {
                self.w.scene_saver.soon();
            }
            (out, filled)
        };
        // the editor shows what changed under it
        if filled {
            self.w.scene_editor.refresh();
        }
        out
    }

    /// The source picked in the Studio becomes the bottom layer of the scene on the air (not while recording).
    fn set_scene_base(self: &Rc<Self>, key: &SourceKey) {
        if !self.model.borrow().can_configure() {
            return;
        }
        let sources = self.model.borrow().sources.clone();
        let src = key_scene_source(key, &sources);
        self.with_collection(|c| {
            let i = c.selected.min(c.scenes.len().saturating_sub(1));
            if let Some(scene) = c.scenes.get_mut(i) {
                scene.set_base(src);
            }
        });
        self.render_scenes();
    }

    fn wire_scenes(self: &Rc<Self>) {
        let app = self.clone();
        self.w.add_scene.connect_clicked(move |_| {
            // a copy of the scene on the air, as a start (the editor changes it)
            let n = app.with_collection(|c| {
                let base = c.current().cloned().unwrap_or_default();
                let name = c.new_name();
                if c.scenes.len() >= crate::scenes::MAX_SCENES {
                    return None;
                }
                c.scenes.push(crate::scenes::SceneDef { name, ..base });
                Some(c.scenes.len() - 1)
            });
            match n {
                Some(n) => {
                    if app.model.borrow().can_configure() {
                        app.with_collection(|c| c.selected = n);
                    }
                    app.render_scenes();
                    app.w.scene_editor.show_scene(n);
                    app.open_scene_editor();
                }
                None => {
                    app.model.borrow_mut().notice = Some(trf("At most {n} scenes in a collection", &[("n", crate::scenes::MAX_SCENES.to_string())]));
                    app.render();
                }
            }
        });
        let app = self.clone();
        self.w.collection_dd.connect_selected_notify(move |dd| {
            let Some(p) = Profile::ALL.get(dd.selected() as usize).copied() else { return };
            if let Some((_, b)) = app.w.profile_btns.iter().find(|(q, _)| *q == p) {
                if !b.is_active() && app.model.borrow().can_configure() {
                    b.set_active(true);
                }
            }
            app.render_scenes();
        });
        let app = self.clone();
        self.w.transition_dd.connect_selected_notify(move |dd| {
            if app.st.borrow().filling_transitions {
                return;
            }
            let Some(k) = crate::scenes::TransitionKind::ALL.get(dd.selected() as usize).copied() else { return };
            app.with_collection(|c| c.transition = k);
            app.render_scenes();
        });
        for (k, b) in &self.w.transition_btns {
            let (app, k) = (self.clone(), *k);
            b.connect_clicked(move |_| {
                app.with_collection(|c| c.transition = k);
                app.render_scenes();
            });
        }
        // the formats a recording makes (the Prévia's menu): kept with the collection, shown by the editor and the Prévia
        for (check, f) in self.w.format_checks.iter().zip(cast_core::Format::ALL) {
            let app = self.clone();
            check.connect_toggled(move |c| {
                let on = c.is_active();
                if !app.model.borrow().can_configure() || app.with_collection(|col| col.records(f) == on) {
                    return;
                }
                app.with_collection(|col| col.set_records(f, on));
                app.render_scenes();
                app.w.scene_editor.refresh();
                app.preview_follows_soon();
            });
        }
        let app = self.clone();
        self.w.swap_btn.connect_clicked(move |_| app.switch_to_next());
        // what the editor changes shows in the Studio's column at once
        let app = Rc::downgrade(self);
        self.w.scene_editor.on_change(move || {
            if let Some(app) = app.upgrade() {
                app.render_scenes();
                // a preview running shows the change (the engine swaps it in place when it captures nothing new), once
                // the changes rest a moment: a slider dragged asks for it once, not at every step
                app.preview_follows_soon();
            }
        });
        let app = Rc::downgrade(self);
        self.w.scene_editor.on_preview(move || {
            if let Some(app) = app.upgrade() {
                app.dispatch(Msg::PreviewClicked);
            }
        });
    }

    /// The preview is asked for again [`PREVIEW_AFTER`] after the last of a run of scene changes.
    fn preview_follows_soon(self: &Rc<Self>) {
        if let Some(t) = self.preview_timer.borrow_mut().take() {
            t.remove();
        }
        let app = Rc::downgrade(self);
        let id = glib::timeout_add_local_once(PREVIEW_AFTER, move || {
            if let Some(app) = app.upgrade() {
                app.preview_timer.borrow_mut().take();
                app.dispatch(Msg::PreviewSourceChanged);
            }
        });
        *self.preview_timer.borrow_mut() = Some(id);
    }

    /// The scene a preview shows now and its formats (None: the collection is one screen whole in 16:9, previewed as a
    /// source). The editor's preview shows every format (its panels show them live); the Studio's, the ones recorded.
    fn preview_scene(self: &Rc<Self>) -> Result<Option<(serde_json::Value, Vec<&'static str>)>, String> {
        let sources = self.model.borrow().sources.clone();
        let editor = self.w.scene_editor.is_watching().then(|| self.w.scene_editor.scene_index());
        self.with_collection(|c| {
            if c.is_single_source() && editor.is_none() {
                return Ok(None);
            }
            let scene = editor.and_then(|i| c.scenes.get(i)).or(c.current()).ok_or_else(|| tr("There is no scene to record").to_string())?;
            let formats = if editor.is_some() { cast_core::Format::ALL.to_vec() } else { c.formats_made() };
            let names = formats.iter().map(|f| f.name()).collect();
            crate::scenes::resolve(scene, &sources, &formats, crate::scenes::Purpose::Preview).map(|v| Some((v, names)))
        })
    }

    /// Opens the scene editor (the rail's page).
    fn open_scene_editor(&self) {
        if let Some(stack) = self.w.window.child().and_then(|c| find_stack(&c)) {
            stack.set_visible_child_name(crate::studio::Section::SceneEditor.key());
        }
    }

    /// The scenes column, the collection's and transition's choices, the switch and the Prévia's title.
    fn render_scenes(self: &Rc<Self>) {
        let profile = self.model.borrow().profile;
        let recording = self.model.borrow().is_recording();
        let scenes_on = recording && !self.st.borrow().scene_index.is_empty();
        let sources = self.model.borrow().sources.clone();
        let (names, layers_of, selected, transition, ms, left_out_now) = self.with_collection(|c| {
            (
                c.scenes.iter().map(|s| s.name.clone()).collect::<Vec<_>>(),
                c.scenes.iter().map(|s| s.drawn_layers()).collect::<Vec<_>>(),
                c.selected.min(c.scenes.len().saturating_sub(1)),
                c.transition,
                c.transition_ms,
                // before recording: the scenes a recording started now would leave out, and why
                c.scenes.iter().map(|s| crate::scenes::left_out_now(s, &sources)).collect::<Vec<_>>(),
            )
        });
        // why a scene is not in what is recorded: while recording scenes, why it was left out at the start; before,
        // why it would be (a plain screen recording has no scenes to switch to)
        let left_out: Vec<Option<String>> = if scenes_on {
            let st = self.st.borrow();
            (0..names.len()).map(|i| st.scene_index.get(i).and_then(|r| r.as_ref().err().cloned())).collect()
        } else if recording || self.with_collection(|c| c.is_single_source()) {
            vec![None; names.len()]
        } else {
            left_out_now
        };
        let (on_air, next) = {
            let st = self.st.borrow();
            (st.on_air, st.next_scene)
        };
        // the rows
        while let Some(c) = self.w.scene_list.first_child() {
            self.w.scene_list.remove(&c);
        }
        let mut first: Option<gtk::ToggleButton> = None;
        for (i, name) in names.iter().enumerate() {
            let row = hbox(10);
            let thumb = gtk::DrawingArea::builder().content_width(64).content_height(36).valign(gtk::Align::Center).build();
            thumb.add_css_class("scene-thumb");
            let layers = layers_of.get(i).cloned().unwrap_or_default();
            thumb.set_draw_func(move |_, cr, w, h| crate::scene_editor::draw_layers(cr, f64::from(w), f64::from(h), &layers, None, None));
            row.append(&thumb);
            let texts = vbox(2);
            texts.set_valign(gtk::Align::Center);
            let t = label(name, &["t12", "medium"]);
            t.set_ellipsize(gtk::pango::EllipsizeMode::End);
            t.set_max_width_chars(1);
            t.set_hexpand(true);
            texts.append(&t);
            let why_out = left_out.get(i).cloned().flatten();
            let sub = if scenes_on && on_air == Some(i) {
                label(tr("On air"), &["scene-air"])
            } else if let Some(why) = &why_out {
                let l = label(if scenes_on { tr("Not in this recording") } else { tr("Left out if recorded now") }, &["t11", "scene-out"]);
                l.set_ellipsize(gtk::pango::EllipsizeMode::End);
                l.set_max_width_chars(1);
                l.set_tooltip_text(Some(why));
                l
            } else if i < 9 {
                label(&trf("Shortcut Alt+{n}", &[("n", (i + 1).to_string())]), &["t11", "muted"])
            } else {
                label("", &["t11", "muted"])
            };
            texts.append(&sub);
            row.append(&texts);
            let b = gtk::ToggleButton::builder().child(&row).css_classes(["scene"]).build();
            b.set_tooltip_text(why_out.as_deref());
            if let Some(f) = &first {
                b.set_group(Some(f));
            } else {
                first = Some(b.clone());
            }
            // the scene on the air before recording; the one picked to go next while recording scenes
            let on = if scenes_on { next.or(on_air) == Some(i) } else { selected == i };
            b.set_active(on);
            let app = self.clone();
            b.connect_clicked(move |b| {
                if b.is_active() {
                    app.on_scene_clicked(i);
                }
            });
            self.w.scene_list.append(&b);
        }
        // the choices shown as they are
        let pi = Profile::ALL.iter().position(|p| *p == profile).unwrap_or(0) as u32;
        if self.w.collection_dd.selected() != pi {
            self.w.collection_dd.set_selected(pi);
        }
        self.w.collection_dd.set_sensitive(self.model.borrow().can_configure());
        // the transitions as they are: their real length (rewritten only when it changed)
        let ti = crate::scenes::TransitionKind::ALL.iter().position(|t| *t == transition).unwrap_or(0) as u32;
        if let Some(list) = self.w.transition_dd.model().and_then(|m| m.downcast::<gtk::StringList>().ok()) {
            let texts: Vec<String> = crate::scenes::TransitionKind::ALL.iter().map(|t| t.label(ms)).collect();
            let shown: Vec<String> = (0..list.n_items()).filter_map(|i| list.string(i)).map(|s| s.to_string()).collect();
            if shown != texts {
                self.st.borrow_mut().filling_transitions = true;
                let texts: Vec<&str> = texts.iter().map(String::as_str).collect();
                list.splice(0, list.n_items(), &texts);
                self.w.transition_dd.set_selected(ti);
                self.st.borrow_mut().filling_transitions = false;
            }
        }
        if self.w.transition_dd.selected() != ti {
            self.w.transition_dd.set_selected(ti);
        }
        self.w.transition_note.set_label(&transition.motion(ms));
        for (k, b) in &self.w.transition_btns {
            if *k == transition {
                b.add_css_class("on");
            } else {
                b.remove_css_class("on");
            }
        }
        // the editor edits this profile's scenes, with the sources on offer, while nothing records
        {
            let sources = self.model.borrow().sources.clone();
            let editable = self.model.borrow().can_configure();
            self.w.scene_editor.set_context(profile, &sources, editable);
        }
        // a scene left out at the start cannot go on the air: the switch stays off and says why
        let next_out = next.filter(|_| scenes_on).and_then(|n| left_out.get(n).cloned().flatten());
        let can_switch = scenes_on && next.is_some() && next != on_air && self.st.borrow().pending_switch.is_none() && next_out.is_none();
        self.w.swap_btn.set_sensitive(can_switch);
        self.w.swap_btn.set_tooltip_text(Some(match &next_out {
            Some(why) => why.as_str(),
            None => tr("While recording, puts the scene picked on the left on the air"),
        }));
        if can_switch {
            self.w.swap_btn.add_css_class("swap");
        } else {
            self.w.swap_btn.remove_css_class("swap");
        }
        // the formats: the menu's checks and what its button says; the Prévia shows the vertical one when it is made
        let formats = self.with_collection(|c| cast_core::Format::ALL.map(|f| c.records(f)));
        for (check, on) in self.w.format_checks.iter().zip(formats) {
            if check.is_active() != on {
                check.set_active(on);
            }
        }
        let names_on: Vec<&str> = cast_core::Format::ALL.iter().zip(formats).filter(|(_, on)| *on).map(|(f, _)| f.name()).collect();
        self.w.formats_label.set_label(&names_on.join(" + "));
        self.w.formats_btn.set_sensitive(self.model.borrow().can_configure());
        let vertical = formats[cast_core::Format::Vertical.index()];
        let preview_title = match next.and_then(|n| names.get(n)) {
            Some(n) if scenes_on && next_out.is_some() => trf("Next scene · {name} · not in this recording", &[("name", n.clone())]),
            Some(n) if scenes_on => trf("Next scene · {name}", &[("name", n.clone())]),
            _ if vertical => tr("Vertical 9:16 · Shorts in parallel").to_string(),
            _ => tr("Next scene").to_string(),
        };
        self.w.preview_name.set_label(&preview_title);
        self.w.preview_caption.set_visible(vertical);
        // the Prévia: the next scene's layout while one is picked to go next, else the live picture (or its empty state)
        let next_layers = next.filter(|n| scenes_on && Some(*n) != on_air).and_then(|n| layers_of.get(n).cloned());
        let showing_next = self.w.preview_stack.visible_child_name().as_deref() == Some("next");
        match next_layers {
            Some(layers) => {
                self.w.next_scene.set_draw_func(move |area, cr, w, h| {
                    // the canvas, 16:9, centred in the Prévia
                    let (w, h) = (f64::from(w), f64::from(h));
                    let (cw, ch) = if w / h > 16.0 / 9.0 { (h * 16.0 / 9.0, h) } else { (w, w * 9.0 / 16.0) };
                    cr.translate(((w - cw) / 2.0).round(), ((h - ch) / 2.0).round());
                    crate::scene_editor::draw_layers(cr, cw, ch, &layers, None, Some(&area.color()));
                });
                self.w.next_scene.queue_draw();
                self.w.preview_stack.set_visible_child_name("next");
            }
            None if showing_next => {
                let live = self.w.program_stack.visible_child_name().as_deref() == Some("live");
                self.w.preview_stack.set_visible_child_name(if live { "live" } else { "empty" });
            }
            None => {}
        }
        // what the output says it records follows the scene on the air
        self.render_output();
    }

    fn on_scene_clicked(self: &Rc<Self>, i: usize) {
        let scenes_on = self.model.borrow().is_recording() && !self.st.borrow().scene_index.is_empty();
        if scenes_on {
            // while recording: the scene that goes on the air at the next switch
            self.st.borrow_mut().next_scene = Some(i);
        } else if self.model.borrow().can_configure() {
            let changed = self.with_collection(|c| std::mem::replace(&mut c.selected, i) != i);
            // its bottom screen or window is the source the Studio shows as picked (a picture or a camera under it is
            // not one: the pick stays)
            let base =
                self.with_collection(|c| c.scenes.get(i).and_then(|s| s.layers.iter().find(|l| l.source.is_screen())).map(|l| l.source.clone()));
            if let Some(src) = base {
                let sources = self.model.borrow().sources.clone();
                let key = crate::scenes::resolve_source(&src, &sources).and_then(|v| match v["kind"].as_str() {
                    Some("window") => v["id"].as_u64().map(SourceKey::Window),
                    Some("monitor") => v["connector"].as_str().map(|c| SourceKey::Monitor(c.to_string())),
                    _ => None,
                });
                if key.is_some() {
                    self.st.borrow_mut().selected = key;
                    self.st.borrow_mut().rendered_sources = None;
                    self.render_sources();
                }
            }
            self.render_scenes();
            // a preview showing follows the scene picked (the engine swaps it in place when it captures the same
            // sources; new ones are approved again)
            if changed {
                self.dispatch(Msg::PreviewSourceChanged);
            }
            return;
        }
        self.render_scenes();
    }

    /// Puts the scene picked on the air, with the collection's transition (on the connection the daemon takes such
    /// decisions from).
    fn switch_to_next(self: &Rc<Self>) {
        let (next, index) = {
            let st = self.st.borrow();
            (st.next_scene, st.next_scene.and_then(|n| st.scene_index.get(n).and_then(|r| r.as_ref().ok().copied())))
        };
        let Some(n) = next else { return };
        let Some(idx) = index else {
            self.model.borrow_mut().notice =
                Some(tr("This scene's sources were not there when the recording started: it cannot go on the air.").to_string());
            self.render();
            return;
        };
        let (kind, ms) = self.with_collection(|c| (c.transition, c.transition_ms));
        match self.link.switch_scene(idx, kind.to_json(ms)) {
            Ok(()) => self.st.borrow_mut().pending_switch = Some(n),
            Err(e) => self.model.borrow_mut().notice = Some(e),
        }
        self.render_scenes();
    }

    fn choose_folder(self: &Rc<Self>) {
        let dialog = gtk::FileDialog::builder().title(tr("Choose where recordings are saved")).modal(true).build();
        dialog.set_initial_folder(Some(&gtk::gio::File::for_path(&*self.w.out_folder.borrow())));
        let app = self.clone();
        dialog.select_folder(Some(&self.w.window), gtk::gio::Cancellable::NONE, move |res| {
            if let Ok(file) = res {
                if let Some(path) = file.path() {
                    *app.w.out_folder.borrow_mut() = path;
                    app.render_output();
                }
            }
        });
    }

    // ---- rendering --------------------------------------------------------------------------------------------

    fn render(self: &Rc<Self>) {
        self.render_scenes();
        self.render_indicator();
        self.render_banner();
        self.render_sources();
        self.render_preview_and_stats();
        self.render_output();
        self.render_dialog();
        self.render_locks();
        self.kick();
    }

    fn render_indicator(&self) {
        let m = self.model.borrow();
        let now = Instant::now();
        let w = &self.w;
        let (state, recording) = match &m.phase {
            Phase::Recording if m.stats.paused => (tr("PAUSED"), true),
            Phase::Recording => (tr("REC"), true),
            Phase::Starting => (tr("Starting…"), false),
            Phase::AwaitingConsent => (tr("Waiting for your permission"), false),
            Phase::Stopping => (tr("Finishing the file…"), true),
            Phase::Error(_) => (tr("Stopped with an error"), false),
            Phase::Idle => (tr("Ready"), false),
        };
        w.state_label.set_label(state);
        w.timer_label.set_visible(recording);
        w.timer_label.set_label(&format_timer(m.elapsed_seconds(now)));
        if recording {
            w.timer_label.add_css_class("recording");
        } else {
            w.timer_label.remove_css_class("recording");
        }
        let (chip, class) = match &m.daemon {
            DaemonState::Connecting => (tr("Service starting…").to_string(), ""),
            DaemonState::Ready => (tr("Service ready").to_string(), "ok"),
            DaemonState::Unavailable(_) => (tr("Service unavailable").to_string(), "bad"),
        };
        w.service_chip.set_label(&chip);
        for c in ["ok", "bad"] {
            w.service_chip.remove_css_class(c);
        }
        if !class.is_empty() {
            w.service_chip.add_css_class(class);
        }
        if let DaemonState::Unavailable(why) = &m.daemon {
            w.service_chip.set_tooltip_text(Some(why));
        } else {
            w.service_chip.set_tooltip_text(None);
        }
        // the record button
        let (text, enabled, stop) = match &m.phase {
            Phase::Recording => (tr("Stop"), true, true),
            Phase::Stopping => (tr("Stopping…"), false, true),
            Phase::Starting | Phase::AwaitingConsent => (tr("Record"), false, false),
            _ => (tr("Record"), m.can_start(), false),
        };
        w.record_btn.set_label(text);
        w.record_btn.set_sensitive(enabled);
        // a disabled button says why (the preview's headline is the reason: no service, no capture...)
        let reason = m.preview().title;
        w.record_btn.set_tooltip_text(if enabled || !matches!(m.phase, Phase::Idle | Phase::Error(_)) { None } else { Some(&reason) });
        if stop {
            w.record_btn.add_css_class("stop");
        } else {
            w.record_btn.remove_css_class("stop");
        }
        drop(m);
        // the dot pops in when a recording starts, and shrinks away when it ends
        let mut a = self.anim.borrow_mut();
        if recording && a.dot.target() < 0.5 {
            a.dot.snap(0.2);
            a.dot.set_target(1.0);
        } else if !recording && a.dot.target() > 0.5 {
            a.dot.snap(0.0);
        }
        drop(a);
        w.dot.queue_draw();
    }

    fn render_banner(&self) {
        let m = self.model.borrow();
        let w = &self.w;
        // an error first; then a source the recording lost (until it is captured again); then the last action's result
        let (text, error) = match (&m.phase, m.lost_text(), &m.notice) {
            (Phase::Error(why), _, _) => (Some(why.clone()), true),
            (_, Some(lost), _) => (Some(lost), false),
            (_, _, Some(n)) => (Some(n.clone()), false),
            _ => (None, false),
        };
        if let Some(t) = &text {
            w.banner_label.set_label(t);
        }
        if error {
            w.banner_box.add_css_class("error");
        } else {
            w.banner_box.remove_css_class("error");
        }
        // something that went well (saved, a source back) is a check, never the warning sign
        let done = !error && m.lost_text().is_none() && m.notice_is_done();
        if done {
            w.banner_box.add_css_class("done");
        } else {
            w.banner_box.remove_css_class("done");
        }
        w.banner_icon.set_visible(!done);
        w.banner_done_icon.set_visible(done);
        w.banner_dismiss.set_visible(error);
        w.banner_relink.set_visible(!error && m.lost_text().is_some() && m.can_relink());
        w.banner.set_reveal_child(text.is_some());
        // a banner takes its height from the first row (the markers and the Program, never the second row): the
        // markers' hint keeps to one line meanwhile (its whole text in its tooltip)
        let tight = text.is_some();
        w.markers_hint.set_wrap(!tight);
        w.markers_hint.set_ellipsize(if tight { gtk::pango::EllipsizeMode::End } else { gtk::pango::EllipsizeMode::None });
    }

    fn render_sources(self: &Rc<Self>) {
        let m = self.model.borrow();
        let w = &self.w;
        // the rows of the sources the recording lost (an area's loss is its monitor's): said lost, never as offered,
        // as the banner says
        let lost: Vec<String> = if m.is_recording() { m.lost.iter().filter_map(|(v, _)| source_row_key(v)).collect() } else { Vec::new() };
        let changed = self.st.borrow().rendered_sources.as_ref() != Some(&m.sources) || self.st.borrow().rendered_lost != lost;
        if changed {
            self.st.borrow_mut().rebuilding = true;
            while let Some(row) = w.first_sources.row_at_index(0) {
                w.first_sources.remove(&row);
            }
            while let Some(row) = w.sources_list.row_at_index(0) {
                w.sources_list.remove(&row);
            }
            let mut keys = Vec::new();
            for mon in &m.sources.monitors {
                let title = if mon.name.is_empty() { mon.connector.clone() } else { format!("{} · {}", mon.connector, mon.name) };
                let sub = trf(
                    "Whole screen · {w}×{h} · {hz} Hz",
                    &[("w", mon.width.to_string()), ("h", mon.height.to_string()), ("hz", format!("{:.0}", mon.refresh_hz))],
                );
                let key = format!("m:{}", mon.connector);
                let gone = lost.contains(&key);
                add_source_row(&w.sources_list, &key, &title, &sub, gone);
                add_source_row(&w.first_sources, &key, &title, &sub, gone);
                keys.push(SourceKey::Monitor(mon.connector.clone()));
            }
            for win in &m.sources.windows {
                let (title, sub) = crate::model::window_row(win);
                let key = format!("w:{}", win.id);
                let gone = lost.contains(&key);
                add_source_row(&w.sources_list, &key, &title, &sub, gone);
                add_source_row(&w.first_sources, &key, &title, &sub, gone);
                keys.push(SourceKey::Window(win.id));
            }
            let keep = self.st.borrow().selected.clone().filter(|k| keys.contains(k));
            let pick = keep.or_else(|| keys.first().cloned());
            self.st.borrow_mut().selected = pick.clone();
            if let Some(k) = pick {
                if let Some(i) = keys.iter().position(|x| *x == k) {
                    if let Some(row) = w.sources_list.row_at_index(i as i32) {
                        w.sources_list.select_row(Some(&row));
                    }
                }
            }
            let mut st = self.st.borrow_mut();
            st.rebuilding = false;
            st.rendered_sources = Some(m.sources.clone());
            st.rendered_lost = lost;
        }
        let empty = match (&m.capture, m.sources.is_empty()) {
            (CaptureState::Available, true) => tr("No screens or windows are offered by the compositor.").to_string(),
            (CaptureState::Unavailable(_), _) => tr("No sources: capture is not available in this session.").to_string(),
            (CaptureState::Unknown, _) => tr("Looking for screens and windows…").to_string(),
            _ => String::new(),
        };
        w.sources_empty.set_label(&empty);
        w.sources_empty.set_visible(!empty.is_empty());
        w.sources_list.set_visible(!m.sources.is_empty());
    }

    fn render_preview_and_stats(&self) {
        let m = self.model.borrow();
        let w = &self.w;
        let p = m.preview();
        w.preview_title.set_label(&p.title);
        w.preview_body.set_label(&p.body);
        // the preview's button: while it can be asked for, and saying when it waits for the person
        let waiting = matches!(m.preview, crate::model::PreviewPhase::Asking | crate::model::PreviewPhase::AwaitingConsent);
        w.preview_btn.set_visible(m.can_start() && m.preview != crate::model::PreviewPhase::On);
        w.preview_btn.set_sensitive(m.can_preview());
        if let Some(l) = w.preview_btn.child().and_then(|c| c.last_child()).and_then(|c| c.downcast::<gtk::Label>().ok()) {
            l.set_label(if waiting { tr("Waiting for your permission…") } else { tr("Show the preview") });
        }
        let live = m.is_recording() || m.phase == Phase::Stopping;
        let s = &m.stats;
        let dash = "—".to_string();
        let vals = [
            if live { format!("{:.1}", s.fps) } else { dash.clone() },
            if live { s.dropped.to_string() } else { dash.clone() },
            if live && !s.encoder.is_empty() {
                format!("{} · {}{}", s.encoder, s.codec, if s.zero_copy { " · zero-copy" } else { "" })
            } else {
                dash.clone()
            },
            if live { format!("{:.0} kbit/s", s.bitrate_kbps) } else { dash.clone() },
            if live && s.width > 0 { format!("{}×{}", s.width, s.height) } else { dash.clone() },
            if live { trf("{n} %", &[("n", format!("{:.0}", s.cpu_percent))]) } else { dash.clone() },
            match (live, s.gpu_percent) {
                (true, Some(g)) => trf("{n} %", &[("n", g.to_string())]),
                (true, None) => tr("not available").to_string(),
                _ => dash.clone(),
            },
        ];
        for (l, v) in w.stat_values.iter().zip(vals) {
            l.set_label(&v);
        }
        w.stats_hint.set_label(if live { "" } else { tr("The numbers appear while recording.") });
        w.stats_hint.set_visible(!live);
        // while recording, each other format's file: its own numbers (or why it is not recorded); the numbers' rows draw
        // closer to make room (before recording, the line under the folder says which formats are made)
        let rows: Vec<(String, String, bool)> =
            if live { s.outputs.iter().filter(|o| o.format != "16:9").map(output_row).collect() } else { Vec::new() };
        w.stats_grid.set_row_spacing(if rows.is_empty() { 12 } else { 6 });
        fill_output_rows(&w.outputs_box, &rows);
        w.flag_btn.set_sensitive(m.is_recording());
        w.pause_btn.set_sensitive(m.is_recording());
        let paused = m.is_recording() && s.paused;
        if w.pause_btn.has_css_class("paused") != paused {
            w.pause_btn.set_child(Some(&crate::ui::widgets::icon(if paused { "play" } else { "pause" }, 14, &["muted-fg"])));
            w.pause_btn.set_tooltip_text(Some(if paused { tr("Resume (P)") } else { tr("Pause (P)") }));
            if paused {
                w.pause_btn.add_css_class("paused");
            } else {
                w.pause_btn.remove_css_class("paused");
            }
        }
        // the markers panel: rebuilt only when the count changes
        let shown = {
            let mut n = 0;
            let mut c = w.markers_list.first_child();
            while let Some(x) = c {
                n += 1;
                c = x.next_sibling();
            }
            n
        };
        let markers = if live { s.markers.as_slice() } else { &[] };
        if shown != markers.len() {
            while let Some(c) = w.markers_list.first_child() {
                w.markers_list.remove(&c);
            }
            for (at, label_text) in markers.iter().rev() {
                let r = crate::ui::widgets::hbox(10);
                r.append(&crate::ui::widgets::label(&cast_core::markers::clock(*at), &["t11", "mono", "muted"]));
                r.append(&crate::ui::widgets::label(label_text, &["t12", "text2"]));
                w.markers_list.append(&r);
            }
        }
        w.markers_scroll.set_visible(!markers.is_empty());
        w.markers_hint.set_visible(markers.is_empty());
        let mut a = self.anim.borrow_mut();
        a.cpu.set_target(if live { s.cpu_percent.clamp(0.0, 100.0) } else { 0.0 });
        a.gpu.set_target(if live { f64::from(s.gpu_percent.unwrap_or(0) as u32) } else { 0.0 });
    }

    fn render_output(&self) {
        let st = self.st.borrow();
        self.w.folder_label.set_label(&tilde(&self.w.out_folder.borrow()));
        // a scene recording records the scene (while recording, the one on the air); one screen whole, that screen
        let scene = {
            let (profile, recording) = {
                let m = self.model.borrow();
                (m.profile, matches!(m.phase, Phase::Recording | Phase::Stopping))
            };
            let scenes = self.w.scenes.borrow();
            scenes.collections.get(crate::scenes::profile_key(profile)).and_then(|c| {
                if recording {
                    st.on_air.filter(|_| !st.scene_index.is_empty()).and_then(|i| c.scenes.get(i))
                } else {
                    c.current().filter(|_| !c.is_single_source())
                }
                .map(|s| s.name.clone())
            })
        };
        let formats: Vec<&str> = {
            let profile = self.model.borrow().profile;
            let scenes = self.w.scenes.borrow();
            scenes.collections.get(crate::scenes::profile_key(profile)).map(|c| c.format_names()).unwrap_or_default()
        };
        let name = match (scene, &st.selected) {
            (Some(scene), _) if formats.len() > 1 => {
                trf("Records the scene \"{name}\" in {formats}.", &[("name", scene), ("formats", formats.join(" + "))])
            }
            (Some(scene), _) => trf("Records the scene \"{name}\".", &[("name", scene)]),
            (None, Some(SourceKey::Monitor(c))) => trf("Records the screen {name}.", &[("name", c.clone())]),
            (None, Some(SourceKey::Window(_))) => tr("Records the chosen window.").to_string(),
            (None, None) => tr("No source chosen yet.").to_string(),
        };
        self.w.file_label.set_label(&name);
    }

    fn render_locks(&self) {
        let (can, profile) = {
            let m = self.model.borrow();
            (m.can_configure(), m.profile)
        };
        for (p, b) in &self.w.profile_btns {
            b.set_sensitive(can);
            // (set_active fires the toggle handler, which updates the model: no model borrow is held here)
            if *p == profile && !b.is_active() {
                b.set_active(true);
            }
        }
        self.w.sources_list.set_sensitive(can);
        self.w.folder_btn.set_sensitive(can);
        self.w.desktop_switch.set_sensitive(can);
        self.w.mic_switch.set_sensitive(can);
    }

    // ---- the live picture ---------------------------------------------------------------------------------------

    /// The live picture in the Program: the region from our own daemon (opened once its secret is known, again when
    /// the daemon changes), read 30 times a second while the Program is on screen; the engine writes it only while we
    /// say we look.
    fn wire_live_picture(self: &Rc<Self>) {
        let region: Rc<RefCell<Option<cast_core::preview::Shared>>> = Rc::new(RefCell::new(None));
        let opening = Rc::new(Cell::new(false));
        let (tx, rx) = async_channel::bounded::<Option<cast_core::preview::Shared>>(1);
        {
            let (region, opening) = (region.clone(), opening.clone());
            glib::spawn_future_local(async move {
                while let Ok(r) = rx.recv().await {
                    *region.borrow_mut() = r;
                    opening.set(false);
                }
            });
        }
        let (mut buf, mut last_seq, mut showing, mut tries, mut started_ns) = (Vec::new(), 0u64, false, 0u32, 0u64);
        let app = self.clone();
        glib::timeout_add_local(Duration::from_millis(33), move || {
            let now = cast_core::clock::monotonic_ns();
            if region.borrow().is_none() {
                // asked again now and then (the daemon may not be up yet, or may have been restarted)
                tries += 1;
                let secret = app.secret.lock().ok().and_then(|s| s.clone());
                if !opening.get() && tries % 60 == 1 && (secret.is_some() || app.model.borrow().daemon == crate::model::DaemonState::Ready) {
                    opening.set(true);
                    let (tx, socket) = (tx.clone(), app.socket.clone());
                    std::thread::spawn(move || {
                        let _ = tx.send_blocking(crate::client::open_preview(&socket, secret.as_deref()).ok());
                    });
                }
                return glib::ControlFlow::Continue;
            }
            let reg = region.borrow();
            let Some(r) = reg.as_ref() else { return glib::ControlFlow::Continue };
            if app.w.program_stack.is_mapped() || app.w.preview_stack.is_mapped() || app.w.scene_editor.is_watching() {
                r.want_until(now + 2_000_000_000);
            }
            // a picture belongs on screen while a recording or the preview runs (a still screen sends no new frames:
            // the last one stays); otherwise the empty states
            let (live, previewing) = {
                let m = app.model.borrow();
                let previewing = m.preview == crate::model::PreviewPhase::On;
                (matches!(m.phase, Phase::Recording | Phase::Stopping) || previewing, previewing)
            };
            // the editor's stage shows the preview only (what is recorded is the Studio's)
            if !previewing {
                app.w.scene_editor.set_pictures(&[None, None, None]);
            }
            if !live {
                if showing {
                    app.w.program_stack.set_visible_child_name("empty");
                    app.w.preview_stack.set_visible_child_name("empty");
                    showing = false;
                    started_ns = 0;
                }
                return glib::ControlFlow::Continue;
            }
            if started_ns == 0 {
                started_ns = now;
            }
            match r.read(&mut buf) {
                // a frame of this run (older ones are another run's)
                Some(f) if f.seq != last_seq && f.written_ns + 2_000_000_000 >= started_ns => {
                    last_seq = f.seq;
                    // one picture, or a scene's formats side by side: each cut out of the frame (nothing copied again)
                    let parts = picture_parts(&buf, &f);
                    let Some(tex) = parts[0].clone() else { return glib::ControlFlow::Continue };
                    app.w.program_picture.set_paintable(Some(&tex));
                    // the Prévia shows the vertical one when it is made (the design's "Vertical 9:16 · Shorts em paralelo")
                    app.w.preview_picture.set_paintable(Some(parts[1].as_ref().unwrap_or(&tex)));
                    if previewing {
                        app.w.scene_editor.set_pictures(&parts);
                    }
                    if !showing {
                        app.w.program_stack.set_visible_child_name("live");
                        if app.w.preview_stack.visible_child_name().as_deref() != Some("next") {
                            app.w.preview_stack.set_visible_child_name("live");
                        }
                        showing = true;
                    }
                }
                _ => {}
            }
            glib::ControlFlow::Continue
        });
    }

    // ---- the consent dialog -----------------------------------------------------------------------------------

    fn render_dialog(self: &Rc<Self>) {
        let want = self.model.borrow().consent_dialog().map(|(r, own)| (r.request_id.clone(), r.what.clone(), own));
        let showing = self.st.borrow().dialog_request.clone();
        // the dialog shows exactly one request, as whose it is: when either changes (answered, replaced, expired) the
        // dialog does too
        if showing.is_some() && showing != want.as_ref().map(|w| (w.0.clone(), w.2)) {
            if let Some(d) = self.st.borrow_mut().dialog.take() {
                d.destroy();
            }
            let mut st = self.st.borrow_mut();
            st.dialog_request = None;
            st.dialog_countdown = None;
            st.dialog_buttons.clear();
            self.anim.borrow_mut().dialog_opacity.snap(0.0);
        }
        if let Some((id, what, own)) = want {
            if self.st.borrow().dialog_request.is_none() {
                self.st.borrow_mut().dialog_request = Some((id, own));
                self.open_dialog(&what, own);
            }
        }
    }

    fn open_dialog(self: &Rc<Self>, what: &str, own: bool) {
        use crate::ui::widgets::{icon, line_height, spacer};
        // the system's approval as the design draws it ("Sistema · Aprovar captura de tela", 560 px)
        let dialog = gtk::Window::builder()
            .transient_for(&self.w.window)
            .modal(true)
            .resizable(false)
            .title(tr("Allow recording?"))
            .default_width(560)
            .css_classes(["cast-dialog", "approve-dialog"])
            .build();
        let no_titlebar = hbox(0);
        no_titlebar.set_visible(false);
        dialog.set_titlebar(Some(&no_titlebar));
        let root = vbox(0);
        // header: who asks, when, and the system's seal
        let head = hbox(12);
        head.add_css_class("approve-head");
        let logo = match gdk::Texture::from_bytes(&glib::Bytes::from_static(LOGO)) {
            Ok(t) => gtk::Image::from_paintable(Some(&t)),
            Err(_) => gtk::Image::new(),
        };
        logo.set_pixel_size(36);
        head.append(&logo);
        let who = vbox(4);
        who.set_valign(gtk::Align::Center);
        let t = label(if own { tr("Kalango Cast wants to capture") } else { tr("Another program wants to capture") }, &["approve-title"]);
        line_height(&t, 18);
        who.append(&t);
        who.append(&crate::ui::widgets::label(tr("Asked now · approval of the system"), &["t11", "muted"]));
        head.append(&who);
        head.append(&spacer());
        let seal = hbox(0);
        seal.add_css_class("approve-seal");
        seal.set_size_request(28, 28);
        seal.set_valign(gtk::Align::Center);
        seal.append(&icon("shield", 28, &["gold-fg"]));
        head.append(&seal);
        root.append(&head);
        let line = hbox(0);
        line.add_css_class("approve-line");
        root.append(&line);
        let body = vbox(12);
        body.add_css_class("approve-body");
        if !own {
            // not ours: the person must not approve it believing this app asked
            body.append(&label(tr("Request from another program"), &["t12", "semibold", "coral-fg"]));
        }
        body.append(&label(tr("What may be captured"), &["t12", "semibold"]));
        let intro = if own {
            tr("Kalango Cast asks the recording service to do this. It describes it exactly like this:")
        } else {
            tr("Another program asked the recording service to do this. It describes it exactly like this:")
        };
        let intro_l = label(intro, &["t11", "muted"]);
        intro_l.set_wrap(true);
        intro_l.set_max_width_chars(1);
        intro_l.set_hexpand(true);
        body.append(&intro_l);
        // the service's own words, escaped by the service; shown as plain text (no markup), never edited here
        let what_label = gtk::Label::builder()
            .label(crate::model::clip_what(what))
            .selectable(false)
            .use_markup(false)
            .wrap(true)
            .wrap_mode(gtk::pango::WrapMode::Char)
            .xalign(0.0)
            .halign(gtk::Align::Fill)
            .css_classes(["what", "mono"])
            .build();
        // a tall text scrolls inside its own box: the buttons below stay on the screen whatever the service sent
        let what_scroll = gtk::ScrolledWindow::builder()
            .hscrollbar_policy(gtk::PolicyType::Never)
            .vscrollbar_policy(gtk::PolicyType::Automatic)
            .propagate_natural_height(true)
            .max_content_height(220)
            .child(&what_label)
            .css_classes(["approve-what"])
            .build();
        body.append(&what_scroll);
        let countdown = label("", &["t11", "muted"]);
        body.append(&countdown);
        // how long: the engine's approval is for this one request
        body.append(&label(tr("For how long"), &["t12", "semibold"]));
        let seg = hbox(2);
        seg.add_css_class("approve-seg");
        seg.set_halign(gtk::Align::Start);
        for (i, name) in [tr("Only now"), tr("This session"), tr("Always for this app")].into_iter().enumerate() {
            let b = gtk::Button::builder().label(name).css_classes(["approve-opt"]).build();
            if i == 0 {
                b.add_css_class("on");
            } else {
                b.set_sensitive(false);
                b.set_tooltip_text(Some(tr("The recording service approves one request at a time.")));
            }
            seg.append(&b);
        }
        body.append(&seg);
        let warn = hbox(10);
        warn.add_css_class("approve-warn");
        let dot = hbox(0);
        dot.add_css_class("approve-dot");
        dot.set_size_request(8, 8);
        dot.set_valign(gtk::Align::Start);
        warn.append(&dot);
        let wl =
            label(tr("While recording, this window shows a red dot and a timer at the top. Nothing is recorded if you deny."), &["t11", "text2"]);
        wl.set_wrap(true);
        wl.set_max_width_chars(1);
        wl.set_hexpand(true);
        warn.append(&wl);
        body.append(&warn);
        root.append(&body);
        let line2 = hbox(0);
        line2.add_css_class("approve-line");
        root.append(&line2);
        let buttons = hbox(8);
        buttons.add_css_class("approve-foot");
        let keys = crate::ui::widgets::label(tr("Tab moves · Enter allows · Esc denies"), &["t11", "dim"]);
        keys.set_valign(gtk::Align::Center);
        buttons.append(&keys);
        buttons.append(&spacer());
        let deny = gtk::Button::builder().label(tr("Deny")).css_classes(["add-cancel"]).build();
        let allow_inner = hbox(6);
        allow_inner.append(&icon("check", 14, &["accent-on"]));
        allow_inner.append(&crate::ui::widgets::label(tr("Allow now"), &["t12", "medium"]));
        let allow = gtk::Button::builder().child(&allow_inner).css_classes(["first-primary"]).build();
        buttons.append(&deny);
        buttons.append(&allow);
        root.append(&buttons);
        dialog.set_child(Some(&root));
        dialog.set_default_widget(Some(&allow));
        let app = self.clone();
        deny.connect_clicked(move |_| app.dispatch(Msg::Deny));
        let app = self.clone();
        let allow_btn = allow.clone();
        let deny_btn = deny.clone();
        allow.connect_clicked(move |_| {
            allow_btn.set_sensitive(false);
            deny_btn.set_sensitive(false);
            app.dispatch(Msg::Allow);
        });
        // Esc and closing the window mean no
        let key = gtk::EventControllerKey::new();
        let app = self.clone();
        key.connect_key_pressed(move |_, k, _, _| {
            if k == gdk::Key::Escape {
                app.dispatch(Msg::Deny);
                glib::Propagation::Stop
            } else {
                glib::Propagation::Proceed
            }
        });
        dialog.add_controller(key);
        let app = self.clone();
        dialog.connect_close_request(move |_| {
            app.dispatch(Msg::Deny);
            glib::Propagation::Stop
        });
        self.w.scrim.set_visible(true);
        {
            let scrim = self.w.scrim.clone();
            dialog.connect_destroy(move |_| scrim.set_visible(false));
        }
        dialog.set_opacity(0.0);
        dialog.present();
        {
            let mut st = self.st.borrow_mut();
            st.dialog = Some(dialog);
            st.dialog_countdown = Some(countdown);
            st.dialog_buttons = vec![deny, allow];
        }
        self.anim.borrow_mut().dialog_opacity.snap(0.0);
        self.anim.borrow_mut().dialog_opacity.set_target(1.0);
        self.update_countdown(Instant::now());
        self.kick();
    }

    fn update_countdown(&self, now: Instant) {
        let m = self.model.borrow();
        if let (Some((req, _)), Some(l)) = (m.consent_dialog(), self.st.borrow().dialog_countdown.as_ref()) {
            l.set_label(&trf("Expires in {n} s", &[("n", req.seconds_left(now).to_string())]));
        }
    }

    // ---- motion -----------------------------------------------------------------------------------------------

    /// Runs the frame clock only while something moves (a resting window costs no frames).
    fn kick(self: &Rc<Self>) {
        if self.animating.replace(true) {
            return;
        }
        let app = self.clone();
        let last = Cell::new(0i64);
        self.w.window.add_tick_callback(move |_, clock| {
            let t = clock.frame_time();
            let dt = if last.get() == 0 { 1.0 / 60.0 } else { (t - last.get()) as f64 / 1e6 };
            last.set(t);
            if app.step_animation(dt) {
                glib::ControlFlow::Continue
            } else {
                app.animating.set(false);
                glib::ControlFlow::Break
            }
        });
    }

    fn step_animation(&self, dt: f64) -> bool {
        let mut a = self.anim.borrow_mut();
        let moving = [a.dot.step(dt), a.cpu.step(dt), a.gpu.step(dt), a.dialog_opacity.step(dt)].into_iter().any(|m| m);
        self.w.cpu_bar.set_value(a.cpu.value().clamp(0.0, 100.0));
        self.w.gpu_bar.set_value(a.gpu.value().clamp(0.0, 100.0));
        self.w.dot.queue_draw();
        if let Some(d) = &self.st.borrow().dialog {
            d.set_opacity(a.dialog_opacity.value().clamp(0.0, 1.0));
        }
        moving
    }
}

/// A path for display: the home folder shown as `~`.
pub(crate) fn tilde(path: &std::path::Path) -> String {
    match path.strip_prefix(glib::home_dir()) {
        Ok(rest) if rest.as_os_str().is_empty() => "~".to_string(),
        Ok(rest) => format!("~/{}", rest.display()),
        Err(_) => path.display().to_string(),
    }
}

/// A source row as the design draws it: the drag mark, a 24 px tile with the kind (whole screen or window), the title
/// (12 px Medium) and what it is (11 px). The design's eye and lock are left out: the engine has no per-source
/// visibility or lock.
/// The key of a Fontes row for a source as the engine names it (`m:` a monitor, `w:` a window; None: not listed there).
fn source_row_key(v: &serde_json::Value) -> Option<String> {
    match v["kind"].as_str()? {
        "monitor" | "area" => v["connector"].as_str().map(|c| format!("m:{c}")),
        "window" => v["id"].as_u64().map(|id| format!("w:{id}")),
        _ => None,
    }
}

/// A row of the Fontes list; one the recording `lost` says so (warning colour, dimmed tile) instead of its size.
fn add_source_row(list: &gtk::ListBox, key: &str, title: &str, sub: &str, lost: bool) {
    use crate::ui::widgets::{icon, line_height};
    let kind = if key.starts_with("m:") { "display" } else { "window" };
    let row_box = hbox(8);
    row_box.add_css_class("source-row");
    row_box.append(&icon("drag", 12, &["dim-fg"]));
    let tile = gtk::Box::new(gtk::Orientation::Horizontal, 0);
    tile.add_css_class("source-tile");
    tile.set_size_request(24, 24);
    tile.set_valign(gtk::Align::Center);
    tile.append(&icon(kind, 24, &["teal-fg"]));
    row_box.append(&tile);
    let texts = vbox(1);
    texts.set_valign(gtk::Align::Center);
    texts.set_hexpand(true);
    let t = label(title, &["t12", "medium"]);
    t.set_ellipsize(gtk::pango::EllipsizeMode::End);
    t.set_max_width_chars(1);
    t.set_hexpand(true);
    line_height(&t, 15);
    let d = if lost {
        tile.add_css_class("lost");
        label(tr("Lost · the recording goes on without it"), &["t11", "scene-out"])
    } else {
        label(sub, &["t11", "muted"])
    };
    d.set_ellipsize(gtk::pango::EllipsizeMode::End);
    d.set_max_width_chars(1);
    line_height(&d, 13);
    texts.append(&t);
    texts.append(&d);
    row_box.append(&texts);
    let row = gtk::ListBoxRow::builder().child(&row_box).build();
    row.set_widget_name(key);
    row.set_tooltip_text(Some(title));
    if lost {
        row.set_tooltip_text(Some(&format!(
            "{title}\n{}",
            tr("It comes back into the recording by itself as soon as it is there again (Relink tries now)")
        )));
    }
    list.append(&row);
}

/// A picked source as a scene keeps it (a window by its app and title: ids change between sessions).
fn key_scene_source(key: &SourceKey, sources: &SourceList) -> crate::scenes::SceneSource {
    match key {
        SourceKey::Monitor(c) => crate::scenes::SceneSource::Monitor { connector: c.clone() },
        SourceKey::Window(id) => match sources.windows.iter().find(|w| w.id == *id) {
            Some(w) => crate::scenes::SceneSource::Window { app_id: w.app_id.clone(), title: w.title.clone() },
            None => crate::scenes::SceneSource::Window { app_id: String::new(), title: String::new() },
        },
    }
}

/// The page stack under `w` (the rail's pages).
/// An output's row in Output health: its format, what it says (its size and numbers, or why it is not recorded), and
/// whether that is a problem.
fn output_row(o: &crate::model::OutputStat) -> (String, String, bool) {
    if let Some(e) = &o.error {
        return (o.format.clone(), e.clone(), true);
    }
    let text = trf(
        "{w}×{h} · {dropped} dropped · {kbps} kbit/s",
        &[("w", o.width.to_string()), ("h", o.height.to_string()), ("dropped", o.dropped.to_string()), ("kbps", format!("{:.0}", o.bitrate_kbps))],
    );
    match &o.warning {
        Some(w) => (o.format.clone(), format!("{text} · {w}"), false),
        None => (o.format.clone(), text, false),
    }
}

/// Output health's rows of the other formats (rebuilt only when they change).
fn fill_output_rows(b: &gtk::Box, rows: &[(String, String, bool)]) {
    let key = format!("{rows:?}");
    if b.widget_name() == key.as_str() {
        return;
    }
    b.set_widget_name(&key);
    while let Some(c) = b.first_child() {
        b.remove(&c);
    }
    for (name, text, bad) in rows {
        let r = hbox(6);
        r.append(&crate::ui::widgets::icon(if name == "9:16" { "phone" } else { "display" }, 14, &["muted-fg"]));
        let n = label(name, &["t11", "muted"]);
        r.append(&n);
        let v = label(text, &["t11", "medium", "tnum", if *bad { "coral-fg" } else { "text2" }]);
        v.set_hexpand(true);
        v.set_halign(gtk::Align::End);
        v.set_xalign(1.0);
        v.set_ellipsize(gtk::pango::EllipsizeMode::End);
        v.set_max_width_chars(1);
        v.set_tooltip_text(Some(text));
        r.append(&v);
        b.append(&r);
    }
    b.set_visible(!rows.is_empty());
}

/// The pictures of a frame of the live picture's region, by format ([`cast_core::Format::index`]): a single picture is
/// the 16:9 one; a scene's formats side by side ([`cast_core::preview::atlas`]) are each cut out of it, sharing the
/// frame's bytes (copied once, out of the region).
pub fn picture_parts(buf: &[u8], f: &cast_core::preview::Frame) -> [Option<gdk::Texture>; 3] {
    let fmt = gdk::MemoryFormat::B8g8r8x8;
    let len = (f.stride as usize * f.height as usize).min(buf.len());
    let bytes = glib::Bytes::from(&buf[..len]);
    if f.layout == 0 {
        return [Some(gdk::MemoryTexture::new(f.width as i32, f.height as i32, fmt, &bytes, f.stride as usize).upcast()), None, None];
    }
    let (_, _, rects) = cast_core::preview::atlas(f.layout);
    let mut out = [None, None, None];
    for (slot, r) in out.iter_mut().zip(rects) {
        let Some(r) = r.filter(|r| r.x + r.width <= f.width && r.y + r.height <= f.height) else { continue };
        let start = (r.y * f.stride + r.x * 4) as usize;
        let end = start + ((r.height - 1) * f.stride + r.width * 4) as usize;
        if end > len {
            continue;
        }
        let sub = glib::Bytes::from_bytes(&bytes, start..end);
        *slot = Some(gdk::MemoryTexture::new(r.width as i32, r.height as i32, fmt, &sub, f.stride as usize).upcast());
    }
    out
}

fn find_stack(w: &gtk::Widget) -> Option<gtk::Stack> {
    if let Some(s) = w.downcast_ref::<gtk::Stack>() {
        if s.child_by_name(crate::studio::Section::SceneEditor.key()).is_some() {
            return Some(s.clone());
        }
    }
    let mut c = w.first_child();
    while let Some(x) = c {
        if let Some(s) = find_stack(&x) {
            return Some(s);
        }
        c = x.next_sibling();
    }
    None
}

fn parse_key(name: &str) -> Option<SourceKey> {
    if let Some(c) = name.strip_prefix("m:") {
        return Some(SourceKey::Monitor(c.to_string()));
    }
    name.strip_prefix("w:").and_then(|id| id.parse().ok()).map(SourceKey::Window)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn source_keys_round_trip_through_row_names() {
        assert_eq!(parse_key("m:DP-1"), Some(SourceKey::Monitor("DP-1".into())));
        assert_eq!(parse_key("w:42"), Some(SourceKey::Window(42)));
        assert_eq!(parse_key("w:x"), None);
        assert_eq!(SourceKey::Window(7).source(), Source::Window { id: 7 });
        assert_eq!(SourceKey::Monitor("DP-1".into()).source(), Source::Monitor { connector: "DP-1".into() });
    }

    #[test]
    fn paths_are_shown_with_the_home_as_tilde() {
        let home = glib::home_dir();
        assert_eq!(tilde(&home.join("Videos")), "~/Videos");
        assert_eq!(tilde(&home), "~");
        assert_eq!(tilde(std::path::Path::new("/srv/x")), "/srv/x");
    }

    #[test]
    fn a_folder_that_is_not_the_persons_is_refused_with_the_reason() {
        assert!(check_folder(std::path::Path::new("/tmp")).is_err(), "/tmp is the root's");
        assert!(check_folder(std::path::Path::new("/nonexistent/kalango-cast")).is_err());
        let dir = std::env::temp_dir().join(format!("kalango-cast-app-{}-folder", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        assert!(check_folder(&dir).is_ok());
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The critic's case: a monitor lost during the recording was still listed in Fontes as offered while the banner
    /// said it was lost. A lost source (as the engine names it) finds its row; an area's loss is its monitor's.
    #[test]
    fn a_lost_source_finds_its_row_in_fontes() {
        use serde_json::json;
        assert_eq!(source_row_key(&json!({"kind": "monitor", "connector": "CENA-B"})).as_deref(), Some("m:CENA-B"));
        assert_eq!(source_row_key(&json!({"kind": "area", "connector": "DP-1", "x": 0})).as_deref(), Some("m:DP-1"));
        assert_eq!(source_row_key(&json!({"kind": "window", "id": 42})).as_deref(), Some("w:42"));
        assert_eq!(source_row_key(&json!({"kind": "camera", "node": "cam"})), None, "cameras are not listed in Fontes");
        assert_eq!(source_row_key(&json!({"kind": "monitor"})), None);
    }
}
