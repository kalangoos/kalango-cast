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
    pub(crate) banner: gtk::Revealer,
    pub(crate) banner_box: gtk::Box,
    pub(crate) banner_label: gtk::Label,
    pub(crate) banner_dismiss: gtk::Button,
    /// The banner's alert icon and its check (a result that went well).
    pub(crate) banner_icons: [gtk::DrawingArea; 2],
    pub(crate) profile_btns: Vec<(Profile, gtk::ToggleButton)>,
    pub(crate) sources_list: gtk::ListBox,
    /// The first use's list of what the compositor offers (filled with the Studio's, never selectable).
    pub(crate) first_sources: gtk::ListBox,
    pub(crate) sources_empty: gtk::Label,
    pub(crate) preview_title: gtk::Label,
    pub(crate) preview_body: gtk::Label,
    pub(crate) stat_values: Vec<gtk::Label>,
    pub(crate) cpu_bar: gtk::LevelBar,
    pub(crate) gpu_bar: gtk::LevelBar,
    pub(crate) stats_hint: gtk::Label,
    /// Marks the moment (record.mark), on while recording.
    pub(crate) flag_btn: gtk::Button,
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
    last_config: Option<StartConfig>,
    /// The start's folder may be created (it is the default Videos folder): done off the GTK thread, before the start.
    last_folder_create: bool,
    dialog: Option<gtk::Window>,
    /// The request the open dialog shows (a different one means a new dialog).
    dialog_request: Option<String>,
    dialog_countdown: Option<gtk::Label>,
    dialog_buttons: Vec<gtk::Button>,
    /// A row selection made by the code (a list rebuild) must not count as the person's choice.
    rebuilding: bool,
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
}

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

/// Whether the process was started with `sig` ignored (SIG_IGN kept across exec).
fn ignored(sig: libc::c_int) -> bool {
    // SAFETY: sigaction only reads the disposition into a local (no new one is given)
    unsafe {
        let mut now: libc::sigaction = std::mem::zeroed();
        libc::sigaction(sig, std::ptr::null(), &mut now) == 0 && now.sa_sigaction == libc::SIG_IGN
    }
}

/// Makes the folder when it is the default one and missing (`create`), then checks it ([`check_folder`]). Touches the
/// disk: never on the GTK thread.
pub fn ready_folder(dir: &std::path::Path, create: bool) -> Result<(), String> {
    if create && !dir.exists() {
        std::fs::create_dir_all(dir)
            .map_err(|e| trf("The folder {dir} cannot be used: {why}", &[("dir", dir.display().to_string()), ("why", e.to_string())]))?;
    }
    check_folder(dir)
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

fn build(application: &gtk::Application) {
    // decide the theme first (it reads the system's preference), then put GTK's own widgets in the same one: a dark
    // GTK theme under light tokens leaves the buttons' text white on white
    let light = crate::ui::style::wants_light();
    if let Some(settings) = gtk::Settings::default() {
        settings.set_gtk_application_prefer_dark_theme(!light);
    }
    let provider = gtk::CssProvider::new();
    // the sibling apps' sheet and the Studio's; of the first window's sheet only the consent dialog's rules stay
    let dialog_rules: String = style::CSS.lines().filter(|l| l.contains("cast-dialog")).collect::<Vec<_>>().join("\n");
    provider.load_from_string(&format!(
        "{}\n{}\n{}\n{}\n{}\n{}\n{}\n{}\n{}\n{}\n{}\n{}",
        crate::ui::style::css(light),
        crate::studio::CSS,
        crate::first_use::CSS,
        crate::after_recording::CSS,
        crate::recovery::CSS,
        crate::performance::CSS,
        crate::iso::CSS,
        crate::audio::CSS,
        crate::control::CSS,
        crate::planned::CSS,
        crate::add_source::CSS,
        dialog_rules
    ));
    if let Some(display) = gdk::Display::default() {
        gtk::style_context_add_provider_for_display(&display, &provider, gtk::STYLE_PROVIDER_PRIORITY_USER + 1);
    }

    let (tx, rx) = async_channel::unbounded::<Msg>();
    let Some(socket) = client::default_socket() else {
        crate::say!("kalango-cast-app: XDG_RUNTIME_DIR is not set");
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
            last_config: None,
            last_folder_create: false,
            dialog: None,
            dialog_request: None,
            dialog_countdown: None,
            dialog_buttons: Vec::new(),
            rebuilding: false,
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
    });
    app.wire();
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
}

impl App {
    fn wire(self: &Rc<Self>) {
        let app = self.clone();
        self.w.record_btn.connect_clicked(move |_| app.on_record_clicked());
        let app = self.clone();
        self.w.banner_dismiss.connect_clicked(move |_| app.dispatch(Msg::DismissError));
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
                app.st.borrow_mut().selected = parse_key(row.widget_name().as_str());
                app.render_output();
            }
        });
        let app = self.clone();
        self.w.folder_btn.connect_clicked(move |_| app.choose_folder());
        // the pause button: pauses, or resumes when paused (the next status says which); resuming goes on the
        // registered connection (the daemon takes it from there only)
        let app = self.clone();
        self.w.pause_btn.connect_clicked(move |b| {
            if b.has_css_class("paused") {
                if let Err(e) = app.link.resume() {
                    crate::say!("{e}");
                }
                return;
            }
            std::thread::spawn(|| {
                if let Some(socket) = client::default_socket() {
                    let _ = client::call(&socket, "record.pause", json!({}), Duration::from_secs(3));
                }
            });
        });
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
        // a signal (the script stopping us, the terminal it runs in closing: SIGHUP) does the same; one that whoever started
        // us ignores (nohup's SIGHUP, the SIGINT of a job a script put in the background) stays ignored
        for sig in [libc::SIGTERM, libc::SIGINT, libc::SIGHUP] {
            if ignored(sig) {
                continue;
            }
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
                    crate::say!(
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
        let daemon_ready = matches!(msg, Msg::DaemonReady);
        let profile_changed = matches!(msg, Msg::SelectProfile(_));
        let effects = self.model.borrow_mut().update(msg);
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
                let create = self.st.borrow().last_folder_create;
                let _ = std::thread::Builder::new().name("cast-start".into()).spawn(move || {
                    // the folder is made and checked here, off the GTK thread (a slow or remote disk never freezes the window)
                    let dir = std::path::Path::new(&cfg.path).parent().map(std::path::Path::to_path_buf).unwrap_or_default();
                    if let Err(why) = ready_folder(&dir, create) {
                        let _ = tx.send_blocking(Msg::StartFailed { code: -32000, message: why, request_id: None });
                        return;
                    }
                    let msg = match client::call(&socket, "record.start", cfg.to_params(), Duration::from_secs(40)) {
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
        match self.build_config() {
            Ok(cfg) => {
                let create = std::path::Path::new(&cfg.path).parent() == Some(default_folder().as_path());
                let mut st = self.st.borrow_mut();
                st.last_config = Some(cfg);
                st.last_folder_create = create;
                drop(st);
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
        // (no disk here: the folder is made and checked by the start's thread, ready_folder)
        let folder = self.w.out_folder.borrow().clone();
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
        Ok(StartConfig { source: key.source(), path: path.display().to_string(), preset })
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
        // coral: an error; gold: something that asks for attention; teal with a check: what went well (saved)
        let (text, error, done) = match (&m.phase, &m.notice, &m.saved) {
            (Phase::Error(why), _, _) => (Some(why.clone()), true, false),
            (_, Some(n), _) => (Some(n.clone()), false, false),
            (_, None, Some(s)) => (Some(s.clone()), false, true),
            _ => (None, false, false),
        };
        if let Some(t) = &text {
            w.banner_label.set_label(t);
        }
        for (class, on) in [("error", error), ("done", done)] {
            if on {
                w.banner_box.add_css_class(class);
            } else {
                w.banner_box.remove_css_class(class);
            }
        }
        w.banner_icons[0].set_visible(!done);
        w.banner_icons[1].set_visible(done);
        w.banner_dismiss.set_visible(error);
        w.banner.set_reveal_child(text.is_some());
    }

    fn render_sources(self: &Rc<Self>) {
        let m = self.model.borrow();
        let w = &self.w;
        let changed = self.st.borrow().rendered_sources.as_ref() != Some(&m.sources);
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
                add_source_row(&w.sources_list, &format!("m:{}", mon.connector), &title, &sub);
                add_source_row(&w.first_sources, &format!("m:{}", mon.connector), &title, &sub);
                keys.push(SourceKey::Monitor(mon.connector.clone()));
            }
            for win in &m.sources.windows {
                let (title, sub) = crate::model::window_row(win);
                add_source_row(&w.sources_list, &format!("w:{}", win.id), &title, &sub);
                add_source_row(&w.first_sources, &format!("w:{}", win.id), &title, &sub);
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
            if live { format!("{:.0} %", s.cpu_percent) } else { dash.clone() },
            match (live, s.gpu_percent) {
                (true, Some(g)) => format!("{g} %"),
                (true, None) => tr("not available").to_string(),
                _ => dash.clone(),
            },
        ];
        for (l, v) in w.stat_values.iter().zip(vals) {
            l.set_label(&v);
        }
        w.stats_hint.set_label(if live { "" } else { tr("The numbers appear while recording.") });
        w.stats_hint.set_visible(!live);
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
        let name = match &st.selected {
            Some(SourceKey::Monitor(c)) => trf("Records the screen {name}.", &[("name", c.clone())]),
            Some(SourceKey::Window(_)) => tr("Records the chosen window.").to_string(),
            None => tr("No source chosen yet.").to_string(),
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

    // ---- the consent dialog -----------------------------------------------------------------------------------

    fn render_dialog(self: &Rc<Self>) {
        let want = self.model.borrow().consent_dialog().map(|(r, own)| (r.request_id.clone(), r.what.clone(), own));
        let showing = self.st.borrow().dialog_request.clone();
        // the dialog shows exactly one request: when it changes (answered, replaced, expired) the dialog does too
        if showing.is_some() && showing != want.as_ref().map(|w| w.0.clone()) {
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
                self.st.borrow_mut().dialog_request = Some(id);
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
        let mut only_now = None;
        for (i, name) in [tr("Only now"), tr("This session"), tr("Always for this app")].into_iter().enumerate() {
            let b = gtk::Button::builder().label(name).css_classes(["approve-opt"]).build();
            if i == 0 {
                b.add_css_class("on");
                only_now = Some(b.clone());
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
        let keys = crate::ui::widgets::label(dialog_keys(own), &["t11", "dim"]);
        keys.set_valign(gtk::Align::Center);
        buttons.append(&keys);
        buttons.append(&spacer());
        let (deny, allow) = approval_buttons();
        buttons.append(&deny);
        buttons.append(&allow);
        root.append(&buttons);
        dialog.set_child(Some(&root));
        // Allow is the default only for our own request; another program's never is
        if own {
            dialog.set_default_widget(Some(&allow));
        }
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
        // Esc and closing the window mean no; Enter does what the keys line says (seen before the buttons get it)
        let key = gtk::EventControllerKey::new();
        key.set_propagation_phase(gtk::PropagationPhase::Capture);
        let app = self.clone();
        let (allow_k, deny_k, dialog_k) = (allow.downgrade(), deny.downgrade(), dialog.downgrade());
        key.connect_key_pressed(move |_, k, _, _| {
            if k == gdk::Key::Escape {
                app.dispatch(Msg::Deny);
                return glib::Propagation::Stop;
            }
            if !matches!(k, gdk::Key::Return | gdk::Key::KP_Enter | gdk::Key::ISO_Enter) {
                return glib::Propagation::Proceed;
            }
            let (Some(allow), Some(deny), Some(dialog)) = (allow_k.upgrade(), deny_k.upgrade(), dialog_k.upgrade()) else {
                return glib::Propagation::Stop;
            };
            let focus = match gtk::prelude::GtkWindowExt::focus(&dialog) {
                Some(w) if w == deny || w.is_ancestor(&deny) => DialogFocus::Deny,
                Some(w) if w == allow || w.is_ancestor(&allow) => DialogFocus::Allow,
                _ => DialogFocus::Other,
            };
            match enter_does(own, allow.is_sensitive(), focus) {
                EnterDoes::Press => glib::Propagation::Proceed,
                EnterDoes::Allow => {
                    allow.emit_clicked();
                    glib::Propagation::Stop
                }
                EnterDoes::Nothing => glib::Propagation::Stop,
            }
        });
        dialog.add_controller(key);
        arm(&allow, own);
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
        // where the keyboard starts: on our own request, not on a button (Enter does nothing until "Allow now" is armed,
        // then it is there and Enter allows, as the keys line says); on another program's, on Deny (Enter denies)
        match (&only_now, own) {
            (Some(o), true) => {
                o.grab_focus();
            }
            _ => {
                deny.grab_focus();
            }
        }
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
/// How long the approval's "Allow now" stays off after the dialog shows (or shows another request in its place): a click
/// or a key already on its way never approves what has just appeared.
const ARMING: Duration = Duration::from_secs(1);

/// The approval's two buttons: "Deny", and "Allow now" off until [`arm`] turns it on (what lands on it the moment it
/// shows was meant for what was there before).
fn approval_buttons() -> (gtk::Button, gtk::Button) {
    use crate::ui::widgets::icon;
    let deny = gtk::Button::builder().label(tr("Deny")).css_classes(["add-cancel"]).build();
    let allow_inner = hbox(6);
    allow_inner.append(&icon("check", 14, &["accent-on"]));
    allow_inner.append(&crate::ui::widgets::label(tr("Allow now"), &["t12", "medium"]));
    let allow = gtk::Button::builder().child(&allow_inner).css_classes(["first-primary"]).sensitive(false).build();
    (deny, allow)
}

/// "Allow now" turns on [`ARMING`] after now; then, for our own request, the keyboard is on it (Enter allows, as the keys
/// line says).
fn arm(allow: &gtk::Button, own: bool) {
    let allow_w = allow.downgrade();
    glib::timeout_add_local_once(ARMING, move || {
        if let Some(allow) = allow_w.upgrade() {
            allow.set_sensitive(true);
            if own {
                allow.grab_focus();
            }
        }
    });
}

/// Where the keyboard is in the approval dialog.
#[derive(Clone, Copy, Debug, PartialEq)]
enum DialogFocus {
    Deny,
    Allow,
    /// Elsewhere (the options, nothing).
    Other,
}

/// What Enter does in the approval dialog.
#[derive(Clone, Copy, Debug, PartialEq)]
enum EnterDoes {
    /// What the button in focus does (Deny denies; Allow, once armed, allows).
    Press,
    Allow,
    Nothing,
}

/// Enter allows only our own request, once armed; on another program's request it never allows unless the person moved
/// to "Allow now" themselves; on Deny it denies.
fn enter_does(own: bool, armed: bool, focus: DialogFocus) -> EnterDoes {
    match focus {
        DialogFocus::Deny => EnterDoes::Press,
        DialogFocus::Allow if armed => EnterDoes::Press,
        DialogFocus::Other if own && armed => EnterDoes::Allow,
        _ => EnterDoes::Nothing,
    }
}

/// The keys line at the foot of the approval dialog: what the keys really do there.
fn dialog_keys(own: bool) -> &'static str {
    if own {
        tr("Tab moves · Enter allows · Esc denies")
    } else {
        tr("Tab moves · Enter presses the button in focus · Esc denies")
    }
}

fn add_source_row(list: &gtk::ListBox, key: &str, title: &str, sub: &str) {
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
    let d = label(sub, &["t11", "muted"]);
    d.set_ellipsize(gtk::pango::EllipsizeMode::End);
    d.set_max_width_chars(1);
    line_height(&d, 13);
    texts.append(&t);
    texts.append(&d);
    row_box.append(&texts);
    let row = gtk::ListBoxRow::builder().child(&row_box).build();
    row.set_widget_name(key);
    row.set_tooltip_text(Some(title));
    list.append(&row);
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

    /// Enter allows only our own request and only once armed; on another program's request it allows only when the
    /// person moved to "Allow now" themselves (armed); on Deny it denies. The keys line says it as it is.
    #[test]
    fn enter_in_the_approval_does_what_the_keys_line_says() {
        use DialogFocus::*;
        assert_eq!(enter_does(true, true, Other), EnterDoes::Allow);
        assert_eq!(enter_does(true, false, Other), EnterDoes::Nothing, "not armed yet: nothing");
        assert_eq!(enter_does(true, true, Deny), EnterDoes::Press, "on Deny it denies");
        assert_eq!(enter_does(false, true, Other), EnterDoes::Nothing, "another program's: never the default");
        assert_eq!(enter_does(false, false, Allow), EnterDoes::Nothing);
        assert_eq!(enter_does(false, true, Allow), EnterDoes::Press, "moved there by the person, armed");
        assert_eq!(enter_does(false, true, Deny), EnterDoes::Press);
        assert_eq!(dialog_keys(true), tr("Tab moves · Enter allows · Esc denies"));
        assert_eq!(dialog_keys(false), tr("Tab moves · Enter presses the button in focus · Esc denies"));
        assert!(ARMING >= Duration::from_secs(1), "a click on its way never lands on a request that just appeared");
    }

    /// A signal whoever started the app ignores is seen as such (nohup's SIGHUP is not taken over by the app).
    #[test]
    fn an_ignored_signal_is_seen() {
        // SAFETY: only SIG_IGN is given (no handler code runs), and the old disposition is put back right after
        unsafe {
            let mut ign: libc::sigaction = std::mem::zeroed();
            ign.sa_sigaction = libc::SIG_IGN;
            let mut old: libc::sigaction = std::mem::zeroed();
            libc::sigaction(libc::SIGUSR2, &ign, &mut old);
            let seen = ignored(libc::SIGUSR2);
            libc::sigaction(libc::SIGUSR2, &old, std::ptr::null_mut());
            assert!(seen);
        }
        assert!(!ignored(libc::SIGWINCH), "a signal at its default is not");
    }

    /// The real buttons of the approval: "Allow now" is built off, stays off for the arming moment, then turns on (the
    /// main loop running, as in the app). GTK needs a display: the test starts a private X server (Xvfb, never the
    /// person's display) and builds the buttons in a child process on it; without Xvfb it says so and is skipped.
    #[test]
    fn allow_now_is_off_until_armed() {
        if std::env::var_os("KALANGO_CAST_GTK_CHILD").is_some() {
            return arming_on_a_display();
        }
        let Ok(mut xvfb) = std::process::Command::new("Xvfb")
            .args(["-displayfd", "1", "-nolisten", "tcp", "-screen", "0", "640x480x24"])
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::null())
            .spawn()
        else {
            eprintln!("no Xvfb here: the approval's buttons are not built (skipped)");
            return;
        };
        // Xvfb says its display number once it is ready
        let mut number = String::new();
        let _ = std::io::BufRead::read_line(&mut std::io::BufReader::new(xvfb.stdout.take().unwrap()), &mut number);
        let scratch = std::env::temp_dir().join(format!("kalango-cast-app-{}-gtk", std::process::id()));
        std::fs::create_dir_all(&scratch).unwrap();
        let out = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "app::tests::allow_now_is_off_until_armed", "--nocapture", "--test-threads=1"])
            .env_clear()
            .env("KALANGO_CAST_GTK_CHILD", "1")
            .env("PATH", "/usr/bin:/bin")
            .env("HOME", &scratch)
            .env("XDG_CACHE_HOME", &scratch)
            .env("DISPLAY", format!(":{}", number.trim()))
            .env("GDK_BACKEND", "x11")
            .env("GSK_RENDERER", "cairo")
            .env("GTK_A11Y", "none")
            .env("LANG", "C.UTF-8")
            .output()
            .unwrap();
        let _ = (xvfb.kill(), xvfb.wait());
        let _ = std::fs::remove_dir_all(&scratch);
        let text = format!("{}{}", String::from_utf8_lossy(&out.stdout), String::from_utf8_lossy(&out.stderr));
        assert!(out.status.success() && text.contains("ARMED AFTER"), "{text}");
    }

    /// The child's side: the buttons built on the private display.
    fn arming_on_a_display() {
        gtk::init().expect("the private display");
        let (deny, allow) = approval_buttons();
        assert!(deny.is_sensitive(), "Deny works at once");
        assert!(!allow.is_sensitive(), "Allow now is off when it shows");
        let shown = Instant::now();
        arm(&allow, false);
        let ctx = glib::MainContext::default();
        while !allow.is_sensitive() && shown.elapsed() < ARMING * 4 {
            ctx.iteration(false);
            std::thread::sleep(Duration::from_millis(5));
        }
        assert!(allow.is_sensitive(), "armed");
        assert!(shown.elapsed() >= ARMING, "not before the arming moment: {:?}", shown.elapsed());
        println!("ARMED AFTER {:?}", shown.elapsed());
    }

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

    /// The start's folder: the default one is made when missing; another missing one is refused, never made; one that
    /// is not the person's is refused.
    #[test]
    fn the_folder_is_made_only_when_it_is_the_default() {
        let base = std::env::temp_dir().join(format!("kalango-cast-app-{}-ready", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let videos = base.join("Videos");
        assert!(ready_folder(&videos, false).is_err(), "not the default: not made");
        assert!(!videos.exists());
        assert!(ready_folder(&videos, true).is_ok(), "the default: made");
        assert!(videos.is_dir());
        assert!(ready_folder(std::path::Path::new("/tmp"), true).is_err(), "/tmp is the root's");
        let _ = std::fs::remove_dir_all(&base);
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
}
