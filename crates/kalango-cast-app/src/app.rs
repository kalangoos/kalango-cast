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
use crate::model::{
    format_timer, Asked, CaptureState, DaemonState, DialogKeys, Effect, Model, Msg, Phase, Profile, RequestFacts, Scope, SourceList, StartConfig,
};
use crate::motion::{self, Spring};
use crate::panic_key::{Next, Stage};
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
    /// The programs' sounds the recordings take, under the Mixer's channels.
    pub(crate) app_sounds_box: gtk::Box,
    /// How the "Add source" dialog lists the programs playing sound (set when the App is wired).
    pub(crate) list_apps: crate::add_source::ListApps,
    /// What the recording service is when it is not running (the Add source dialog says it of an empty list).
    pub(crate) service_down: Rc<RefCell<Option<String>>>,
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
    /// "Saved": its file shown in the folder; the panic's banner: to Settings; "×": the banner put away.
    pub(crate) banner_open: gtk::Button,
    pub(crate) banner_settings: gtk::Button,
    pub(crate) banner_close: gtk::Button,
    /// The other banners there at the same time (each with its own "×" when it can be put away).
    pub(crate) banner_more: gtk::Box,
    /// The banner's alert icon and its check (a result that went well).
    pub(crate) banner_icons: [gtk::DrawingArea; 2],
    pub(crate) profile_btns: Vec<(Profile, gtk::ToggleButton)>,
    /// The collection's scenes (rebuilt from `scenes`), its "+", and the collection's and transition's choices.
    pub(crate) scene_list: gtk::Box,
    /// The same scenes as chips, in the strip that takes the column's place in a narrow window.
    pub(crate) scene_chips: gtk::Box,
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
    pub(crate) phone_ask: async_channel::Receiver<crate::phone::Ask>,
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
    /// Under each Mixer row, while a recording runs: whether that recording captures it (from `record.status`; the
    /// switch above is the choice for the next recording).
    pub(crate) desktop_now: gtk::Label,
    pub(crate) mic_now: gtk::Label,
    /// The Audio page's line of what the recording in progress captures.
    pub(crate) audio_now: gtk::Label,
    /// The recording indicator in the window's own header, on every page: a red dot, what records and for how long.
    pub(crate) header_rec: gtk::Box,
    pub(crate) header_rec_label: gtk::Label,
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
    /// The replay card's button and line (F9 presses the button).
    pub(crate) replay: crate::iso::ReplayControls,
    pub(crate) file_label: gtk::Label,
    /// Whether the click being handled comes from the person's own press of Record (or its shortcut): what says a start
    /// is theirs.
    pub(crate) hand: crate::control::Hand,
    /// The Control page's list of the programs allowed for longer.
    pub(crate) grants: crate::control::GrantsPanel,
    /// The Streaming page's "Go live" and its line (Ctrl+Shift+L presses it from anywhere in the window).
    pub(crate) live: crate::broadcast::LiveControls,
    /// The Mixer's "Mute" of the computer's sound and of the microphone while a recording takes them.
    pub(crate) mute_now: [gtk::ToggleButton; 2],
}

/// Whether a scene picked while recording goes on the air at once: with studio mode off, unless it is on the air
/// already or a switch is under way (then it is only picked).
fn switches_at_once(studio_mode: bool, on_air: Option<usize>, pending: Option<usize>, picked: usize) -> bool {
    !studio_mode && on_air != Some(picked) && pending.is_none()
}

struct UiState {
    selected: Option<SourceKey>,
    rendered_sources: Option<SourceList>,
    /// The programs' sounds as last drawn under the Mixer (and whether they could be let go then).
    rendered_app_sounds: Option<(Vec<cast_capture::AppSound>, bool)>,
    /// The rows' keys the recording had lost when the list was last drawn (a row says it is lost).
    rendered_lost: Vec<String>,
    last_config: Option<StartConfig>,
    /// The start's folder may be created (it is the default Videos folder): done off the GTK thread, before the start.
    last_folder_create: bool,
    /// The list of the programs allowed for longer, as drawn (its version).
    grants_drawn: Option<u64>,
    dialog: Option<gtk::Window>,
    /// The request the open dialog shows, and whether as our own (a different one, or the same one known to be
    /// ours only now, means a new dialog: its words say who asks).
    dialog_request: Option<(String, bool)>,
    dialog_countdown: Option<gtk::Label>,
    /// The open dialog's "Deny" and "Allow" (see [`allow_widget`]).
    dialog_buttons: Option<(gtk::Button, allow_now::AllowNow)>,
    /// Its "Deny and do not ask again" (another program's request only).
    dialog_deny_block: Option<allow_now::AllowNow>,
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
    /// The Mixer's mute buttons are being set by the window (their toggling then asks nothing).
    syncing_mutes: bool,
    /// The last press of the panic key, what the banner said of it, and whether its mute is about to be asked again.
    panic: crate::panic_key::PanicKey,
    /// The Mixer's Mute of the microphone was pressed, not answered yet.
    mic_mute_asked: bool,
    /// The panic key was pressed with nothing recording: the next recording starts with no sound.
    panicked: bool,
    /// The panic key was pressed, and the person has not put a scene on the air or a sound back in this window since: a
    /// phone changes no scene meanwhile.
    panic_holds: bool,
    panic_said: Option<String>,
    /// What the first banner's "×" puts away; the banners shown under it.
    banner_close: Option<BannerClose>,
    banners_more: Vec<Banner>,
    /// What the banner says of the screens hidden.
    private_said: Option<String>,
    mute_again: bool,
    /// What the banner says in the Streaming page's place (going live by its key, from another page).
    live_said: Option<String>,
    /// How many recordings this window has started: which one runs (what was approved in one is never done in another).
    recording_no: u64,
    /// The scenes' names as the recording started with them, in the order of `scene_index`.
    scene_names: Vec<String>,
    scene_index: Vec<Result<usize, String>>,
    /// What the scene rows show now: they are made again only when it changes (F12: made again at every status, once a
    /// second while recording, each time a few hundred kB more).
    scene_rows: Option<SceneRows>,
}

/// What the scene rows show: the names, the layers of the thumbnails, why each is left out, which is on the air and
/// next, the one selected, the safe one, whether scenes are recorded, and the profile.
type SceneRows =
    (Vec<String>, Vec<Vec<crate::scenes::SceneLayer>>, Vec<Option<String>>, Option<usize>, Option<usize>, usize, Option<String>, bool, Profile);

struct App {
    model: RefCell<Model>,
    w: Widgets,
    st: RefCell<UiState>,
    /// The window's questions about the phones (one at a time).
    phone_questions: crate::phone::Questions,
    anim: RefCell<Anim>,
    animating: Cell<bool>,
    tx: Sender<Msg>,
    link: EventLink,
    socket: PathBuf,
    service: Arc<Mutex<Option<Service>>>,
    /// The window's decisions about its service: when to start it (again, with backoff), the stop by force of a frozen
    /// one (no other is started meanwhile), and none at all once the window quits.
    lifecycle: RefCell<daemon::Lifecycle>,
    /// The window quits (set before its service is taken to be stopped): a start already under way off the GTK thread
    /// sees it, starts nothing, or stops what it started.
    quitting: Arc<AtomicBool>,
    /// Closing: the recording and the service are being finished off the GTK thread.
    closing: Cell<bool>,
    /// That is done: the window may really close.
    closed: Cell<bool>,
    secret: client::Credential,
    sources_busy: Arc<AtomicBool>,
    status_busy: Arc<AtomicBool>,
    /// A `preview.status` is under way (the editor's background blur's time).
    blur_busy: Arc<AtomicBool>,
    /// The seconds counted (things asked every other second).
    tick: Cell<u64>,
    /// The preview asked for again once the scene's changes rest (see [`App::preview_follows_soon`]).
    preview_timer: RefCell<Option<glib::SourceId>>,
    /// When the status may be asked next (later and later while the service does not answer).
    next_status: Cell<Instant>,
    /// Enter allows on the open dialog (our own start, once "Allow" can be pressed: see [`apply_keys`]).
    dialog_enter: Rc<Cell<bool>>,
}

/// How long the window waits for the service to start a recording (its `deadline_ms`: past it the service never starts
/// it).
const START_WAIT: Duration = Duration::from_secs(40);

/// How long the scene's changes rest before the preview is asked for again.
const PREVIEW_AFTER: Duration = Duration::from_millis(250);

fn label(text: &str, classes: &[&str]) -> gtk::Label {
    gtk::Label::builder()
        .label(text)
        .halign(gtk::Align::Start)
        .hexpand(true)
        .xalign(0.0)
        .wrap(true)
        .attributes(&crate::ui::widgets::no_hyphens())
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
        std::fs::create_dir_all(dir).map_err(|e| {
            trf("The folder {dir} cannot be used: {why}", &[("dir", dir.display().to_string()), ("why", cast_core::text::humane(&e.to_string()))])
        })?;
    }
    check_folder(dir)
}

/// Whether the folder exists and is the person's own (the engine refuses anything else), with the reason if not.
pub fn check_folder(dir: &std::path::Path) -> Result<(), String> {
    use std::os::unix::fs::MetadataExt;
    let meta = std::fs::metadata(dir).map_err(|e| {
        trf("The folder {dir} cannot be used: {why}", &[("dir", dir.display().to_string()), ("why", cast_core::text::humane(&e.to_string()))])
    })?;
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
    end_now(app.run())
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

/// Ends the process once the app is done (its window closed, the service it started stopped), without the libraries'
/// exit handlers: the NVIDIA driver's (loaded by the encoder probe) waits for its threads, which wait with deadlines on
/// the wall clock, so a clock stepped back while one waits holds the end that long (round 33: under the critic's clock
/// shifted 8 days ahead, only the process's view, the app never ended after its window closed; a shift of 25 s or 60 s
/// held it that long). What the process wrote is flushed first (a phone just revoked too: nothing waits for the threads
/// that write); the kernel frees the rest.
pub(crate) fn end_now(code: glib::ExitCode) -> ! {
    use std::io::Write;
    crate::phone::keep_before_end();
    let _ = std::io::stdout().flush();
    let _ = std::io::stderr().flush();
    // SAFETY: fflush(NULL) flushes C's open streams; _exit ends the process at once (no handler runs after it)
    unsafe {
        libc::fflush(std::ptr::null_mut());
        libc::_exit(code.value())
    }
}

/// The window's style sheet: the sibling apps' sheet and the Studio's; of the first window's sheet only the consent
/// dialog's rules stay.
pub(crate) fn stylesheet(light: bool) -> String {
    let dialog_rules: String = style::CSS.lines().filter(|l| l.contains("cast-dialog")).collect::<Vec<_>>().join("\n");
    format!(
        "{}\n{}\n{}\n{}\n{}\n{}\n{}\n{}\n{}\n{}\n{}\n{}\n{}\n{}\n{}\n{}\n{}\n{}\n{}\n{}\n{}",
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
        crate::broadcast::CSS,
        crate::scene_editor::CSS,
        crate::add_source::CSS,
        crate::files::CSS,
        crate::colour::CSS,
        dialog_rules,
        crate::settings::CSS,
        crate::after_director::CSS,
        crate::ask::CSS,
        crate::privacy::CSS
    )
}

fn build(application: &gtk::Application) {
    // the theme first: dark unless the person chose light or the system's in Ajustes (KALANGO_CAST_TEMA for captures);
    // the sheet is made again when that choice, or the system's when it is followed, changes
    if let Some(display) = gdk::Display::default() {
        crate::settings::install_theme(&display, stylesheet);
    }

    let (tx, rx) = async_channel::unbounded::<Msg>();
    let Some(socket) = client::default_socket() else {
        crate::say!("kalango-cast-app: {}", tr("The session's runtime folder (XDG_RUNTIME_DIR) is not set"));
        application.quit();
        return;
    };
    // the event connection waits until the service is known, then registers at once with its secret
    let secret = client::Credential::for_window();
    // every call of the window, from any part of it, checks that the other end is the service it found or started (and
    // with none, talks to nobody)
    client::install(&secret);
    let link = client::spawn_events(socket.clone(), tx.clone(), secret.clone());
    // the sound meters ask through the window's messages
    crate::levels::connect(tx.clone());
    let w = crate::studio::build_widgets(application);
    let app = Rc::new(App {
        model: RefCell::new(Model { profile: crate::first_use::saved_profile().unwrap_or(Profile::Work), ..Model::default() }),
        w,
        phone_questions: crate::phone::Questions::default(),
        st: RefCell::new(UiState {
            selected: None,
            rendered_sources: None,
            rendered_app_sounds: None,
            rendered_lost: Vec::new(),
            last_config: None,
            last_folder_create: false,
            grants_drawn: None,
            dialog: None,
            dialog_request: None,
            dialog_countdown: None,
            dialog_buttons: None,
            dialog_deny_block: None,
            rebuilding: false,
            filling_transitions: false,
            on_air: None,
            next_scene: None,
            pending_switch: None,
            preview_after_picture: false,
            syncing_mutes: false,
            panic: Default::default(),
            mic_mute_asked: false,
            panicked: false,
            panic_holds: false,
            panic_said: None,
            banner_close: None,
            banners_more: Vec::new(),
            private_said: None,
            mute_again: false,
            live_said: None,
            recording_no: 0,
            scene_names: Vec::new(),
            scene_index: Vec::new(),
            scene_rows: None,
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
        lifecycle: RefCell::new(daemon::Lifecycle::default()),
        quitting: Arc::new(AtomicBool::new(false)),
        closing: Cell::new(false),
        closed: Cell::new(false),
        dialog_enter: Rc::new(Cell::new(false)),
        secret,
        sources_busy: Arc::new(AtomicBool::new(false)),
        status_busy: Arc::new(AtomicBool::new(false)),
        blur_busy: Arc::new(AtomicBool::new(false)),
        tick: Cell::new(0),
        preview_timer: RefCell::new(None),
        next_status: Cell::new(Instant::now()),
    });
    app.wire();
    app.wire_captions();
    app.wire_scene_hooks();
    app.wire_privacy();
    app.wire_ask();
    if let Some(note) = app.w.scenes_note.clone() {
        eprintln!("kalango-cast-app: {note}");
        app.model.borrow_mut().notice = Some(note);
    }
    app.render();
    app.start_service();
    {
        let app = app.clone();
        glib::spawn_future_local(async move {
            // whatever has arrived is taken together and drawn once: a burst of messages (a program flooding the
            // service with requests) costs one redraw, and the window keeps answering the person
            while let Ok(first) = rx.recv().await {
                let mut batch = vec![first];
                while batch.len() < MAX_BATCH {
                    match rx.try_recv() {
                        Ok(m) => batch.push(m),
                        Err(_) => break,
                    }
                }
                app.dispatch_all(batch);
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

/// The most messages taken together before the window draws (a burst is drawn in steps, never all at the end).
const MAX_BATCH: usize = 512;

impl App {
    /// The captions burned into the video: the pictures drawn again go to the engine (`scene.picture`, with the secret
    /// of the daemon this app spawned: it reads them again and shows them from its next frame); the editor says again
    /// why a captions layer shows nothing when the captions are turned on or off.
    fn wire_captions(self: &Rc<Self>) {
        let (socket, cred) = (self.socket.clone(), self.secret.clone());
        crate::caption_layer::set_notify(move |paths| {
            // only the daemon this app spawned (it holds its secret) shows them
            if cred.trust().secret.is_none() {
                return;
            }
            let (socket, cred) = (socket.clone(), cred.clone());
            let _ = std::thread::Builder::new().name("cast-captions".into()).spawn(move || {
                // (each call reads the files as they are then: two calls crossing show the newest either way; the secret
                // goes only to the daemon it belongs to)
                if let Err(e) = client::call_with(&socket, "scene.picture", json!({"paths": paths}), &cred, Duration::from_secs(3)) {
                    eprintln!("{}: {}", tr("Live captions"), e.message());
                }
            });
        });
        let editor = self.w.scene_editor.clone();
        crate::caption_layer::on_state(move || editor.refresh());
        // the style of the scenes' captions layers is the one the Captions page shows
        if let Some(st) = self.w.scene_editor.first_caption_style() {
            crate::caption_layer::show_style(st);
        }
        // each caption in the live's captions track, while a live is on (only the daemon this app spawned takes it)
        let (socket, cred) = (self.socket.clone(), self.secret.clone());
        crate::captions::set_live_sender(move |text, top, spoken| {
            if cred.trust().secret.is_none() {
                return;
            }
            let (socket, cred) = (socket.clone(), cred.clone());
            let _ = std::thread::Builder::new().name("cast-live-caption".into()).spawn(move || {
                // (no live on: nothing to do; anything else is said on the error output)
                if let Err(e) =
                    client::call_with(&socket, "live.caption", json!({"text": text, "top": top, "spoken": spoken}), &cred, Duration::from_secs(3))
                {
                    if !e.message().contains(tr("The live is not on")) && !e.message().contains(tr("No recording is running")) {
                        eprintln!("{}: {}", tr("Live captions"), e.message());
                    }
                }
            });
        });
    }

    /// The ways of the Captions page and the Director to the scenes and the clips: the captions burned into the video are
    /// the scenes' captions layers (changed like the editor's changes: saved, and the Studio and a preview follow); the
    /// Director proposes switching to a scene named aloud (the Studio's switch does it once approved) and saves a clip
    /// the replay card shows as its own.
    fn wire_scene_hooks(self: &Rc<Self>) {
        let (read, edit) = (Rc::downgrade(self), Rc::downgrade(self));
        crate::captions::set_scene_edit(crate::captions::SceneEdit {
            read: Box::new(move || {
                let app = read.upgrade()?;
                let why = (!app.model.borrow().can_configure())
                    .then(|| tr("While recording the scenes stay as they are: the captions' look changes for the next recording.").to_string());
                Some((app.with_collection(|c| c.clone()), why))
            }),
            edit: Box::new(move |f: &mut dyn FnMut(&mut crate::scenes::Collection) -> bool| {
                let app = edit.upgrade().ok_or_else(|| tr("The Studio is not there.").to_string())?;
                if !app.model.borrow().can_configure() {
                    return Err(tr("While recording the scenes stay as they are: the captions' look changes for the next recording.").to_string());
                }
                let changed = app.with_collection(|c| f(c));
                if changed {
                    app.w.scene_editor.refresh();
                    app.render_scenes();
                    app.preview_follows_soon();
                }
                Ok(changed)
            }),
        });
        let (scenes, switch) = (Rc::downgrade(self), Rc::downgrade(self));
        crate::director::set_scene_hooks(crate::director::SceneHooks {
            scenes: Box::new(move || scenes.upgrade()?.recorded_scenes()),
            switch: Box::new(move |ask: &crate::director::SceneAsk| {
                let app = switch.upgrade().ok_or_else(|| tr("The Studio is not there.").to_string())?;
                // the very scene the person approved, in the very recording it was proposed in
                let i = ask.place_in(app.recorded_scenes().as_ref())?;
                // as the Studio's switch: the scene picked to go next, put on the air with the collection's transition
                app.st.borrow_mut().next_scene = Some(i);
                app.switch_to_next();
                if app.st.borrow().pending_switch == Some(i) {
                    Ok(())
                } else {
                    Err(app.model.borrow().notice.clone().unwrap_or_else(|| tr("The scene could not go on the air.").to_string()))
                }
            }),
        });
        let (busy, answered) = (Rc::downgrade(self), Rc::downgrade(self));
        crate::director::set_clip_hooks(crate::director::ClipHooks {
            busy: Box::new(move || busy.upgrade().is_some_and(|a| a.model.borrow().clip_asking)),
            answered: Box::new(move |answer| {
                if let Some(app) = answered.upgrade() {
                    app.dispatch(Msg::ClipAnswered(answer));
                }
            }),
        });
    }

    /// What is hidden of the screens ([`crate::privacy`]): its way to the service, the banner and the windows open.
    fn wire_privacy(self: &Rc<Self>) {
        let (link, say, windows) = (self.link.clone(), Rc::downgrade(self), Rc::downgrade(self));
        crate::privacy::set_hooks(crate::privacy::Hooks {
            send: Box::new(move |method, params| link.privacy(method, params)),
            say: Box::new(move |text| {
                let Some(app) = say.upgrade() else { return };
                let old = std::mem::replace(&mut app.st.borrow_mut().private_said, text.clone());
                {
                    let mut m = app.model.borrow_mut();
                    if text.is_some() || m.notice == old {
                        m.notice = text;
                    }
                }
                app.render();
            }),
            windows: Box::new(move || {
                let Some(app) = windows.upgrade() else { return Vec::new() };
                let all = app.model.borrow().sources.windows.iter().map(|w| (w.app_id.clone(), w.title.clone())).collect();
                all
            }),
        });
    }

    /// "Search or ask the Director" ([`crate::ask`]): what can be done now, and doing it as the Studio's own buttons do.
    fn wire_ask(self: &Rc<Self>) {
        let (acts, run) = (Rc::downgrade(self), Rc::downgrade(self));
        crate::ask::set_hooks(crate::ask::Hooks {
            acts: Box::new(move || acts.upgrade().map(|app| app.can_ask()).unwrap_or_default()),
            why_not: {
                let me = Rc::downgrade(self);
                Box::new(move |act| me.upgrade().and_then(|app| app.why_not(act)))
            },
            run: Box::new(move |act| run.upgrade().ok_or_else(|| tr("The Studio is not there.").to_string())?.do_asked(act)),
        });
    }

    /// Why an act of the search box is not there now (None: nothing to say of it).
    fn why_not(&self, act: &crate::ask::Act) -> Option<String> {
        use crate::ask::Act;
        let m = self.model.borrow();
        let paused = self.w.pause_btn.has_css_class("paused");
        let said = match act {
            Act::Mark | Act::Clip | Act::Pause | Act::Resume if !m.is_recording() => {
                tr("Nothing is being recorded now: this is done during a recording.")
            }
            Act::Clip if m.stats.width > 0 && !m.has_replay() => {
                tr("This recording has no replay buffer: turn it on in Performance before recording.")
            }
            Act::Resume if !paused => tr("The recording is not paused."),
            Act::Pause if paused => tr("The recording is already paused."),
            _ => return None,
        };
        Some(said.to_string())
    }

    /// What can be asked now in the search box.
    fn can_ask(&self) -> Vec<crate::ask::Act> {
        use crate::ask::Act;
        let w = &self.w;
        let mut out = Vec::new();
        let recording = self.model.borrow().is_recording();
        if let Some(list) = self.recorded_scenes() {
            for (place, (name, can)) in list.scenes.into_iter().enumerate() {
                if can && list.on_air != Some(place) {
                    out.push(Act::Scene(crate::director::SceneAsk { recording: list.recording, place, name }));
                }
            }
        } else if self.model.borrow().can_configure() {
            let names = self.with_collection(|c| c.scenes.iter().map(|s| s.name.clone()).collect::<Vec<_>>());
            out.extend(names.into_iter().enumerate().map(|(i, n)| Act::PickScene(i, n)));
        }
        if recording {
            let no = self.st.borrow().recording_no;
            for (i, b) in w.mute_now.iter().enumerate() {
                if b.get_visible() {
                    out.push(Act::Mute { recording: no, mic: i == 1, on: !b.is_active() });
                }
            }
        } else if w.mic_switch.is_sensitive() && self.model.borrow().can_configure() {
            out.push(Act::Mic(!w.mic_switch.is_active()));
        }
        if w.flag_btn.is_sensitive() {
            out.push(Act::Mark);
            if w.replay.button.is_visible() && w.replay.button.is_sensitive() {
                out.push(Act::Clip);
            }
        }
        if w.pause_btn.is_sensitive() && !w.pause_btn.has_css_class("paused") {
            out.push(Act::Pause);
        }
        // (paused: going on is asked by the same button)
        if w.pause_btn.is_sensitive() && w.pause_btn.has_css_class("paused") {
            out.push(Act::Resume);
        }
        out.push(Act::Hide(!crate::privacy::hidden_now()));
        out.push(Act::Folder);
        out.extend(crate::studio::Section::RAIL.into_iter().chain([crate::studio::Section::Settings]).map(Act::Page));
        out
    }

    /// Does what was asked in the search box, if it can still be done: in the recording it was asked for, and as the
    /// Studio's own button or row does it. What to say of it (nothing: it shows).
    fn do_asked(self: &Rc<Self>, act: &crate::ask::Act) -> Result<String, String> {
        use crate::ask::Act;
        let gone = || tr("It cannot be done any more.").to_string();
        let w = &self.w;
        let press = |b: &gtk::Button| {
            if !b.is_sensitive() {
                return Err(gone());
            }
            b.emit_clicked();
            Ok(())
        };
        let said = |t: &str| Ok(t.to_string());
        match act {
            // (a scene, a mute while recording, starting the microphone again… are looked at anew, never as they were listed)
            _ if !self.can_ask().contains(act) => Err(gone()),
            Act::Page(_) => Err(gone()),
            Act::Scene(ask) => crate::director::switch_scene(ask).map(|()| String::new()),
            Act::PickScene(i, _) => {
                self.on_scene_clicked(*i);
                Ok(String::new())
            }
            Act::Mute { mic, on, .. } => {
                w.mute_now[usize::from(*mic)].set_active(*on);
                Ok(String::new())
            }
            Act::Mic(on) => {
                w.mic_switch.set_active(*on);
                said(if *on { tr("The next recording takes the microphone.") } else { tr("The next recording does not take the microphone.") })
            }
            Act::Mark => press(&w.flag_btn).and_then(|()| said(tr("Marked."))),
            // (the Studio's banner says how it went: nothing here that the next banner would cover)
            Act::Clip => press(&w.replay.button).map(|()| String::new()),
            Act::Pause | Act::Resume => press(&w.pause_btn).map(|()| String::new()),
            Act::Hide(on) => crate::privacy::hide_now(*on).map(|()| String::new()),
            Act::Folder => {
                let dir = w.out_folder.borrow().clone();
                crate::dialogs::reveal(w.window.upcast_ref(), crate::dialogs::Reveal::Folder(dir));
                Ok(String::new())
            }
        }
    }

    /// The background blur's time per mask in the scene editor's preview (it shows it on the filter's card), asked
    /// every other second while the editor shows the preview with a blur in it.
    fn poll_preview_blur(self: &Rc<Self>) {
        let showing = self.model.borrow().preview == crate::model::PreviewPhase::On;
        if !showing || !self.w.scene_editor.is_watching() || !self.w.scene_editor.blurs() || self.blur_busy.swap(true, Ordering::AcqRel) {
            return;
        }
        if self.secret.trust().secret.is_none() {
            self.blur_busy.store(false, Ordering::Release);
            return;
        }
        let (socket, busy, cred) = (self.socket.clone(), self.blur_busy.clone(), self.secret.clone());
        let (tx, rx) = async_channel::bounded::<serde_json::Value>(1);
        let _ = std::thread::Builder::new().name("cast-preview-status".into()).spawn(move || {
            let v = client::call_with(&socket, "preview.status", json!({}), &cred, Duration::from_secs(3)).unwrap_or_default();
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
        // the programs allowed for longer, asked of the service whenever the Control page shows them
        let app = self.clone();
        self.w.grants.root.connect_map(move |_| app.dispatch(Msg::GrantsWanted));
        let app = self.clone();
        self.w.banner_dismiss.connect_clicked(move |_| app.dispatch(Msg::BannerAction(Instant::now())));
        let app = self.clone();
        self.w.banner_close.connect_clicked(move |_| {
            let close = app.st.borrow().banner_close;
            if let Some(msg) = close.and_then(|c| c.msg()) {
                app.dispatch(msg);
            }
        });
        let app = self.clone();
        self.w.banner_open.connect_clicked(move |_| {
            let path = app.model.borrow().saved_path.clone();
            if let Some(p) = path {
                crate::dialogs::reveal(app.w.window.upcast_ref(), crate::dialogs::Reveal::FileIn(p.into()));
            }
        });
        let app = self.clone();
        self.w.banner_settings.connect_clicked(move |_| {
            if let Some(stack) = app.w.window.child().and_then(|c| find_stack(&c)) {
                stack.set_visible_child_name(crate::studio::Section::Settings.key());
            }
        });
        let app = self.clone();
        self.w.banner_relink.connect_clicked(move |_| {
            if let Err(e) = app.link.relink() {
                app.dispatch(Msg::Relinked(Err(e)));
            }
        });
        // the replay card's button (F9 presses it too): the model asks, and says what the service says of the clip
        let app = self.clone();
        self.w.replay.button.connect_clicked(move |_| app.dispatch(Msg::ClipAsked));
        self.wire_panic_and_mutes();
        for (p, b) in &self.w.profile_btns {
            let (app, p) = (self.clone(), *p);
            b.connect_toggled(move |b| {
                if b.is_active() {
                    app.dispatch(Msg::SelectProfile(p));
                }
            });
        }
        // the Custom profile keeps the sounds the person leaves on the Studio's switches (for the next time)
        for (sw, desktop) in [(&self.w.desktop_switch, true), (&self.w.mic_switch, false)] {
            let app = self.clone();
            sw.connect_active_notify(move |s| {
                let custom = app.model.try_borrow().is_ok_and(|m| m.profile == Profile::Custom && m.can_configure());
                if custom {
                    let on = s.is_active();
                    crate::settings::change(|p| if desktop { p.custom.desktop_audio = on } else { p.custom.mic = on });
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
        // obs-websocket: what only the studio can do (start and stop through the Record flow, resume on the
        // registered connection, the scenes = the profiles)
        {
            let app = self.clone();
            let rx = self.w.obs_ask.clone();
            glib::spawn_future_local(async move {
                while let Ok(ask) = rx.recv().await {
                    use crate::obsws::code;
                    // the program that asked has left (or stopped waiting) meanwhile: nothing is done for it
                    if ask.withdrawn() {
                        continue;
                    }
                    let (recording, paused) = {
                        let m = app.model.borrow();
                        // (paused as the service said when the request came: the window learns of a pause a moment later)
                        (m.is_recording(), ask.paused.unwrap_or(m.stats.paused))
                    };
                    // capturing (again) is the person's decision: a program on obs-websocket never takes it alone
                    if let Some(detail) = crate::obsws::asks_person(&ask.action, recording, paused) {
                        let starting = !recording;
                        let q = crate::dialogs::Question {
                            title: if starting { tr("Start recording?") } else { tr("Resume the recording?") },
                            detail,
                            no: if starting { tr("Don't record") } else { tr("Keep paused") },
                            yes: if starting { tr("Record") } else { tr("Resume") },
                        };
                        // the program leaves while the question is open: the question goes, and nothing is done
                        let over = gtk::gio::Cancellable::new();
                        let (o2, left) = (over.clone(), ask.withdrawn.clone());
                        glib::timeout_add_local(Duration::from_millis(250), move || {
                            if left.load(Ordering::Acquire) {
                                o2.cancel();
                            }
                            if o2.is_cancelled() {
                                glib::ControlFlow::Break
                            } else {
                                glib::ControlFlow::Continue
                            }
                        });
                        let yes = crate::dialogs::ask(app.w.window.upcast_ref(), q, &over).await;
                        over.cancel();
                        if ask.withdrawn() {
                            app.model.borrow_mut().notice =
                                Some(tr("The program connected by obs-websocket that asked has disconnected: nothing was done.").into());
                            app.render();
                            continue;
                        }
                        // decided again now: the recording may have started, resumed or ended while the dialog was open
                        let paused_now = if starting { None } else { engine_paused().await };
                        let decided = crate::obsws::decide(yes, starting, &app.model.borrow(), paused_now);
                        let answer = match decided {
                            // answered once the start is decided (the service's approval comes after this yes)
                            Ok(crate::obsws::AfterYes::Start) => match app.obs_answer(crate::obsws::Action::StartRecord) {
                                Ok(_) => app.start_outcome().await,
                                Err(e) => Err(e),
                            },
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
        // the phone's control page: pairing, and starting (or resuming) a recording, are the person's yes here, always; stop,
        // mark and the scenes as the Studio's own buttons. Each request is answered on its own: a question open in the
        // window never holds a Stop or the status back
        {
            let app = self.clone();
            let rx = self.w.phone_ask.clone();
            glib::spawn_future_local(async move {
                while let Ok(ask) = rx.recv().await {
                    let app = app.clone();
                    glib::spawn_future_local(async move {
                        match ask {
                            crate::phone::Ask::Pair { name, ip, still, reply } => {
                                let detail = trf(
                                    "\"{name}\" ({ip}, on the local network) typed the pairing code and wants to control Kalango Cast: record, stop, mark and switch scenes. Starting a recording from it will still ask you here.",
                                    &[("name", cast_core::text::escape_unsafe(&name)), ("ip", ip.to_string())],
                                );
                                let yes = app.phone_question(None, tr("Pair this phone?"), &detail, [tr("Don't pair"), tr("Pair")], &still).await;
                                let _ = reply.send(yes == Ok(true));
                            }
                            crate::phone::Ask::Act { id, device, action, still, reply } => {
                                let _ = reply.send(app.phone_answer(&id, &device, action, &still).await);
                            }
                        }
                    });
                }
            });
        }
        // going live: on the registered connection (the engine takes it from the app the person uses only); a governed
        // live keeps what the profile prefers (a game its frames, the others their sharpness)
        {
            let (link, rx, app) = (self.link.clone(), self.w.live_ask.clone(), self.clone());
            glib::spawn_future_local(async move {
                while let Ok(ask) = rx.recv().await {
                    let governor = ask.governor.map(|mut g| {
                        let gamer = app.model.borrow().profile == crate::model::Profile::Gamer;
                        g["keep"] = json!(if gamer { "smoothness" } else { "sharpness" });
                        g
                    });
                    if let Err(e) = link.live_start(ask.destinations, governor, ask.reply.clone()) {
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
            // the red dot: whatever records, ours or what the service itself says it records
            let recording = app.model.borrow().indicator().1;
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
        // closing: the window goes at once; a running recording is finished and the service the window started is
        // stopped off the GTK thread, and the app ends once that is done (bounded)
        let app = self.clone();
        self.w.window.connect_close_request(move |_| {
            if app.closed.get() {
                return glib::Propagation::Proceed;
            }
            app.shutdown();
            glib::Propagation::Stop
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
                glib::ControlFlow::Break
            });
        }
        // the profile's engine settings are the starting point of the two sound switches
        self.apply_profile_switches();
    }

    /// Closing: the window is hidden at once (never a frozen window); off the GTK thread, a running recording is
    /// finished (the service the window started finishes it as it stops: SIGTERM and SIGCONT, so even a frozen one
    /// does; one it did not start is asked with `record.stop`), the service is stopped, and then the window really
    /// closes (the app ends). Every wait there is bounded.
    fn shutdown(self: &Rc<Self>) {
        if self.closing.replace(true) {
            return;
        }
        // the scenes changed a moment ago are written before the window goes
        self.w.scene_saver.now();
        // no service is started from now on (the quit takes the window's own out of its hands while it finishes); one
        // being started off the GTK thread sees it before it takes the slot (so this either takes it below or it stops it)
        self.lifecycle.borrow_mut().quit();
        self.quitting.store(true, Ordering::SeqCst);
        self.w.window.set_visible(false);
        let recording = self.model.borrow().is_recording() || self.model.borrow().service_recording.is_some();
        let svc = self.service.lock().ok().and_then(|mut s| s.take());
        let forced = self.lifecycle.borrow_mut().take_forced();
        let socket = self.socket.clone();
        let (tx, rx) = async_channel::bounded::<()>(1);
        let _ = std::thread::Builder::new().name("cast-close".into()).spawn(move || {
            let ours = svc.as_ref().is_some_and(Service::started_by_app);
            if recording && !ours {
                let _ = client::call(&socket, "record.stop", json!({}), Duration::from_secs(15));
            }
            // (dropping a service stops it if the window started it: SIGTERM and SIGCONT, a bounded wait, then a kill)
            drop(forced);
            drop(svc);
            let _ = tx.send_blocking(());
        });
        let app = self.clone();
        glib::spawn_future_local(async move {
            let _ = rx.recv().await;
            app.closed.set(true);
            app.w.window.close();
        });
    }

    fn apply_profile_switches(&self) {
        let preset = self.model.borrow().profile.preset();
        self.w.desktop_switch.set_active(preset.desktop_audio);
        self.w.mic_switch.set_active(preset.mic);
        // the replay buffer as the person left it for this profile (kept), else the profile's own
        let replay = crate::performance::kept_replay(self.model.borrow().profile).unwrap_or(preset.replay);
        crate::performance::applying_profile(|| self.w.replay_check.set_active(replay));
    }

    /// Starts (or finds) the daemon without blocking the window.
    fn start_service(self: &Rc<Self>) {
        // (never while the window quits: its own service is finishing the file)
        if !self.lifecycle.borrow().may_start() {
            return;
        }
        self.dispatch_quiet_connecting();
        // a service found running is used only at the window's very first start; after that, only its own
        let adopt = self.lifecycle.borrow_mut().starting();
        let (tx, slot, socket, secret) = (self.tx.clone(), self.service.clone(), self.socket.clone(), self.secret.clone());
        let quitting = self.quitting.clone();
        let _ = std::thread::Builder::new().name("cast-service".into()).spawn(move || {
            // the event connection (already waiting) registers the moment this knows the daemon
            let msg = Service::bring_up(&socket, daemon::find_binary().as_deref(), adopt, &secret, &slot, &quitting);
            let _ = tx.send_blocking(msg);
        });
    }

    fn dispatch_quiet_connecting(&self) {
        self.model.borrow_mut().daemon = DaemonState::Connecting;
    }

    fn dispatch(self: &Rc<Self>, msg: Msg) {
        self.dispatch_all(vec![msg]);
    }

    /// Updates the model with every message, then draws once and runs what they asked for.
    fn dispatch_all(self: &Rc<Self>, msgs: Vec<Msg>) {
        let (mut daemon_ready, mut profile_changed, mut registered, mut listed) = (false, false, false, false);
        let mut effects = Vec::new();
        for msg in msgs {
            registered |= matches!(msg, Msg::HandlerRegistered);
            listed |= matches!(msg, Msg::GrantsListed(Ok(_)));
            if let Msg::Privacy(r) = &msg {
                crate::privacy::answered(r.clone());
                continue;
            }
            if let Msg::SceneSwitched(r) = &msg {
                let mut st = self.st.borrow_mut();
                let pending = st.pending_switch.take();
                if r.is_ok() {
                    st.on_air = pending;
                    st.next_scene = None;
                }
                st.panic.scene_answered(r);
            }
            if let Msg::Muted { muted, .. } = &msg {
                let mut st = self.st.borrow_mut();
                st.panic.sound_answered(muted);
                st.mic_mute_asked = false;
                // refused only until the service gets to the start (it is asked again): not a word of it
                if st.panic.is_held() && muted.is_err() {
                    continue;
                }
            }
            if matches!(&msg, Msg::Started { .. }) {
                self.st.borrow_mut().recording_no += 1;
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
            daemon_ready |= matches!(msg, Msg::DaemonReady);
            match &msg {
                Msg::DaemonReady => {
                    if self.lifecycle.borrow_mut().restarts.ready(Instant::now()) {
                        // the service is back: what the one that went away left unfinished is finished (looked at now;
                        // a file changed a moment ago is looked at again exactly when it has been still long enough)
                        crate::recovery::rescan();
                    }
                    let ours = self.service.lock().ok().is_some_and(|s| s.as_ref().is_some_and(Service::started_by_app));
                    self.model.borrow_mut().service_is_ours = ours;
                }
                // not there (a service the app did not start died too, or none was ever found): looked for again, and the
                // app's own started if none answers, with a growing wait
                Msg::DaemonUnavailable(_) => self.lifecycle.borrow_mut().restarts.failed(Instant::now()),
                _ => {}
            }
            // a profile the model refused (while recording) changes nothing: the switches stay as they are
            let before = matches!(msg, Msg::SelectProfile(_)).then(|| self.model.borrow().profile);
            effects.extend(self.model.borrow_mut().update(msg));
            profile_changed |= before.is_some_and(|b| b != self.model.borrow().profile);
        }
        // the service takes this window's word now: what is hidden of the screens, before anything else is asked
        if registered {
            crate::privacy::connected();
        }
        // what lets the meters read the sounds, now (they start or stop at once); the service there again: looked for
        crate::levels::set_allowed(self.model.borrow().levels_allowed());
        if registered {
            crate::levels::recheck();
            // what the service allows always: captions left on come on again only with it
            effects.push(Effect::ListGrants);
        }
        if listed {
            crate::captions::grants_known(&self.model.borrow().grants);
        }
        self.follow_panic();
        // what the Director proposed of a recording's scenes goes with it
        let recording = {
            let st = self.st.borrow();
            (self.model.borrow().is_recording() && !st.scene_index.is_empty()).then_some(st.recording_no)
        };
        crate::director::recording_is(recording);
        // a recording starting or running keeps its captions' pictures up to date (a preview's otherwise)
        crate::caption_layer::set_recording(!self.model.borrow().can_configure());
        if daemon_ready {
            self.refresh_sources();
        }
        if profile_changed {
            self.apply_profile_switches();
            // kept for the next time the window opens (the first use's choice too)
            crate::first_use::save_profile(self.model.borrow().profile);
        }
        self.render();
        for e in effects {
            self.run(e);
        }
    }

    fn run(self: &Rc<Self>, effect: Effect) {
        let (tx, socket) = (self.tx.clone(), self.socket.clone());
        match effect {
            Effect::SaveReplay => {
                let _ = std::thread::Builder::new().name("cast-replay".into()).spawn(move || {
                    let _ = tx.send_blocking(Msg::ClipAnswered(crate::iso::save_replay()));
                });
            }
            Effect::FollowClip { id, path } => {
                // the service's word from its status, if its event does not reach this window first (never the file)
                let _ = std::thread::Builder::new().name("cast-clip".into()).spawn(move || {
                    let msg = match crate::iso::wait_clip(id, &path) {
                        Some((at, said)) => Msg::ClipEnded { id, path: at, said },
                        None => Msg::ClipUnknown { id, path },
                    };
                    let _ = tx.send_blocking(msg);
                });
            }
            Effect::StartRecording | Effect::StartRecordingByHand | Effect::AskAgain(_) => {
                let Some(cfg) = self.st.borrow().last_config.clone() else { return };
                let mut params = cfg.to_params();
                // asking again for our held request names it (sent on the socket only): it never makes a new request
                if let Effect::AskAgain(id) = &effect {
                    params["request_id"] = json!(id);
                }
                // the person made this very start by hand (only such a start may use this window's "always"); any other
                // start, asked again or relayed, never says so
                if matches!(effect, Effect::StartRecordingByHand) {
                    params["by_hand"] = json!(true);
                }
                let create = self.st.borrow().last_folder_create;
                let _ = std::thread::Builder::new().name("cast-start".into()).spawn(move || {
                    // the folder is made and checked here, off the GTK thread (a slow or remote disk never freezes the window)
                    let dir = std::path::Path::new(&cfg.path).parent().map(std::path::Path::to_path_buf).unwrap_or_default();
                    if let Err(why) = ready_folder(&dir, create) {
                        let _ = tx.send_blocking(Msg::StartFailed { code: -32000, message: why, request_id: None, expires_in: None });
                        return;
                    }
                    let t0 = Instant::now();
                    // the service never starts it once this window stopped waiting (a service stopped and come back
                    // later used to start what the window had said failed): the deadline goes with it, and the answer
                    // is waited for a little past it, so what the service decides by then always arrives here
                    let mut params = params;
                    params["deadline_ms"] = json!(cast_core::clock::monotonic_ns() / 1_000_000 + START_WAIT.as_millis() as u64);
                    let answer = client::call(&socket, "record.start", params, START_WAIT + Duration::from_secs(5));
                    // (measured, not guessed: how long the engine took to start, when asked for)
                    if std::env::var_os("KALANGO_CASTD_TIMING").is_some() {
                        eprintln!("kalango-cast-app: timing record.start answered: {} ms", t0.elapsed().as_millis());
                    }
                    let msg = match answer {
                        Ok(status) => Msg::Started { at: Instant::now(), status },
                        Err(CallError::Rpc { code, message, request_id, expires_in, .. }) => {
                            Msg::StartFailed { code, message, request_id, expires_in }
                        }
                        Err(CallError::Transport(m)) => {
                            let _ = tx.send_blocking(Msg::DaemonUnavailable(m.clone()));
                            return;
                        }
                        // the service did not answer the start in time: said so (it is not taken for gone)
                        Err(CallError::Silent(m)) => {
                            let _ = tx.send_blocking(Msg::ServiceSilent { why: m.clone(), at: Instant::now() });
                            Msg::StartFailed { code: -32000, message: m, request_id: None, expires_in: None }
                        }
                        // another program at the socket: its answer (a request it made, labelled ours) is never read
                        Err(CallError::Impostor(m)) => Msg::Impostor(m),
                    };
                    let _ = tx.send_blocking(msg);
                });
            }
            Effect::AskLevels { mic, sound, ask } => {
                // the secret goes with it, only to the daemon it belongs to
                let cred = self.secret.clone();
                let _ = std::thread::Builder::new().name("cast-levels".into()).spawn(move || {
                    let params = json!({"mic": mic, "sound": sound, "ask": ask});
                    let answer = client::call_with(&socket, "levels.allow", params, &cred, Duration::from_secs(20));
                    let msg = match (answer, ask) {
                        (Ok(v), false) => Msg::LevelsChecked { mic, sound, allowed: v["allowed"] == true },
                        (Err(_), false) => Msg::LevelsChecked { mic, sound, allowed: false },
                        (Ok(v), true) if v["allowed"] == true => Msg::LevelsAllowed { scope: v["scope"].as_str().unwrap_or("once").to_string() },
                        (Ok(_), true) => {
                            Msg::LevelsFailed { code: -32000, message: tr("The meters were not allowed.").to_string(), request_id: None }
                        }
                        (Err(CallError::Rpc { code, message, request_id, .. }), true) => Msg::LevelsFailed { code, message, request_id },
                        (Err(e), true) => Msg::LevelsFailed { code: -32000, message: e.message(), request_id: None },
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
                let params = match self.preview_scene() {
                    Ok(Some((scene, formats))) => json!({"scene": scene, "cursor": cursor, "formats": formats}),
                    Ok(None) => json!({"source": serde_json::to_value(key.source()).unwrap_or(serde_json::Value::Null), "cursor": cursor}),
                    Err(message) => {
                        // a picture of the scene still being read (never on this thread): the preview comes once it is
                        self.st.borrow_mut().preview_after_picture = crate::layer_images::preparing();
                        let _ = tx.send_blocking(Msg::PreviewFailed { code: -32000, message, request_id: None });
                        return;
                    }
                };
                // the secret goes with it, only to the daemon it belongs to
                let cred = self.secret.clone();
                let _ = std::thread::Builder::new().name("cast-preview".into()).spawn(move || {
                    let msg = match client::call_with(&socket, "preview.start", params, &cred, Duration::from_secs(20)) {
                        Ok(v) => Msg::PreviewStarted { recording: v["recording"].as_bool().unwrap_or(false) },
                        Err(CallError::Rpc { code, message, request_id, .. }) => Msg::PreviewFailed { code, message, request_id },
                        Err(e @ (CallError::Transport(_) | CallError::Silent(_) | CallError::Impostor(_))) => {
                            Msg::PreviewFailed { code: -32000, message: e.message(), request_id: None }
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
            Effect::ApproveFor(token, scope) => {
                if let Err(e) = self.link.approve_for(&token, scope) {
                    let _ = tx.send_blocking(Msg::ApproveFailed(e));
                }
            }
            Effect::ListGrants => {
                if let Err(e) = self.link.list_grants() {
                    let _ = tx.send_blocking(Msg::GrantsListed(Err(e)));
                }
            }
            Effect::Revoke(key) => {
                if let Err(e) = self.link.revoke(&key) {
                    let _ = tx.send_blocking(Msg::Revoked(Err(e)));
                }
            }
            Effect::Deny(token) => {
                let _ = self.link.deny(&token);
            }
            Effect::DenyAndBlock(token) => {
                let _ = self.link.deny_and_block(&token);
            }
            Effect::Cancel(id) => {
                // (the request was this window's process's: the service lets only it withdraw it)
                let _ = std::thread::Builder::new().name("cast-cancel".into()).spawn(move || {
                    let _ = client::call(&socket, "consent.cancel", json!({"request_id": id}), Duration::from_secs(5));
                });
            }
            Effect::KillService => {
                // that very service is taken out of the slot and stopped (asked, then killed through its own Child if
                // it does not go); its end is seen on the tick (ServiceExited: said, and only then another started)
                if self.lifecycle.borrow().forcing() {
                    return;
                }
                let Some(svc) = self.service.lock().ok().and_then(|mut s| s.take()) else { return };
                let stopping = self.lifecycle.borrow_mut().force_stop(svc, Instant::now(), daemon::ForcedStop::GRACE);
                match stopping {
                    Ok(()) => {}
                    // not the window's to stop: left as it was
                    Err(svc) => {
                        if let Ok(mut s) = self.service.lock() {
                            *s = Some(svc);
                        }
                    }
                }
            }
            // "Automático ao terminar" (Pós-gravação): its project files, off the GTK thread
            Effect::RecordingSaved(path) => crate::project_export::recording_saved(path.into()),
            Effect::StopRecording => {
                // on the registered connection, checked to be the service when it was made (a program that took the
                // socket's place since cannot answer it); a new connection, checked too, only without one
                if self.link.stop().is_ok() {
                    return;
                }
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
        // the daemon this app spawned hands window titles to whoever holds its secret (the app does: sent to it only)
        let cred = self.secret.clone();
        let _ = std::thread::Builder::new().name("cast-sources".into()).spawn(move || {
            let msg = match client::call_with(&socket, "sources.list", json!({}), &cred, Duration::from_secs(10)) {
                Ok(v) => Some(Msg::Sources(Ok(SourceList::from_json(&v)))),
                Err(CallError::Rpc { message, .. }) => Some(Msg::Sources(Err(message))),
                Err(CallError::Transport(m)) => {
                    let _ = tx.send_blocking(Msg::DaemonUnavailable(m));
                    None
                }
                // the service the window used is gone and another answers there: looked for again (never believed as is)
                Err(CallError::Impostor(_)) if trusted_gone(&cred) => {
                    Some(Msg::DaemonUnavailable(tr("the recording service it used is gone").into()))
                }
                Err(CallError::Impostor(m)) => Some(Msg::Sources(Err(m))),
                Err(CallError::Silent(m)) => Some(Msg::ServiceSilent { why: m, at: Instant::now() }),
            };
            busy.store(false, Ordering::Release);
            if let Some(m) = msg {
                let _ = tx.send_blocking(m);
            }
        });
    }

    fn on_second(self: &Rc<Self>) {
        let now = Instant::now();
        // the app's own service: its process ended (killed, crashed): said truthfully, and started again
        let gone = self.service.lock().ok().and_then(|mut s| {
            let why = s.as_mut().and_then(Service::exited);
            if why.is_some() {
                *s = None;
            }
            why
        });
        // the one being stopped by force: its own end, and only then another is started
        if gone.is_some() {
            self.lifecycle.borrow_mut().restarts.gone(now);
        }
        let forced_end = self.lifecycle.borrow_mut().poll_forced(now);
        if let Some(why) = gone.or(forced_end) {
            self.dispatch(Msg::ServiceExited(why));
        }
        // (never a second service while the app's own is still there, even frozen: it is waited for, or stopped)
        let own_alive = self.service.lock().ok().is_some_and(|s| s.as_ref().is_some_and(Service::started_by_app));
        if self.lifecycle.borrow_mut().restart_due(now, own_alive) {
            self.start_service();
        }
        // the time, while any request waits (the window's own of any kind, or another program's): one that expires leaves
        // the screen and ends its ask
        let (shown, ticks) = {
            let m = self.model.borrow();
            (m.indicator().1, m.wants_ticks())
        };
        if ticks {
            self.dispatch(Msg::Tick(now));
        }
        // the timer runs for whatever the indicator shows (also a recording only the service told us about); the banner
        // counts a silence's seconds
        if shown {
            self.render_indicator();
            if self.model.borrow().silent.is_some() {
                self.render_banner();
            }
        }
        // the status of whatever records (ours, or another program's the service told us of): what it captures, for the
        // Mixer, and our own recording's numbers
        // (while the service does not answer, asked again after 1, 2, 4, then 8 s; Stop stays: a frozen service is not a
        // stopped recording)
        if shown && now >= self.next_status.get() && !self.status_busy.swap(true, Ordering::AcqRel) {
            self.next_status.set(now + self.model.borrow().status_wait());
            self.model.borrow_mut().status_asked = Some(now);
            let (tx, socket, busy, cred) = (self.tx.clone(), self.socket.clone(), self.status_busy.clone(), self.secret.clone());
            let _ = std::thread::Builder::new().name("cast-status".into()).spawn(move || {
                // (a question not answered counts from when it was asked)
                let asked = Instant::now();
                let msg = match client::call(&socket, "record.status", json!({}), Duration::from_secs(5)) {
                    Ok(v) => Msg::Status(v),
                    // the service answers but says the recording has a problem
                    Err(CallError::Rpc { message, .. }) => Msg::Status(json!({"recording": true, "error": message})),
                    // nothing at the socket: gone
                    Err(CallError::Transport(m)) => Msg::DaemonUnavailable(m),
                    // there, but not answering: the recording is not taken for stopped
                    Err(CallError::Silent(m)) => Msg::ServiceSilent { why: m, at: asked },
                    // the service the window used is gone (its process ended) and another answers at the socket: the
                    // recording went with it; the one there now is looked for and checked again
                    Err(CallError::Impostor(_)) if trusted_gone(&cred) => Msg::DaemonUnavailable(tr("the recording service it used is gone").into()),
                    // another program at the socket: not believed, and not taken for the end of the recording
                    Err(CallError::Impostor(m)) => Msg::Impostor(m),
                };
                busy.store(false, Ordering::Release);
                let _ = tx.send_blocking(msg);
            });
        }
        self.update_countdown(now);
        let recording = self.model.borrow().is_recording();
        if recording || self.model.borrow().preview == crate::model::PreviewPhase::On {
            crate::privacy::poll();
        }
        if !recording && self.tick.get().is_multiple_of(2) {
            self.poll_preview_blur();
        }
        self.tick.set(self.tick.get().wrapping_add(1));
        self.apply_dialog_keys(now);
    }

    /// An obs-websocket request the studio answers.
    /// How a start pressed for a program ended: recording, or why not (the person denied the service's approval, it
    /// failed, or nobody answered in time).
    async fn start_outcome(self: &Rc<Self>) -> crate::obsws::Answer {
        let until = Instant::now() + crate::obsws::START_ANSWERED_WITHIN;
        loop {
            if let Some(a) = crate::obsws::start_answer(&self.model.borrow()) {
                return a;
            }
            if Instant::now() >= until {
                return Err((crate::obsws::code::REQUEST_FAILED, tr("The recording's approval was not answered in time.").into()));
            }
            glib::timeout_future(Duration::from_millis(100)).await;
        }
    }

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
            Action::ResumeRecord | Action::TogglePause => Err((code::OUTPUT_NOT_PAUSED, tr("Not paused.").into())),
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

    /// The studio as a paired phone sees it: recording or not, paused, how long, the profile's scenes and the one on the
    /// air (or that starts on it).
    fn phone_status(&self) -> serde_json::Value {
        let m = self.model.borrow();
        let names: Vec<String> = self
            .w
            .scenes
            .borrow()
            .collections
            .get(crate::scenes::profile_key(m.profile))
            .map(|c| c.scenes.iter().map(|s| s.name.clone()).collect())
            .unwrap_or_default();
        // (a recording of one source has no scenes to switch: none are offered)
        let names = if m.is_recording() && self.st.borrow().scene_index.is_empty() { Vec::new() } else { names };
        let scene = if m.is_recording() { self.st.borrow().on_air } else { Some(self.current_scene()) };
        // (paused only while it records: the last recording's pause is not this moment's)
        json!({"recording": m.is_recording(), "paused": m.paused(), "duration_s": m.stats.duration_s, "scenes": names, "scene": scene,
               "can_start": m.can_start()})
    }

    /// Asks the person about a phone (`who`, its id; none for a pairing): true only for a yes given in time, while the one
    /// who asked may still ask. Unanswered, the question goes away by itself (before the phone stops waiting).
    async fn phone_question(
        &self,
        who: Option<&str>,
        message: &str,
        detail: &str,
        buttons: [&str; 2],
        still: &crate::phone::Still,
    ) -> Result<bool, String> {
        self.phone_questions.take(who, Instant::now())?;
        let over = gtk::gio::Cancellable::new();
        // looked at twice a second: out of time, or the phone revoked (the control turned off) with the question open
        let (o2, s2, since) = (over.clone(), still.clone(), Instant::now());
        glib::timeout_add_local(Duration::from_millis(500), move || {
            if !o2.is_cancelled() && (since.elapsed() >= crate::phone::QUESTION_LASTS || !s2()) {
                o2.cancel();
            }
            if o2.is_cancelled() {
                glib::ControlFlow::Break
            } else {
                glib::ControlFlow::Continue
            }
        });
        let [no, yes] = buttons;
        let q = crate::dialogs::Question { title: message, detail, no, yes };
        let yes = crate::dialogs::ask(self.w.window.upcast_ref(), q, &over).await && still() && !over.is_cancelled();
        over.cancel();
        self.phone_questions.done(who, yes, Instant::now());
        Ok(yes)
    }

    /// What a paired phone (`id`; `device`, its name for the questions) asks: the studio's state, or an action as the
    /// Studio's own buttons do it. Starting or resuming a recording always asks the person first, and is decided again
    /// with the answer (the recording may have started or ended while the question was open).
    async fn phone_answer(
        self: &Rc<Self>,
        id: &str,
        device: &str,
        action: crate::phone::Action,
        still: &crate::phone::Still,
    ) -> Result<serde_json::Value, String> {
        use crate::obsws::{self, AfterYes};
        use crate::phone::{question, Action, Question};
        // revoked (or the control turned off) since it asked: nothing is done for it
        if !still() {
            return Err(tr("This phone is not paired (or was revoked): pair it again.").into());
        }
        // (paused as the service says: the window learns of a pause a moment later)
        let engine = if action == Action::Record && self.model.borrow().is_recording() { engine_paused().await } else { None };
        let (recording, paused) = {
            let m = self.model.borrow();
            (m.is_recording(), engine.unwrap_or(m.stats.paused))
        };
        let done = || Ok(json!({"ok": true}));
        match (question(&action, recording, paused), action) {
            (Some(q), _) => {
                let starting = q == Question::Start;
                if starting && !self.model.borrow().can_start() {
                    return Err(tr("The studio cannot start now (no source, or the service is not ready).").into());
                }
                let who = [("name", cast_core::text::escape_unsafe(device))];
                let (message, detail, buttons) = if starting {
                    (
                        tr("Start recording?"),
                        trf("A paired phone (\"{name}\") asked to start recording the screen.", &who),
                        [tr("Don't record"), tr("Record")],
                    )
                } else {
                    (
                        tr("Resume the recording?"),
                        trf("A paired phone (\"{name}\") asked to capture the screen again.", &who),
                        [tr("Keep paused"), tr("Resume")],
                    )
                };
                let yes = self.phone_question(Some(id), message, &detail, buttons, still).await?;
                let paused_now = if starting { None } else { engine_paused().await };
                let decided = obsws::decide(yes, starting, &self.model.borrow(), paused_now);
                match decided {
                    Ok(AfterYes::Start) => self.obs_answer(obsws::Action::StartRecord).map(|_| json!({"ok": true})).map_err(|(_, e)| e),
                    Ok(AfterYes::Resume) => self.link.resume().map(|_| json!({"ok": true})),
                    Ok(AfterYes::Nothing) => done(),
                    Err(why) => Err(why.to_string()),
                }
            }
            (None, Action::Status) => Ok(self.phone_status()),
            (None, Action::Record) => Err(tr("Already recording.").into()),
            (None, Action::Stop) if recording => self.obs_answer(obsws::Action::StopRecord).map(|_| json!({"ok": true})).map_err(|(_, e)| e),
            (None, Action::Mark) if recording => {
                // as the flag: this moment, by the engine (off the GTK thread)
                let (tx, rx) = async_channel::bounded(1);
                std::thread::spawn(move || {
                    let r = client::default_socket()
                        .ok_or_else(|| tr("not connected to the service").to_string())
                        .and_then(|s| client::call(&s, "record.mark", json!({}), Duration::from_secs(3)).map_err(|e| e.message()));
                    let _ = tx.send_blocking(r);
                });
                match rx.recv().await {
                    Ok(Ok(_)) => done(),
                    Ok(Err(e)) => Err(e),
                    Err(_) => Err(tr("The studio did not answer.").into()),
                }
            }
            (None, Action::Stop | Action::Mark) => Err(tr("Not recording.").into()),
            (None, Action::Scene(i)) => self.phone_scene(i).and_then(|()| done()),
        }
    }

    /// A phone's scene button: while recording scenes, scene `i` goes on the air (its sources are among the ones the
    /// person approved for the recording); before a recording, it is the one that starts on the air.
    fn phone_scene(self: &Rc<Self>, i: usize) -> Result<(), String> {
        let cannot = || tr("That scene cannot be put on the air now.").to_string();
        if self.st.borrow().panic_holds {
            return Err(tr("The panic key was pressed: change the scene on the computer.").into());
        }
        if self.model.borrow().is_recording() {
            {
                let mut st = self.st.borrow_mut();
                match st.scene_index.get(i) {
                    Some(Ok(_)) if st.on_air == Some(i) && st.pending_switch.is_none() => return Ok(()),
                    Some(Ok(_)) if st.pending_switch.is_none() => st.next_scene = Some(i),
                    _ => return Err(cannot()),
                }
            }
            self.switch_to_next();
            return if self.st.borrow().pending_switch == Some(i) { Ok(()) } else { Err(cannot()) };
        }
        if !self.model.borrow().can_configure() || i >= self.with_collection(|c| c.scenes.len()) {
            return Err(cannot());
        }
        self.on_scene_clicked(i);
        Ok(())
    }

    fn on_record_clicked(self: &Rc<Self>) {
        // the press's own word, taken first whatever happens next (a click that does not start leaves nothing behind)
        let by_hand = self.w.hand.take();
        if self.model.borrow().can_stop() {
            self.dispatch(Msg::StopClicked);
            return;
        }
        if !self.model.borrow().can_start() {
            // said: why it cannot start now (no service, no capture…)
            self.dispatch(Msg::StartRefused);
            return;
        }
        let t0 = Instant::now();
        let config = self.build_config();
        if std::env::var_os("KALANGO_CASTD_TIMING").is_some() {
            eprintln!("kalango-cast-app: timing Record clicked, the scene resolved: {} ms", t0.elapsed().as_millis());
        }
        match config {
            Ok(cfg) => {
                let create = std::path::Path::new(&cfg.path).parent() == Some(default_folder().as_path());
                let mut st = self.st.borrow_mut();
                st.last_config = Some(cfg);
                st.last_folder_create = create;
                drop(st);
                // a real press of Record (or its shortcut) for this very click: never the accessibility bus's "click"
                self.dispatch(if by_hand { Msg::StartByHand } else { Msg::StartClicked });
            }
            Err(why) => {
                // refused before anything was asked (nothing started, nothing failed): said in the banner with what to
                // do, the state stays ready
                let why = why.trim_end_matches('.').to_string();
                self.model.borrow_mut().notice = Some(trf("{why}. Nothing was recorded.", &[("why", why)]));
                self.render();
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
        // a scene (more than one screen whole): the scene on the air and the ones it may switch to
        let (scene, index) = {
            let sources = self.model.borrow().sources.clone();
            match self.with_collection(|c| crate::scenes::start_params(c, &sources))? {
                Some((v, index)) => (Some(v), index),
                None => (None, Vec::new()),
            }
        };
        let names = self.with_collection(|c| c.scenes.iter().map(|s| s.name.clone()).collect::<Vec<_>>());
        {
            let mut st = self.st.borrow_mut();
            st.scene_names = names;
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
        let app_audio = self.with_collection(|c| c.app_sounds.clone());
        // the panic key pressed before it: the sounds with no switch in the Studio (the programs', the media files') start
        // muted too, unless the person turned a sound on since
        let panicked = std::mem::take(&mut self.st.borrow_mut().panicked) && !preset.mic && !preset.desktop_audio;
        let more_sound = !app_audio.is_empty()
            || self.with_collection(|c| {
                c.scenes.iter().flat_map(|s| s.layers.iter()).any(|l| matches!(l.source, crate::scenes::SceneSource::Media { .. }))
            });
        Ok(StartConfig { source: key.source(), path: path.display().to_string(), preset, scene, muted: panicked && more_sound, app_audio })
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
        let (out, filled, changed, on_air) = {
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
            let changed = before.as_ref() != Some(&*c);
            if changed {
                self.w.scene_saver.soon();
            }
            // another scene on the air: the editor goes to it
            let on_air = (before.as_ref().map(|b| b.selected) != Some(c.selected)).then_some(c.selected);
            (out, filled, changed, on_air)
        };
        // the editor shows what changed under it, and follows the scene on the air
        match on_air {
            Some(i) => self.w.scene_editor.show_scene(i),
            None if filled || changed => self.w.scene_editor.refresh(),
            None => {}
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
        // the "Add source" dialog's list of the programs playing sound: asked of the service off the window's thread
        // (their names say what the person does: sent with the secret, to this window only)
        {
            let app = Rc::downgrade(self);
            *self.w.list_apps.borrow_mut() = Some(Rc::new(move |done: crate::add_source::AppsDone| {
                let Some(app) = app.upgrade() else { return };
                let (socket, cred) = (app.socket.clone(), app.secret.clone());
                let (tx, rx) = async_channel::bounded::<Result<Vec<(cast_capture::AppSound, usize)>, String>>(1);
                let _ = std::thread::Builder::new().name("cast-apps".into()).spawn(move || {
                    let r = client::call_with(&socket, "audio.apps", json!({}), &cred, Duration::from_secs(10))
                        .map_err(|e| e.message())
                        .map(|v| crate::add_source::apps_of(&v));
                    let _ = tx.send_blocking(r);
                });
                glib::spawn_future_local(async move {
                    if let Ok(r) = rx.recv().await {
                        done(r);
                    }
                });
            }));
        }
        let app = Rc::downgrade(self);
        self.w.scene_editor.on_preview(move || {
            if let Some(app) = app.upgrade() {
                app.dispatch(Msg::PreviewClicked);
            }
        });
    }

    /// The panic key (Ctrl+Shift+P), the Mixer's Mute while recording, what going live from elsewhere (Ctrl+Shift+L) said,
    /// and the studio mode as it changes.
    fn wire_panic_and_mutes(self: &Rc<Self>) {
        let app = Rc::downgrade(self);
        crate::panic_key::on_press(move || {
            if let Some(app) = app.upgrade() {
                app.panic();
            }
        });
        // a recording renamed in After recording: the "Saved" banner names it as it is now
        let app = Rc::downgrade(self);
        crate::after_director::on_renamed(move |from, to| {
            if let Some(app) = app.upgrade() {
                let (from, to) = (from.to_string_lossy().to_string(), to.to_string_lossy().to_string());
                app.dispatch(Msg::Renamed { from, to });
            }
        });
        for (i, b) in self.w.mute_now.iter().enumerate() {
            let app = Rc::downgrade(self);
            b.connect_toggled(move |b| {
                let Some(app) = app.upgrade() else { return };
                if app.st.borrow().syncing_mutes {
                    return;
                }
                let on = Some(b.is_active());
                app.st.borrow_mut().panic_holds &= b.is_active();
                // the captions stop hearing now, not when the service answers (they hear again once it says it is back)
                if i == 1 && b.is_active() {
                    app.st.borrow_mut().mic_mute_asked = true;
                    app.follow_panic();
                }
                let asked = if i == 0 { app.link.mute(on, None) } else { app.link.mute(None, on) };
                if let Err(e) = asked {
                    app.dispatch(Msg::Muted { at: Instant::now(), muted: Err(e) });
                }
            });
        }
        // going live or ending it from another page (its key): what the Streaming page said shows in the banner
        let app = Rc::downgrade(self);
        self.w.live.note.connect_label_notify(move |l| {
            let Some(app) = app.upgrade() else { return };
            let text = l.label();
            let on_its_page = app.w.window.child().and_then(|c| find_stack(&c)).and_then(|s| s.visible_child_name())
                == Some(crate::studio::Section::Broadcast.key().into());
            let said = app.st.borrow_mut().live_said.take();
            if !text.is_empty() && !on_its_page {
                app.model.borrow_mut().notice = Some(text.to_string());
                app.st.borrow_mut().live_said = Some(text.to_string());
            } else if said.is_some() && app.model.borrow().notice == said {
                // it has nothing more to say (the live ended): "on the air" does not stay in the banner
                app.model.borrow_mut().notice = None;
            }
            app.render();
        });
        // studio mode off: a scene picked while recording goes on the air at once (none waits in the Preview)
        let app = Rc::downgrade(self);
        crate::settings::watch(move |p| {
            let Some(app) = app.upgrade() else { return };
            if !p.studio_mode {
                app.st.borrow_mut().next_scene = None;
            }
            app.render_scenes();
        });
    }

    /// The panic key (see [`crate::panic_key`]): the safe scene on the air at once (a cut, whatever the studio mode) and the
    /// microphone and the computer's sound muted, in what records now, in what is starting, or in the next recording.
    fn panic(self: &Rc<Self>) {
        let stage = self.model.borrow().panic_stage();
        match stage {
            Stage::Nothing => self.panic_before_recording(),
            Stage::Starting => {
                // it goes with the start, should that be asked again (the permission given), and to the service now
                if let Some(cfg) = self.st.borrow_mut().last_config.as_mut() {
                    cfg.muted = true;
                }
                let sent = self.link.mute(Some(true), Some(true));
                self.st.borrow_mut().panic.hold(sent);
            }
            Stage::Other | Stage::Own => self.panic_recording(),
        }
        self.st.borrow_mut().panic_holds = true;
        self.follow_panic();
        self.render();
    }

    /// The next recording starts on the safe scene, with no microphone and no computer sound.
    fn panic_before_recording(self: &Rc<Self>) {
        let profile = self.model.borrow().profile;
        let safe = crate::settings::prefs().safe_scene_of(profile).map(str::to_string);
        let scene = safe.as_ref().and_then(|name| self.with_collection(|c| c.scenes.iter().position(|s| &s.name == name)));
        // as a click on its row: the scene the recording starts on, its source picked, a preview following it
        if let Some(i) = scene {
            self.on_scene_clicked(i);
        }
        self.w.mic_switch.set_active(false);
        self.w.desktop_switch.set_active(false);
        {
            let mut st = self.st.borrow_mut();
            (st.panicked, st.panic_holds) = (true, true);
        }
        let mut said = match (&safe, scene) {
            (Some(name), Some(_)) => {
                trf("Panic: the next recording starts on “{name}”, with no microphone and no computer sound.", &[("name", name.clone())])
            }
            _ => tr("Panic: the next recording starts with no microphone and no computer sound.").to_string(),
        };
        if safe.is_none() {
            said = format!("{said} {}", tr("Choose a safe scene in Settings."));
        }
        self.model.borrow_mut().notice = Some(said);
    }

    /// Asks the safe scene and the mute of what records now (what came of each is said as the service answers).
    fn panic_recording(self: &Rc<Self>) {
        let profile = self.model.borrow().profile;
        let safe = crate::settings::prefs().safe_scene_of(profile).map(str::to_string);
        let own = self.model.borrow().panic_stage() == Stage::Own;
        // the scenes as the recording started with them
        let (scene, on_air) = {
            let (m, st) = (self.model.borrow(), self.st.borrow());
            let scenes_on = m.is_recording() && !st.scene_index.is_empty();
            let scene = crate::panic_key::scene_for(scenes_on, safe.as_deref(), &st.scene_names, &st.scene_index);
            (scene, st.on_air.filter(|_| st.pending_switch.is_none()))
        };
        let already = matches!(&scene, Ok((i, _)) if on_air == Some(*i));
        let switched = scene.and_then(|(i, idx)| {
            if !already {
                self.link.switch_scene(idx, crate::scenes::TransitionKind::Cut.to_json(0))?;
                let mut st = self.st.borrow_mut();
                st.pending_switch = Some(i);
                st.next_scene = None;
            }
            Ok(safe.unwrap_or_default())
        });
        let muted = self.link.mute(Some(true), Some(true));
        {
            let mut st = self.st.borrow_mut();
            st.panic.ask(own, switched, muted);
            if already {
                st.panic.scene_answered(&Ok(()));
            }
        }
        self.render_scenes();
    }

    /// Follows the last press of the panic key: one held while a recording was starting goes on once it runs (or the next
    /// recording is made safe, when it does not); what it says is kept up to what the service answered; and while silence
    /// is asked for or there, nothing said is captioned.
    fn follow_panic(self: &Rc<Self>) {
        let (stage, muted, starting) = {
            let m = self.model.borrow();
            (m.panic_stage(), m.muted_now, m.phase == Phase::Starting)
        };
        let next = {
            let mut st = self.st.borrow_mut();
            if stage.records() && muted == (true, true) {
                st.panic.sound_answered(&Ok(muted));
            }
            st.panic.next(stage)
        };
        match next {
            Some(Next::Ask) => self.panic_recording(),
            Some(Next::Prepare) => self.panic_before_recording(),
            // (a start that waits for the person's permission carries the mute with it when it is given)
            Some(Next::MuteAgain) if starting => self.mute_the_start_again(),
            Some(Next::MuteAgain) | None => {}
        }
        let (text, waits) = {
            let mut st = self.st.borrow_mut();
            let text = st.panic.text();
            let changed = text != st.panic_said;
            st.panic_said.clone_from(&text);
            (text.filter(|_| changed), st.panic.waits_for_silence())
        };
        if let Some(t) = text {
            self.model.borrow_mut().notice = Some(t);
        }
        let asked = self.st.borrow().mic_mute_asked;
        crate::captions::set_muted(crate::captions::Mute::Recording, waits || asked || (stage.records() && muted.1));
    }

    /// The service was not at the start yet when the panic key's mute came: asked again in a moment.
    fn mute_the_start_again(self: &Rc<Self>) {
        if std::mem::replace(&mut self.st.borrow_mut().mute_again, true) {
            return;
        }
        let app = Rc::downgrade(self);
        glib::timeout_add_local_once(Duration::from_millis(100), move || {
            let Some(app) = app.upgrade() else { return };
            app.st.borrow_mut().mute_again = false;
            if !app.st.borrow().panic.is_held() || app.model.borrow().phase != Phase::Starting {
                return;
            }
            app.st.borrow_mut().panic.mute_asked_again();
            if let Err(e) = app.link.mute(Some(true), Some(true)) {
                app.dispatch(Msg::Muted { at: Instant::now(), muted: Err(e) });
            }
        });
    }

    /// The scenes of the recording that runs, as the Director may propose them (None: no recording of scenes runs).
    fn recorded_scenes(&self) -> Option<crate::director::SceneList> {
        if !self.model.borrow().is_recording() {
            return None;
        }
        let now = self.with_collection(|c| c.scenes.iter().map(|s| s.name.clone()).collect::<Vec<_>>());
        let st = self.st.borrow();
        if st.scene_index.is_empty() {
            return None;
        }
        let scenes = crate::director::recorded_scenes(&st.scene_names, &now, &st.scene_index);
        Some(crate::director::SceneList { recording: st.recording_no, scenes, on_air: st.on_air })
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

    /// The programs' sounds the recordings take, under the Mixer's channels: each with a button that lets it go (not
    /// while recording: the recording takes what it started with).
    fn render_app_sounds(self: &Rc<Self>) {
        let apps = self.with_collection(|c| c.app_sounds.clone());
        let editable = self.model.borrow().can_configure();
        let key = (apps.clone(), editable);
        if self.st.borrow().rendered_app_sounds.as_ref() == Some(&key) {
            return;
        }
        self.st.borrow_mut().rendered_app_sounds = Some(key);
        let b = &self.w.app_sounds_box;
        while let Some(c) = b.first_child() {
            b.remove(&c);
        }
        for a in apps {
            let row = hbox(0);
            row.add_css_class("channel");
            row.set_size_request(-1, 32);
            let ic = crate::ui::widgets::icon("music", 14, &["muted-fg"]);
            row.append(&ic);
            let n = label(&trf("Sound of {app}", &[("app", a.label().to_string())]), &["t12", "medium"]);
            n.set_margin_start(6);
            n.set_hexpand(true);
            n.set_halign(gtk::Align::Fill);
            n.set_wrap(false);
            n.set_xalign(0.0);
            n.set_ellipsize(gtk::pango::EllipsizeMode::End);
            n.set_max_width_chars(1);
            row.append(&n);
            let off = gtk::Button::builder().child(&crate::ui::widgets::icon("close", 14, &["muted-fg"])).css_classes(["toolbtn"]).build();
            off.set_tooltip_text(Some(tr("Stop recording this program's sound")));
            off.set_sensitive(editable);
            let app = Rc::downgrade(self);
            off.connect_clicked(move |_| {
                if let Some(app) = app.upgrade() {
                    app.with_collection(|c| c.app_sounds.retain(|x| *x != a));
                    app.render_app_sounds();
                }
            });
            row.append(&off);
            b.append(&row);
        }
    }

    /// The scenes column, the collection's and transition's choices, the switch and the Prévia's title.
    fn render_scenes(self: &Rc<Self>) {
        self.render_app_sounds();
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
        // the panic key's safe scene (a shield on its row; the row's menu, a right click, sets it)
        let safe = crate::settings::prefs().safe_scene_of(profile).map(str::to_string);
        // the rows, made again only when what they show changed
        let rows: SceneRows = (names.clone(), layers_of.clone(), left_out.clone(), on_air, next, selected, safe.clone(), scenes_on, profile);
        let unchanged = self.st.borrow().scene_rows.as_ref() == Some(&rows);
        if !unchanged {
            self.st.borrow_mut().scene_rows = Some(rows);
            self.make_scene_rows(&names, &layers_of, &left_out, (on_air, next, selected), safe.as_deref(), scenes_on, profile);
        }
        self.render_scene_chips(&names, &left_out, scenes_on, on_air, next, selected);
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

    /// The scene rows made again (one toggle per scene: its thumbnail, name, what it is, its menu).
    #[allow(clippy::too_many_arguments)]
    fn make_scene_rows(
        self: &Rc<Self>,
        names: &[String],
        layers_of: &[Vec<crate::scenes::SceneLayer>],
        left_out: &[Option<String>],
        (on_air, next, selected): (Option<usize>, Option<usize>, usize),
        safe: Option<&str>,
        scenes_on: bool,
        profile: Profile,
    ) {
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
                // the scene Record would take cannot be recorded at all; another one is only left out
                let text = if scenes_on {
                    tr("Not in this recording")
                } else if i == selected {
                    tr("Cannot be recorded now")
                } else {
                    tr("Left out if recorded now")
                };
                let l = label(text, &["t11", "scene-out"]);
                l.set_wrap(true);
                l.set_wrap_mode(gtk::pango::WrapMode::WordChar);
                l.set_lines(2);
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
            let is_safe = safe == Some(name.as_str());
            if is_safe {
                let shield = crate::ui::widgets::icon("shield", 14, &["muted-fg"]);
                shield.set_valign(gtk::Align::Center);
                shield.set_tooltip_text(Some(tr("The safe scene: Ctrl+Shift+P puts it on the air and mutes the sound")));
                row.append(&shield);
            }
            let b = gtk::ToggleButton::builder().child(&row).css_classes(["scene"]).build();
            {
                // a right click: make it the safe scene (or no longer)
                let menu = gtk::GestureClick::builder().button(gtk::gdk::BUTTON_SECONDARY).build();
                // (the button weakly: its own gesture holding it would keep it, and its row, alive for ever once the rows
                // are made again: F12)
                let (name, b2) = (name.to_string(), b.downgrade());
                menu.connect_pressed(move |g, _, _, _| {
                    let Some(b2) = b2.upgrade() else { return };
                    g.set_state(gtk::EventSequenceState::Claimed);
                    let pop = gtk::Popover::new();
                    pop.set_parent(&b2);
                    pop.add_css_class("app-menu");
                    let text = if is_safe { tr("No longer the safe scene") } else { tr("Use as the safe scene (panic key)") };
                    let item = gtk::Button::builder().label(text).css_classes(["flat", "app-menu-item"]).build();
                    let (pop2, name) = (pop.clone(), name.clone());
                    item.connect_clicked(move |_| {
                        pop2.popdown();
                        let key = crate::scenes::profile_key(profile).to_string();
                        crate::settings::change(|p| {
                            if is_safe {
                                p.safe_scene.remove(&key);
                            } else {
                                p.safe_scene.insert(key, name.clone());
                            }
                        });
                    });
                    pop.set_child(Some(&item));
                    // gone with its row (the column is drawn again)
                    pop.connect_closed(|p| p.unparent());
                    pop.popup();
                });
                b.add_controller(menu);
            }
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
    }

    /// The scenes as chips in the narrow window's strip: the one on the air (a red dot), the next one (or, before
    /// recording, the one that starts), each with its shortcut or why it is left out; a click as on the column's row.
    fn render_scene_chips(
        self: &Rc<Self>,
        names: &[String],
        left_out: &[Option<String>],
        scenes_on: bool,
        on_air: Option<usize>,
        next: Option<usize>,
        selected: usize,
    ) {
        while let Some(c) = self.w.scene_chips.first_child() {
            self.w.scene_chips.remove(&c);
        }
        for (i, name) in names.iter().enumerate() {
            let row = hbox(6);
            let air = scenes_on && on_air == Some(i);
            // (one line each, as wide as its name: the page's own labels wrap and take the room)
            if air {
                row.append(&crate::ui::widgets::label("●", &["air-dot", "t10"]));
            }
            row.append(&crate::ui::widgets::label(name, &[]));
            let b = gtk::Button::builder().child(&row).css_classes(["scene-chip"]).build();
            b.set_widget_name(&format!("scene-chip-{i}"));
            if air {
                b.add_css_class("air");
            } else if (scenes_on && next == Some(i)) || (!scenes_on && selected == i) {
                b.add_css_class("next");
            }
            let tip = left_out.get(i).cloned().flatten().or_else(|| (i < 9).then(|| trf("Shortcut Alt+{n}", &[("n", (i + 1).to_string())])));
            b.set_tooltip_text(tip.as_deref());
            let app = self.clone();
            b.connect_clicked(move |_| app.on_scene_clicked(i));
            self.w.scene_chips.append(&b);
        }
    }

    fn on_scene_clicked(self: &Rc<Self>, i: usize) {
        self.st.borrow_mut().panic_holds = false;
        let scenes_on = self.model.borrow().is_recording() && !self.st.borrow().scene_index.is_empty();
        if scenes_on {
            // while recording: the scene that goes on the air at the next switch (studio mode), or at once
            self.st.borrow_mut().next_scene = Some(i);
            let (on_air, pending) = {
                let st = self.st.borrow();
                (st.on_air, st.pending_switch)
            };
            if switches_at_once(crate::settings::prefs().studio_mode, on_air, pending, i) {
                self.switch_to_next();
                return;
            }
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
        self.st.borrow_mut().panic_holds = false;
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
        let ask = crate::files::Ask {
            title: tr("Choose where recordings are saved").into(),
            pick: crate::files::Pick::Folder,
            kind: None,
            folder: Some(self.w.out_folder.borrow().clone()),
        };
        let app = self.clone();
        // a folder the engine would refuse is refused here, with why (not at Record); the one taken is kept
        crate::files::choose_checked(Some(self.w.window.upcast_ref()), ask, check_folder, move |path| {
            crate::settings::change(|p| p.folder = Some(path.clone()));
            *app.w.out_folder.borrow_mut() = path;
            app.render_output();
        });
    }

    // ---- rendering --------------------------------------------------------------------------------------------

    fn render(self: &Rc<Self>) {
        self.render_scenes();
        self.render_indicator();
        self.render_banner();
        self.render_replay();
        self.render_sources();
        self.render_preview_and_stats();
        self.render_output();
        {
            // the Streaming page's test: the live's picture (the scenes' canvas, the profile's frames) and this service's
            let m = self.model.borrow();
            let service = crate::broadcast::Service::of(&m.daemon, m.silent.is_some());
            crate::broadcast::set_context(crate::scenes::CANVAS.1, m.profile.preset().fps, service);
        }
        self.render_dialog();
        self.render_grants();
        self.render_locks();
        // (an empty list in the Add source dialog says this, not that the compositor offers nothing)
        *self.w.service_down.borrow_mut() = match &self.model.borrow().daemon {
            DaemonState::Ready => None,
            DaemonState::Connecting => Some(tr("Starting the recording service…").to_string()),
            DaemonState::Unavailable(_) => Some(tr("The recording service is not running: the list comes when it is back.").to_string()),
        };
        self.kick();
    }

    /// The Control page's list of the programs allowed for longer, drawn again when it changed: each with what it is,
    /// for how long and what it may capture, and "Remove" (at once, by the service).
    fn render_grants(self: &Rc<Self>) {
        let (version, grants, note) = {
            let m = self.model.borrow();
            (m.grants_version, m.grants.clone(), m.grants_note.clone())
        };
        if self.st.borrow().grants_drawn == Some(version) {
            return;
        }
        self.st.borrow_mut().grants_drawn = Some(version);
        let app = self.clone();
        self.w.grants.show(&grants, note.as_deref(), move |key| app.dispatch(Msg::RevokeGrant(key)));
    }

    fn render_indicator(&self) {
        let m = self.model.borrow();
        let now = Instant::now();
        let w = &self.w;
        let (state, recording) = m.indicator();
        w.state_label.set_label(state);
        // the window's header, on every page: the same dot, words and time
        w.header_rec.set_visible(recording);
        if recording {
            // (and that the screens are hidden in it: no banner on the other pages)
            let hidden = if crate::privacy::covering() { format!(" · {}", tr("screens hidden")) } else { String::new() };
            w.header_rec_label.set_label(&format!("{state} · {}{hidden}", format_timer(m.elapsed_seconds(now))));
        }
        // the Mixer: what the recording in progress captures (its status) in place of the next recording's switches,
        // which come back when it ends; the Audio page says the same above its routes
        use crate::model::MicSignal;
        for (k, (line, sw, on, muted)) in [
            (&w.desktop_now, &w.desktop_switch, m.capture_now.map(|c| c.0), m.muted_now.0),
            (&w.mic_now, &w.mic_switch, m.capture_now.map(|c| c.1), m.muted_now.1),
        ]
        .into_iter()
        .enumerate()
        {
            line.set_visible(on.is_some());
            sw.set_visible(on.is_none());
            // its Mute while the recording takes it (silence in its place, and back); muted, always a way back (the panic
            // key mutes the programs' and the media files' sound with the computer's)
            let mute = &w.mute_now[k];
            mute.set_visible(on.is_some_and(|on| on || muted));
            if mute.is_active() != muted {
                self.st.borrow_mut().syncing_mutes = true;
                mute.set_active(muted);
                self.st.borrow_mut().syncing_mutes = false;
            }
            if let Some(on) = on {
                // "On" is what was asked for: what the microphone gives (nothing, only silence) is said in its place
                let signal = if k == 1 { m.mic_now() } else { MicSignal::Sound };
                line.set_label(match (on, muted, m.paused()) {
                    (true, false, false) if signal == MicSignal::Nothing => tr("In this recording: NO SOUND is coming from it"),
                    (true, false, false) if signal == MicSignal::Silence => {
                        tr("In this recording: ON · only silence is coming (muted in the system?)")
                    }
                    (true, _, true) => tr("In this recording: ON · paused, nothing is captured now"),
                    (true, true, false) => tr("In this recording: muted, silence in its place"),
                    (true, false, false) => tr("In this recording: ON"),
                    (false, _, _) => tr("In this recording: off"),
                });
                if on && !muted && !m.paused() {
                    line.add_css_class("capture-on");
                } else {
                    line.remove_css_class("capture-on");
                }
            }
        }
        w.audio_now.set_visible(m.capture_now.is_some());
        if let Some((desktop, mic)) = m.capture_now {
            let word = |on: bool, muted: bool| {
                String::from(if !on {
                    tr("off")
                } else if muted {
                    tr("muted")
                } else {
                    tr("ON")
                })
            };
            let text = trf(
                "In the recording in progress, the microphone is {mic} and the computer sound is {desktop}",
                &[("mic", word(mic, m.muted_now.1)), ("desktop", word(desktop, m.muted_now.0))],
            );
            w.audio_now.set_label(&if m.paused() { format!("{text} · {}", tr("paused: nothing is captured now")) } else { text });
        }
        w.timer_label.set_visible(recording);
        w.timer_label.set_label(&format_timer(m.elapsed_seconds(now)));
        if recording {
            w.timer_label.add_css_class("recording");
        } else {
            w.timer_label.remove_css_class("recording");
        }
        let (chip, class) = match &m.daemon {
            DaemonState::Connecting => (tr("Service starting…").to_string(), ""),
            // there, but not answering: never green
            DaemonState::Ready if m.silent.is_some() => (tr("Service not answering").to_string(), "bad"),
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
            w.service_chip.set_tooltip_text(Some(&cast_core::text::humane(why)));
        } else {
            w.service_chip.set_tooltip_text(None);
        }
        // the record button
        let (text, enabled, stop) = match &m.phase {
            Phase::Recording => (tr("Stop"), true, true),
            Phase::Stopping => (tr("Stopping…"), false, true),
            // a recording the service says runs, that this window did not start or lost track of: it can be stopped here
            _ if m.can_stop() => (tr("Stop"), true, true),
            Phase::Starting | Phase::AwaitingConsent => (tr("Record"), false, false),
            // (pressed when it cannot start, it says why in the banner: never off with only a tooltip)
            _ => (tr("Record"), true, false),
        };
        w.record_btn.set_label(text);
        w.record_btn.set_sensitive(enabled);
        w.record_btn.set_tooltip_text(None);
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

    /// The replay card: the word on the last clip asked (until then, the card's own line on the buffer), and its
    /// button while one is being asked.
    fn render_replay(&self) {
        let m = self.model.borrow();
        let note = &self.w.replay.note;
        // a recording the service says keeps no buffer (known from its first status on): said in the card
        let none = m.is_recording() && m.stats.width > 0 && !m.has_replay();
        let no_buffer = tr("This recording has no replay buffer: turn it on in Performance before recording.");
        match &m.clip_note {
            Some(text) if note.label() != cast_core::text::humane(text).as_str() => note.set_label(&cast_core::text::humane(text)),
            None if none => {
                if note.label() != no_buffer {
                    note.set_label(no_buffer);
                }
            }
            None if !note.label().is_empty() && !note.label().starts_with('⏺') => note.set_label(""),
            _ => {}
        }
        self.w.replay.button.set_sensitive(!m.clip_asking);
        // (only while the recording keeps a buffer: one without it has nothing to save, and its card says why)
        self.w.replay.button.set_visible(m.has_replay());
    }

    fn render_banner(self: &Rc<Self>) {
        let m = self.model.borrow();
        let w = &self.w;
        // coral: an error; gold: something that asks for attention; teal with a check: what went well (saved, a source
        // back); a source the recording lost is said until it is captured again
        let now = Instant::now();
        let silence = m.silence_text(now);
        let offer = m.offers_kill(now);
        let lost = m.lost_text();
        // (a picture that stopped: found out now, not afterwards)
        let stalled = m.stalled_text();
        // (a recording without the person's voice is an error, found out now, not afterwards)
        let mic = m.mic_text();
        // every banner there now, the first one first (the others under it: one never hides another)
        let mut all: Vec<Banner> = Vec::new();
        if let Some(t) = &silence {
            all.push(Banner { text: t.clone(), error: offer, done: false, close: None });
        } else if let Phase::Error(why) = &m.phase {
            all.push(Banner { text: why.clone(), error: true, done: false, close: None });
        }
        if let Some(t) = &lost {
            all.push(Banner { text: t.clone(), error: false, done: false, close: None });
        }
        if let Some(t) = &stalled {
            all.push(Banner { text: t.clone(), error: false, done: false, close: None });
        }
        if let Some(t) = &mic {
            all.push(Banner { text: t.clone(), error: true, done: false, close: None });
        }
        if let Some(n) = &m.notice {
            all.push(Banner { text: n.clone(), error: false, done: m.notice_is_done(), close: Some(BannerClose::Notice) });
        }
        if let Some(s) = &m.saved {
            all.push(Banner { text: s.clone(), error: false, done: true, close: Some(BannerClose::Saved) });
        }
        let first = all.first().cloned();
        let (text, error, done) = match &first {
            Some(b) => (Some(b.text.clone()), b.error, b.done),
            None => (None, false, false),
        };
        self.st.borrow_mut().banner_close = first.as_ref().and_then(|b| b.close);
        // "Got it" closes an error; the rest close with "×"
        w.banner_close.set_visible(first.as_ref().is_some_and(|b| b.close.is_some()));
        w.banner_open.set_visible(first.as_ref().is_some_and(|b| b.close == Some(BannerClose::Saved)) && m.saved_path.is_some());
        w.banner_settings.set_visible(first.as_ref().is_some_and(|b| b.close == Some(BannerClose::Notice) && is_panic_text(&b.text)));
        self.render_more_banners(all.get(1..).unwrap_or_default());
        if let Some(t) = &text {
            // (a reason shown alone, whoever made it, reads as a sentence: T62)
            w.banner_label.set_label(&cast_core::text::sentence(t));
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
        w.banner_dismiss.set_visible(error && (offer || matches!(m.phase, Phase::Error(_))));
        w.banner_relink.set_visible(!error && m.lost_text().is_some() && m.can_relink());
        w.banner_dismiss.set_label(if offer { tr("Stop the service") } else { tr("Got it") });
        w.banner.set_reveal_child(text.is_some());
        // a banner takes its height from the first row (the markers and the Program, never the second row): the
        // markers' hint keeps to one line meanwhile (its whole text in its tooltip)
        let tight = text.is_some();
        w.markers_hint.set_wrap(!tight);
        w.markers_hint.set_ellipsize(if tight { gtk::pango::EllipsizeMode::End } else { gtk::pango::EllipsizeMode::None });
    }

    /// The banners under the first: each its text, its colour and, when it can be put away, its "×".
    fn render_more_banners(self: &Rc<Self>, more: &[Banner]) {
        let w = &self.w;
        if self.st.borrow().banners_more.as_slice() == more {
            return;
        }
        self.st.borrow_mut().banners_more = more.to_vec();
        while let Some(c) = w.banner_more.first_child() {
            w.banner_more.remove(&c);
        }
        for b in more {
            let row = hbox(10);
            row.add_css_class("banner");
            if b.error {
                row.add_css_class("error");
            }
            if b.done {
                row.add_css_class("done");
            }
            let ic = crate::ui::widgets::icon(if b.done { "check" } else { "alert" }, 16, &["banner-icon"]);
            ic.set_valign(gtk::Align::Start);
            row.append(&ic);
            let l = label(&cast_core::text::sentence(&b.text), &["t12", "semibold"]);
            l.set_hexpand(true);
            // (the whole row's width: the page's labels start at their own)
            l.set_halign(gtk::Align::Fill);
            l.set_wrap(true);
            l.set_wrap_mode(gtk::pango::WrapMode::WordChar);
            l.set_max_width_chars(1);
            l.set_xalign(0.0);
            row.append(&l);
            // a recording saved opens its folder from its own banner too
            if b.close == Some(BannerClose::Saved) {
                let open = gtk::Button::builder().label(tr("Show in folder")).css_classes(["banner-ok"]).valign(gtk::Align::Start).build();
                let app = self.clone();
                open.connect_clicked(move |_| {
                    let path = app.model.borrow().saved_path.clone();
                    if let Some(p) = path {
                        crate::dialogs::reveal(app.w.window.upcast_ref(), crate::dialogs::Reveal::FileIn(p.into()));
                    }
                });
                row.append(&open);
            }
            if let Some(msg) = b.close.and_then(|c| c.msg()) {
                let x = gtk::Button::builder()
                    .child(&crate::ui::widgets::icon("close", 14, &["text2"]))
                    .css_classes(["flat", "banner-close"])
                    .valign(gtk::Align::Start)
                    .build();
                x.set_tooltip_text(Some(tr("Close")));
                let app = self.clone();
                let msg = std::cell::RefCell::new(Some(msg));
                x.connect_clicked(move |_| {
                    if let Some(m) = msg.borrow_mut().take() {
                        app.dispatch(m);
                    }
                });
                row.append(&x);
            }
            w.banner_more.append(&row);
        }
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
                add_source_row(&w.sources_list, &key, &title, &sub, gone, false);
                add_source_row(&w.first_sources, &key, &title, &sub, gone, true);
                keys.push(SourceKey::Monitor(mon.connector.clone()));
            }
            for win in &m.sources.windows {
                let (title, sub) = crate::model::window_row(win);
                let key = format!("w:{}", win.id);
                let gone = lost.contains(&key);
                add_source_row(&w.sources_list, &key, &title, &sub, gone, false);
                add_source_row(&w.first_sources, &key, &title, &sub, gone, true);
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
            // as people write them: "30", "29,9"; "NVENC · H.264"
            if live { crate::ui::widgets::decimal(s.fps) } else { dash.clone() },
            if live { s.dropped.to_string() } else { dash.clone() },
            if live && !s.encoder.is_empty() {
                let zero_copy = if s.zero_copy { format!(" · {}", tr("no copy")) } else { String::new() };
                format!("{} · {}{zero_copy}", crate::first_use::encoder_name(&s.encoder), crate::first_use::codec_text(&s.codec))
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
        // before recording, a scene that cannot be recorded now (a file gone, a window closed) says so here, with what
        // to do, before Record is pressed
        let blocked = (!self.model.borrow().is_recording())
            .then(|| {
                let sources = self.model.borrow().sources.clone();
                self.with_collection(|c| c.current().filter(|_| !c.is_single_source()).and_then(|s| crate::scenes::left_out_now(s, &sources)))
            })
            .flatten();
        self.w.file_label.set_label(blocked.as_deref().unwrap_or(&name));
        for (class, on) in [("warn-fg", blocked.is_some()), ("muted", blocked.is_none())] {
            if on {
                self.w.file_label.add_css_class(class);
            } else {
                self.w.file_label.remove_css_class(class);
            }
        }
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
        // when the next picture is read while the preview runs slow (out of focus)
        let mut next_read_ns = 0u64;
        let app = self.clone();
        glib::timeout_add_local(Duration::from_millis(33), move || {
            let now = cast_core::clock::monotonic_ns();
            if region.borrow().is_none() {
                // asked again now and then (the daemon may not be up yet, or may have been restarted)
                tries += 1;
                let has_secret = app.secret.trust().secret.is_some();
                if !opening.get() && tries % 60 == 1 && (has_secret || app.model.borrow().daemon == crate::model::DaemonState::Ready) {
                    opening.set(true);
                    let (tx, socket, cred) = (tx.clone(), app.socket.clone(), app.secret.clone());
                    std::thread::spawn(move || {
                        let _ = tx.send_blocking(crate::client::open_preview(&socket, &cred).ok());
                    });
                }
                return glib::ControlFlow::Continue;
            }
            let reg = region.borrow();
            let Some(r) = reg.as_ref() else { return glib::ControlFlow::Continue };
            // out of focus (the Performance page's choice): a picture every 100 ms, and the engine asked for pictures
            // only just after each read, so it scales and reads back about half as many
            let slow = crate::performance::preview_is_slow(app.w.window.is_active());
            if slow && now < next_read_ns {
                return glib::ControlFlow::Continue;
            }
            next_read_ns = now + crate::performance::SLOW_PREVIEW_EVERY_NS;
            if app.w.program_stack.is_mapped() || app.w.preview_stack.is_mapped() || app.w.scene_editor.is_watching() {
                r.want_until(now + if slow { crate::performance::SLOW_PREVIEW_WANT_NS } else { 2_000_000_000 });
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
        let want = self.model.borrow().consent_dialog().map(|(r, own)| (r.request_id.clone(), r.what.clone(), r.facts.clone(), own));
        let showing = self.st.borrow().dialog_request.clone();
        // the dialog shows exactly one request, as whose it is: when either changes (answered, replaced, expired) the
        // dialog does too
        if showing.is_some() && showing != want.as_ref().map(|w| (w.0.clone(), w.3)) {
            if let Some(d) = self.st.borrow_mut().dialog.take() {
                d.destroy();
            }
            let mut st = self.st.borrow_mut();
            st.dialog_request = None;
            st.dialog_countdown = None;
            st.dialog_buttons = None;
            st.dialog_deny_block = None;
            self.anim.borrow_mut().dialog_opacity.snap(0.0);
            // shown again later, the request is a new showing ("Allow" waits its second again)
            self.model.borrow_mut().dialog_hidden();
        }
        if let Some((id, what, facts, own)) = want {
            if self.st.borrow().dialog_request.is_none() {
                self.st.borrow_mut().dialog_request = Some((id.clone(), own));
                self.open_dialog(&id, &what, facts.as_ref(), own);
            }
        }
        // (an answer on its way turns the buttons off)
        self.apply_dialog_keys(Instant::now());
    }

    fn open_dialog(self: &Rc<Self>, request_id: &str, what: &str, facts: Option<&RequestFacts>, own: bool) {
        // a new showing (its arming starts now); marked new when it comes where another was just taken away
        let new = self.model.borrow_mut().dialog_shown(request_id, Instant::now());
        let kind = self.model.borrow().own_kind(request_id);
        self.dialog_enter.set(false);
        let DialogParts { window: dialog, deny, allow, countdown, deny_block, scopes, .. } = build_dialog(what, facts, own, new, kind);
        // "for how long": a real click or key only (another program must not turn "only now" into "always" under the
        // person's click on Allow), for the request on the screen
        for (scope, b) in &scopes {
            let (app, id, scope, all, me) = (self.clone(), request_id.to_string(), *scope, scopes.clone(), b.clone());
            on_real_choice(b, move || {
                for (_, o) in &all {
                    o.remove_css_class("on");
                }
                me.add_css_class("on");
                app.dispatch(Msg::ScopeChosen { request_id: id.clone(), scope });
            });
        }
        dialog.set_transient_for(Some(&self.w.window));
        // what the buttons may do comes from the model ("Allow" off for its first second, the default only for our own
        // start), applied now, when the second is over, and on every tick; the answers name the request on the screen
        allow.set_sensitive(false);
        let shown = request_id.to_string();
        let (app, id) = (self.clone(), shown.clone());
        deny.connect_clicked(move |_| app.dispatch(Msg::Deny(id.clone())));
        if let Some(b) = &deny_block {
            // like "Allow": real input only (another program must not silence a program of the person for the session)
            let (app, id) = (self.clone(), shown.clone());
            on_real_press(b, move || app.dispatch(Msg::DenyAndBlock { request_id: id.clone(), at: Instant::now() }));
        }
        // "Allow" answers real input only (a click, or Space/Enter on it): never the accessibility bus's "click"
        let (app, id) = (self.clone(), shown.clone());
        on_real_press(&allow, move || app.dispatch(Msg::Allow { request_id: id.clone(), at: Instant::now() }));
        // Esc and closing the window mean no; Enter allows only our own start (the model says when)
        let key = gtk::EventControllerKey::new();
        let (app, id) = (self.clone(), shown.clone());
        let enter = self.dialog_enter.clone();
        key.connect_key_pressed(move |c, k, _, _| {
            if k == gdk::Key::Escape {
                app.dispatch(Msg::Deny(id.clone()));
                glib::Propagation::Stop
            } else if is_enter(k) && enter.get() && c.current_event().is_some() {
                app.dispatch(Msg::Allow { request_id: id.clone(), at: Instant::now() });
                glib::Propagation::Stop
            } else {
                glib::Propagation::Proceed
            }
        });
        dialog.add_controller(key);
        // asked over a recording, it does not take the panic key's place
        crate::panic_key::listen(&dialog);
        crate::privacy::listen(&dialog);
        let (app, id) = (self.clone(), shown.clone());
        dialog.connect_close_request(move |_| {
            app.dispatch(Msg::Deny(id.clone()));
            glib::Propagation::Stop
        });
        self.w.scrim.set_visible(true);
        {
            let scrim = self.w.scrim.clone();
            dialog.connect_destroy(move |_| scrim.set_visible(false));
        }
        dialog.set_opacity(0.0);
        dialog.present();
        // the focus starts on "Deny" (a stray Enter or Space says no)
        deny.grab_focus();
        {
            let mut st = self.st.borrow_mut();
            st.dialog = Some(dialog);
            st.dialog_countdown = Some(countdown);
            st.dialog_buttons = Some((deny, allow));
            st.dialog_deny_block = deny_block;
        }
        self.apply_dialog_keys(Instant::now());
        {
            let app = self.clone();
            let arming = self.model.borrow().arming();
            glib::timeout_add_local_once(arming + Duration::from_millis(20), move || app.apply_dialog_keys(Instant::now()));
        }
        self.anim.borrow_mut().dialog_opacity.snap(0.0);
        self.anim.borrow_mut().dialog_opacity.set_target(1.0);
        self.update_countdown(Instant::now());
        self.kick();
    }

    /// Puts the dialog's buttons in the state the model gives for `now` (see [`apply_keys`]).
    fn apply_dialog_keys(&self, now: Instant) {
        let keys = self.model.borrow().dialog_keys(now);
        let st = self.st.borrow();
        if let (Some(keys), Some(dialog), Some((deny, allow))) = (keys, st.dialog.as_ref(), st.dialog_buttons.as_ref()) {
            apply_keys(dialog, deny, allow, keys, &self.dialog_enter);
            // armed with "Allow": while it waits, Tab from "Deny" never lands on it (a quick Tab+Space blocks nothing)
            if let Some(b) = &st.dialog_deny_block {
                b.set_sensitive(keys.allow);
            }
        }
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

/// Whether the service's recording is paused now, asked off the GTK thread (None: nothing records, or no answer).
async fn engine_paused() -> Option<bool> {
    let (tx, rx) = async_channel::bounded(1);
    std::thread::spawn(move || {
        let _ = tx.send_blocking(crate::obsws::engine_paused());
    });
    rx.recv().await.ok().flatten()
}

/// The service the window trusts is gone: its process ended (a pid now another's has another start).
fn trusted_gone(cred: &client::Credential) -> bool {
    cred.trust().daemon.is_some_and(|(pid, start)| client::process_start(pid) != Some(start))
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

/// A row of the Fontes list; one the recording `lost` says so (warning colour, dimmed tile) instead of its size. A
/// `read_only` row (the first use's list of what the compositor offers) is only shown: no handle, nothing to click.
fn add_source_row(list: &gtk::ListBox, key: &str, title: &str, sub: &str, lost: bool, read_only: bool) {
    use crate::ui::widgets::{icon, line_height};
    let kind = if key.starts_with("m:") { "display" } else { "window" };
    let row_box = hbox(8);
    row_box.add_css_class("source-row");
    if !read_only {
        row_box.append(&icon("drag", 12, &["dim-fg"]));
    }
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
    let row = gtk::ListBoxRow::builder().child(&row_box).activatable(!read_only).selectable(!read_only).build();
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
    let args =
        [("w", o.width.to_string()), ("h", o.height.to_string()), ("dropped", o.dropped.to_string()), ("kbps", format!("{:.0}", o.bitrate_kbps))];
    // (one dropped and many each in their own words: in Portuguese the word agrees with the number)
    let text = if o.dropped == 1 {
        trf("{w}×{h} · 1 dropped · {kbps} kbit/s", &args)
    } else {
        trf("{w}×{h} · {dropped} dropped · {kbps} kbit/s", &args)
    };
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

/// A banner as the Studio shows it: its text, whether it is an error or something that went well, and what its "×"
/// puts away (None: it stays while what it says holds).
#[derive(Clone, Debug, PartialEq)]
struct Banner {
    text: String,
    error: bool,
    done: bool,
    close: Option<BannerClose>,
}

/// What a banner's "×" puts away.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum BannerClose {
    Notice,
    Saved,
}

impl BannerClose {
    fn msg(self) -> Option<Msg> {
        Some(match self {
            BannerClose::Notice => Msg::CloseNotice,
            BannerClose::Saved => Msg::CloseSaved,
        })
    }
}

/// Whether a notice is the panic key's (its banner leads to Settings, where the safe scene is chosen).
fn is_panic_text(text: &str) -> bool {
    let panic = tr("Panic: safe scene");
    panic.split_once(':').is_some_and(|(word, _)| text.starts_with(&format!("{word}:")))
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

/// The consent dialog's widgets, before anything is connected to them.
struct DialogParts {
    window: gtk::Window,
    deny: gtk::Button,
    allow: allow_now::AllowNow,
    countdown: gtk::Label,
    /// The values of the facts kept in view (program, microphone, computer sound, source, file; then the ISO files and the
    /// replay buffer when asked), in that order.
    #[cfg_attr(not(test), allow(dead_code))]
    facts: Vec<gtk::Label>,
    /// The media files, one row each.
    #[cfg_attr(not(test), allow(dead_code))]
    media: Vec<gtk::Label>,
    /// The service's whole description, which scrolls in its own box.
    #[cfg_attr(not(test), allow(dead_code))]
    details: gtk::ScrolledWindow,
    /// The "new request" mark, when the dialog has one.
    #[cfg_attr(not(test), allow(dead_code))]
    new_mark: Option<gtk::Label>,
    /// "Deny and do not ask again": for another program's request only.
    deny_block: Option<allow_now::AllowNow>,
    /// "For how long": only now, and what the service may allow beyond it for who asks (this window: the session and
    /// always; another program: its session at most; one it cannot be sure of: nothing more).
    scopes: Vec<(Scope, gtk::Button)>,
    /// The note under "for how long": what a recording shows while it runs, or that nothing is recorded (a preview, the
    /// meters' levels).
    #[cfg_attr(not(test), allow(dead_code))]
    note: gtk::Label,
}

/// The consent dialog for a request: who asks; what is captured (the microphone, the computer's sound, the source and the
/// file, each on a line of its own that stays in view whatever the rest says, cut with "…" when long); the service's
/// whole description in a box of its own that scrolls (its scroll bar always shown); for how long; and the buttons.
/// `new`: it comes where another request was just taken away (withdrawn, replaced, expired): marked so, at the top.
/// `kind`: which of the window's own asks it is (None: another program's, always a recording).
/// The lines of what a request may capture, each (name, value, cut in the middle): who asks first (the person tells
/// their own terminal from another program), then what is captured, the whole destination (folder and file), and anything
/// more that is captured (the sounds in files of their own, the last seconds in memory) on lines of their own too. A line
/// the service says nothing for is not one of this request (the preview's asks for no sound and writes no file: its
/// "Microphone", "Desktop sound" and "File" were shown empty).
fn fact_rows(f: &RequestFacts) -> Vec<(&'static str, &str, bool)> {
    let mut rows = vec![
        (tr("Program"), f.program.as_str(), true),
        // the state first and what may be said of the device last (a virtual output): both stay in view
        (tr("Microphone"), f.mic.as_str(), true),
        (tr("Desktop sound"), f.desktop_audio.as_str(), true),
        // the programs whose sound is taken, right under the other sounds
        (tr("Programs' sound"), f.app_audio.as_str(), false),
        (tr("Source"), f.source.as_str(), false),
        (tr("File"), f.file.as_str(), true),
        (tr("ISO sound files"), f.iso_audio.as_str(), false),
        (tr("Replay buffer"), f.replay.as_str(), false),
    ];
    // (who asks and what is captured are always said, even when the service names nothing: never hidden)
    rows.retain(|(key, value, _)| !value.trim().is_empty() || [tr("Program"), tr("Source")].contains(key));
    rows
}

fn build_dialog(what: &str, facts: Option<&RequestFacts>, own: bool, new: bool, kind: Option<Asked>) -> DialogParts {
    use crate::ui::widgets::{icon, line_height, spacer};
    // the system's approval as the design draws it ("Sistema · Aprovar captura de tela", 560 px)
    let dialog = gtk::Window::builder()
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
    // a new request where another was a moment ago: said first, so a click meant for the old one is not given to it
    let new_mark = new.then(|| {
        let l = label(
            tr("NEW REQUEST — the one that was here was withdrawn or replaced. Read this one before you answer."),
            &["t12", "semibold", "coral-fg", "approve-new"],
        );
        l.set_wrap(true);
        l.set_max_width_chars(1);
        l.set_hexpand(true);
        body.append(&l);
        l
    });
    if !own {
        // not ours: the person must not approve it believing this app asked
        body.append(&label(tr("Request from another program"), &["t12", "semibold", "coral-fg"]));
    }
    body.append(&label(tr("What may be captured"), &["t12", "semibold"]));
    // what is captured, each on a line of its own, never pushed out of view by a long title or file name (cut with "…";
    // the whole text is in the description below)
    let mut fact_values = Vec::new();
    let mut media = Vec::new();
    match facts {
        Some(f) => {
            let grid = gtk::Grid::builder().row_spacing(4).column_spacing(10).css_classes(["approve-facts"]).build();
            for (row, (key, value, middle)) in fact_rows(f).into_iter().enumerate() {
                let k = gtk::Label::builder().label(key).xalign(0.0).css_classes(["t12", "semibold"]).build();
                // a long program path or destination is cut in the middle: where it lives (the start) and its name (the
                // end) stay; the whole is in the description below
                let cut = if middle { gtk::pango::EllipsizeMode::Middle } else { gtk::pango::EllipsizeMode::End };
                let v = gtk::Label::builder()
                    .label(value)
                    .use_markup(false)
                    .selectable(false)
                    .single_line_mode(true)
                    .ellipsize(cut)
                    .max_width_chars(1)
                    .hexpand(true)
                    .xalign(0.0)
                    .css_classes(["t12", "mono"])
                    .build();
                grid.attach(&k, 0, row as i32, 1, 1);
                grid.attach(&v, 1, row as i32, 1, 1);
                fact_values.push(v);
            }
            body.append(&grid);
            // the media files after everything else, each whole on a row of its own (wrapped, never cut: the service refuses
            // what would not fit), in a box that scrolls so the other rows and the buttons stay in view
            if !f.media_audio.is_empty() {
                body.append(&label(tr("Media files' sound"), &["t12", "semibold"]));
                let list = vbox(6);
                for file in &f.media_audio {
                    let v = gtk::Label::builder()
                        .label(file.as_str())
                        .use_markup(false)
                        .selectable(false)
                        .wrap(true)
                        .wrap_mode(gtk::pango::WrapMode::Char)
                        .attributes(&crate::ui::widgets::no_hyphens())
                        .max_width_chars(1)
                        .hexpand(true)
                        .xalign(0.0)
                        .css_classes(["t12", "mono"])
                        .build();
                    list.append(&v);
                    media.push(v);
                }
                let scroll = gtk::ScrolledWindow::builder()
                    .hscrollbar_policy(gtk::PolicyType::Never)
                    .vscrollbar_policy(gtk::PolicyType::Automatic)
                    .overlay_scrolling(false)
                    .propagate_natural_height(true)
                    .max_content_height(90)
                    .child(&list)
                    .css_classes(["approve-what"])
                    .build();
                body.append(&scroll);
            }
        }
        None => {
            // a service that is not ours did not say: the person is told to read it all
            let l = label(
                tr("This recording service does not say on lines of their own what it captures: read all of it below before you allow it."),
                &["t12", "coral-fg"],
            );
            l.set_wrap(true);
            l.set_max_width_chars(1);
            body.append(&l);
        }
    }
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
        // (words whole when they fit; a long name broken anywhere, never with a hyphen that is not in it)
        .wrap_mode(gtk::pango::WrapMode::WordChar)
        .attributes(&crate::ui::widgets::no_hyphens())
        .xalign(0.0)
        .halign(gtk::Align::Fill)
        .css_classes(["what", "mono"])
        .build();
    // a tall text scrolls inside its own box, its scroll bar always shown: the facts above and the buttons below stay on
    // the screen whatever the service sent
    let what_scroll = gtk::ScrolledWindow::builder()
        .hscrollbar_policy(gtk::PolicyType::Never)
        .vscrollbar_policy(gtk::PolicyType::Automatic)
        .overlay_scrolling(false)
        .propagate_natural_height(true)
        .max_content_height(if media.is_empty() { 130 } else { 80 })
        .child(&what_label)
        .css_classes(["approve-what"])
        .build();
    body.append(&what_scroll);
    let countdown = label("", &["t11", "muted"]);
    body.append(&countdown);
    // how long: only the options the service gives who asks (never a button that does nothing)
    body.append(&label(tr("For how long"), &["t12", "semibold"]));
    let seg = hbox(2);
    seg.add_css_class("approve-seg");
    seg.set_halign(gtk::Align::Start);
    let offered = facts.map(|f| f.scopes.clone()).unwrap_or_default();
    let mut scopes = Vec::new();
    for scope in std::iter::once(Scope::Once).chain(offered) {
        let (name, tip) = match scope {
            Scope::Once => (tr("Only now"), tr("This recording only.")),
            Scope::Session => (
                tr("This session"),
                if own {
                    tr("Until the recording service stops.")
                } else {
                    tr("While this program's process runs (and the recording service): another run of it asks again.")
                },
            ),
            Scope::Always => {
                (tr("Always for this app"), tr("Kalango Cast's own window, for recordings you start here by hand, until you remove it in Control."))
            }
        };
        let b = gtk::Button::builder().label(name).css_classes(["approve-opt"]).tooltip_text(tip).build();
        if scope == Scope::Once {
            b.add_css_class("on");
        }
        seg.append(&b);
        scopes.push((scope, b));
    }
    body.append(&seg);
    // why nothing longer is offered, when so (the service's words)
    if let Some(note) = facts.map(|f| f.grant_note.as_str()).filter(|n| !n.is_empty()) {
        let l = label(&trf("Only now: {why}.", &[("why", note.to_string())]), &["t11", "muted"]);
        l.set_wrap(true);
        l.set_max_width_chars(1);
        l.set_hexpand(true);
        body.append(&l);
    }
    let warn = hbox(10);
    warn.add_css_class("approve-warn");
    let dot = hbox(0);
    dot.add_css_class("approve-dot");
    dot.set_size_request(8, 8);
    dot.set_valign(gtk::Align::Start);
    warn.append(&dot);
    // what the person sees once it is allowed: a recording's red dot, or (nothing recorded) only the picture or the meters
    let wl = label(
        match kind {
            Some(Asked::Preview) => tr("Nothing is recorded: the preview only shows the picture, in this window."),
            Some(Asked::Levels) => tr("Nothing is recorded: the meters only show how loud each sound is, in this window."),
            Some(Asked::Recording) | None => {
                tr("While recording, this window shows a red dot and a timer at the top. Nothing is recorded if you deny.")
            }
        },
        &["t11", "text2"],
    );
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
    // Enter allows only our own start (the person just pressed Record); another program's request is allowed by a click
    // on the button, never by a key pressed for something else
    let keys =
        crate::ui::widgets::label(if own { tr("Tab moves · Enter allows · Esc denies") } else { tr("Tab moves · Esc denies") }, &["t11", "dim"]);
    keys.set_valign(gtk::Align::Center);
    buttons.append(&keys);
    buttons.append(&spacer());
    let deny = gtk::Button::builder().label(tr("Deny")).css_classes(["add-cancel"]).build();
    let allow = allow_widget();
    buttons.append(&deny);
    buttons.append(&allow);
    root.append(&buttons);
    // another program that asks again and again: the person can say no for the rest of the service's run
    // last in the Tab order ("Deny" first, where the focus starts), and, like "Allow", real input only
    let deny_block = (!own).then(|| {
        let b = real_press_widget(
            tr("Deny and do not ask again"),
            tr("This program is not asked again while the recording service runs. Press it with the mouse, or with Space on the keyboard"),
            "block-now",
            None,
        );
        b.set_sensitive(false);
        b.set_tooltip_text(Some(tr("This program is not asked again while the recording service runs.")));
        let row = hbox(0);
        row.add_css_class("approve-block-row");
        row.append(&spacer());
        row.append(&b);
        root.append(&row);
        b
    });
    dialog.set_child(Some(&root));
    DialogParts { window: dialog, deny, allow, countdown, facts: fact_values, media, details: what_scroll, new_mark, deny_block, scopes, note: wl }
}

/// "Allow now": not a button. A button can be pressed through the accessibility bus (AT-SPI's "click" action, which
/// activates it), by any program of the person, with nobody there; this answers only input the windowing system
/// delivers (see [`on_real_press`]). It can take the focus (Tab), and screen readers read it (its label), but it has no
/// action to press from outside: a person who needs a tool that presses buttons through accessibility allows on the
/// terminal of a service started by hand instead (`kalango-cast approve CODE`; see the README).
fn allow_widget() -> allow_now::AllowNow {
    real_press_widget(tr("Allow now"), tr("Press it with the mouse, or with Space on the keyboard"), "allow-now", Some("check"))
}

/// A control that answers real input only (see [`allow_widget`]): `label` (read by screen readers, with `description`),
/// styled `class`, with an `icon` before the label when given.
pub(crate) fn real_press_widget(label: &str, description: &str, class: &str, icon: Option<&'static str>) -> allow_now::AllowNow {
    let w = allow_now::AllowNow::new();
    w.set_focusable(true);
    w.set_valign(gtk::Align::Center);
    w.add_css_class(class);
    if let Some(name) = icon {
        w.append(&crate::ui::widgets::icon(name, 14, &["accent-on"]));
    }
    w.append(&crate::ui::widgets::label(label, &["t12", "medium"]));
    w.update_property(&[gtk::accessible::Property::Label(label), gtk::accessible::Property::Description(description)]);
    w
}

/// "Allow now"'s own widget: a plain widget, not a button (no "activate" for the accessibility bus to call), that takes
/// the focus itself (Tab reaches it; a box only passes the focus to its children) and lays its icon and label out in a
/// row.
mod allow_now {
    use gtk::glib;
    use gtk::prelude::*;
    use gtk::subclass::prelude::*;

    mod imp {
        use super::*;

        #[derive(Default)]
        pub struct AllowNow;

        #[glib::object_subclass]
        impl ObjectSubclass for AllowNow {
            const NAME: &'static str = "KalangoCastAllowNow";
            type Type = super::AllowNow;
            type ParentType = gtk::Widget;

            fn class_init(klass: &mut Self::Class) {
                klass.set_layout_manager_type::<gtk::BoxLayout>();
                klass.set_accessible_role(gtk::AccessibleRole::Group);
                klass.set_css_name("allownow");
            }
        }

        impl ObjectImpl for AllowNow {
            fn dispose(&self) {
                while let Some(child) = self.obj().first_child() {
                    child.unparent();
                }
            }
        }

        impl WidgetImpl for AllowNow {}
    }

    glib::wrapper! {
        pub struct AllowNow(ObjectSubclass<imp::AllowNow>) @extends gtk::Widget, @implements gtk::Accessible, gtk::Buildable, gtk::ConstraintTarget;
    }

    impl AllowNow {
        pub fn new() -> Self {
            let w: Self = glib::Object::new();
            if let Some(l) = w.layout_manager().and_downcast::<gtk::BoxLayout>() {
                l.set_spacing(6);
            }
            w
        }

        /// Puts `child` last in the row.
        pub fn append(&self, child: &impl IsA<gtk::Widget>) {
            child.set_parent(self);
        }
    }
}

/// Whether `k` is one of the Enter keys.
fn is_enter(k: gdk::Key) -> bool {
    matches!(k, gdk::Key::Return | gdk::Key::KP_Enter | gdk::Key::ISO_Enter)
}

/// Calls `f` when `w` is pressed by input the windowing system delivered: a primary click released inside it, or Space
/// or Enter while it has the focus. Nothing else reaches it (it has no "activate" for the accessibility bus to call).
pub(crate) fn on_real_press(w: &impl IsA<gtk::Widget>, f: impl Fn() + 'static) {
    let f = Rc::new(f);
    let click = gtk::GestureClick::builder().button(gdk::BUTTON_PRIMARY).build();
    let f2 = f.clone();
    click.connect_released(move |g, n, x, y| {
        let inside = g.widget().is_some_and(|w| w.contains(x, y));
        if n == 1 && inside && g.current_event().is_some() {
            f2();
        }
    });
    w.add_controller(click);
    let keys = gtk::EventControllerKey::new();
    keys.connect_key_pressed(move |c, k, _, _| {
        if (k == gdk::Key::space || is_enter(k)) && c.current_event().is_some() {
            f();
            glib::Propagation::Stop
        } else {
            glib::Propagation::Proceed
        }
    });
    w.add_controller(keys);
}

/// Calls `f` for a real press on the button `b` only (a click on it, or Space/Enter while it has the focus), never for
/// the accessibility bus's "click". Seen before the button's own handling (a button takes its clicks for itself, so a
/// gesture of ours behind it would never see the release).
fn on_real_choice(b: &gtk::Button, f: impl Fn() + 'static) {
    let f = Rc::new(f);
    let click = gtk::GestureClick::builder().button(gdk::BUTTON_PRIMARY).propagation_phase(gtk::PropagationPhase::Capture).build();
    let f2 = f.clone();
    click.connect_pressed(move |g, n, x, y| {
        if n == 1 && g.current_event().is_some() && g.widget().is_some_and(|w| w.contains(x, y)) {
            f2();
        }
    });
    b.add_controller(click);
    let keys = gtk::EventControllerKey::builder().propagation_phase(gtk::PropagationPhase::Capture).build();
    keys.connect_key_pressed(move |c, k, _, _| {
        if (k == gdk::Key::space || is_enter(k)) && c.current_event().is_some() {
            f();
        }
        glib::Propagation::Proceed
    });
    b.add_controller(keys);
}

/// Puts the consent dialog's buttons as `keys` says: what can be pressed ("Allow" off for its first second), and Enter
/// and the focus on "Allow" only for our own start (`enter`), the focus set once when it becomes so.
fn apply_keys(dialog: &gtk::Window, deny: &gtk::Button, allow: &allow_now::AllowNow, keys: DialogKeys, enter: &Cell<bool>) {
    allow.set_sensitive(keys.allow);
    deny.set_sensitive(keys.deny);
    if keys.allow_is_default && !enter.get() {
        allow.grab_focus();
    }
    let _ = dialog;
    enter.set(keys.allow_is_default);
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Studio mode off: a scene picked while recording goes on the air at once, unless it is on the air or a switch is
    /// under way; on, it only waits in the Preview for Switch.
    #[test]
    fn studio_mode_decides_when_a_picked_scene_goes_on_the_air() {
        assert!(switches_at_once(false, Some(0), None, 1));
        assert!(switches_at_once(false, None, None, 0));
        assert!(!switches_at_once(false, Some(1), None, 1), "already on the air");
        assert!(!switches_at_once(false, Some(0), Some(2), 1), "one switch at a time");
        assert!(!switches_at_once(true, Some(0), None, 1), "studio mode: Preview first");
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

    /// The app's end is not held by an exit handler that never returns (the NVIDIA driver's waiting on a wall-clock
    /// deadline a clock step put far away: round 33): run in a child process, which must end at once with its code.
    #[test]
    fn the_end_is_not_held_by_a_stuck_exit_handler() {
        let mut child = crate::dies_with_test(std::env::current_exe().unwrap())
            .args(["--exact", "app::tests::ends_past_a_stuck_exit_handler", "--ignored", "--test-threads=1"])
            .env_clear()
            .env("KALANGO_CAST_TEST_END", "1")
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
            .unwrap();
        let until = std::time::Instant::now() + Duration::from_secs(20);
        let status = loop {
            if let Some(status) = child.try_wait().unwrap() {
                break status;
            }
            if std::time::Instant::now() > until {
                let _ = child.kill();
                let _ = child.wait();
                panic!("the end waited for an exit handler");
            }
            std::thread::sleep(Duration::from_millis(20));
        };
        assert_eq!(status.code(), Some(7), "{status:?}");
    }

    /// The child of [`the_end_is_not_held_by_a_stuck_exit_handler`]: an exit handler that never returns, then the app's
    /// end (only there: run with the other ignored tests, it does nothing).
    #[test]
    #[ignore]
    fn ends_past_a_stuck_exit_handler() {
        if std::env::var_os("KALANGO_CAST_TEST_END").is_none() {
            return;
        }
        extern "C" fn stuck() {
            loop {
                std::thread::sleep(Duration::from_secs(1));
            }
        }
        // SAFETY: registers a plain function with no arguments as an exit handler
        unsafe { libc::atexit(stuck) };
        end_now(glib::ExitCode::from(7));
    }

    /// [`the_controls_use_the_apps_font_now`] on every run of the tests, on a private display.
    #[test]
    fn the_controls_use_the_apps_font() {
        crate::on_private_display("app::tests::the_controls_use_the_apps_font_now");
    }

    /// The buttons, the drop-down lists (closed and open) and the tooltips take the app's font as drawn (Inter 12 px;
    /// buttons Medium), never GTK's own.
    #[test]
    #[ignore = "needs a display (headless: xvfb-run -a)"]
    fn the_controls_use_the_apps_font_now() {
        crate::on_gtk(|| {
            let provider = gtk::CssProvider::new();
            provider.load_from_string(&stylesheet(false));
            gtk::style_context_add_provider_for_display(&gdk::Display::default().unwrap(), &provider, gtk::STYLE_PROVIDER_PRIORITY_USER + 1);
            let window = gtk::Window::new();
            window.add_css_class("cast");
            let col = vbox(0);
            let button = gtk::Button::builder().label("Escolher pasta…").css_classes(["studio-btn"]).build();
            let list = gtk::DropDown::from_strings(&["Trabalho", "Gamer"]);
            col.append(&button);
            col.append(&list);
            window.set_child(Some(&col));
            window.present();
            list.emit_by_name::<()>("activate", &[]);
            let ctx = glib::MainContext::default();
            let end = Instant::now() + Duration::from_secs(2);
            while Instant::now() < end {
                ctx.iteration(false);
            }
            let font = |w: &gtk::Widget| {
                let f = w.pango_context().font_description().unwrap();
                (f.family().map(|s| s.to_string()).unwrap_or_default(), f.size() / gtk::pango::SCALE, f.is_size_absolute(), f.weight())
            };
            let labels = |w: &gtk::Widget| {
                let mut out = Vec::new();
                let mut stack = vec![w.clone()];
                while let Some(w) = stack.pop() {
                    if w.is::<gtk::Label>() && w.is_mapped() {
                        out.push(w.clone());
                    }
                    let mut c = w.first_child();
                    while let Some(k) = c {
                        stack.push(k.clone());
                        c = k.next_sibling();
                    }
                }
                out
            };
            let (family, px, abs, weight) = font(&button.child().unwrap());
            assert!(family.starts_with("Inter") && px == 12 && abs, "the button: {family} {px} {abs}");
            assert_eq!(weight, gtk::pango::Weight::Medium, "the button");
            let shown = labels(list.upcast_ref());
            assert!(shown.len() >= 3, "the list closed and open: {}", shown.len());
            for l in &shown {
                let (family, px, abs, _) = font(l);
                assert!(
                    family.starts_with("Inter") && px == 12 && abs,
                    "{:?}: {family} {px} {abs}",
                    l.downcast_ref::<gtk::Label>().map(|l| l.label())
                );
            }
            // a tooltip is a window of its own (outside window.cast): the sheet names it
            let sheet = stylesheet(false);
            let tip = sheet.lines().find(|l| l.trim_start().starts_with("tooltip ")).expect("a rule for the tooltips");
            assert!(tip.contains("Inter") && tip.contains("@k_"), "{tip}");
            window.destroy();
        });
    }

    /// [`the_dialog_buttons_follow_the_model`] on every run of the tests, without the person's display: a private X
    /// server (Xvfb, `-displayfd`) and a child process of this test binary on it; without Xvfb it says so and is skipped.
    #[test]
    fn the_dialog_buttons_on_a_private_display() {
        crate::on_private_display("app::tests::the_dialog_buttons_follow_the_model");
    }

    /// The dialog's buttons follow the model: "Allow" off until the model says, and the default (Enter) only for our
    /// own start. Needs a display: [`the_dialog_buttons_on_a_private_display`] runs it on a private one; by hand,
    /// headless, with no real device: `xvfb-run -a cargo test -p kalango-cast-app -- --ignored
    /// the_dialog_buttons_follow_the_model`.
    #[test]
    #[ignore = "needs a display (headless: xvfb-run -a)"]
    fn the_dialog_buttons_follow_the_model() {
        crate::on_gtk(|| {
            let dialog = gtk::Window::new();
            let (deny, allow) = (gtk::Button::new(), allow_widget());
            let row = hbox(0);
            row.append(&deny);
            row.append(&allow);
            dialog.set_child(Some(&row));
            let enter = Cell::new(false);
            let focus_is_allow = || gtk::prelude::RootExt::focus(&dialog).as_ref() == Some(allow.upcast_ref::<gtk::Widget>());
            // the first second, whoever asked
            apply_keys(&dialog, &deny, &allow, DialogKeys { allow: false, deny: true, allow_is_default: false }, &enter);
            assert!(!allow.is_sensitive() && deny.is_sensitive());
            assert!(!enter.get() && !focus_is_allow());
            // another program's request after the second: "Allow" can be clicked, Enter never allows
            apply_keys(&dialog, &deny, &allow, DialogKeys { allow: true, deny: true, allow_is_default: false }, &enter);
            assert!(allow.is_sensitive());
            assert!(!enter.get() && !focus_is_allow());
            // our own start after the second: Enter allows, and the focus is on "Allow"
            apply_keys(&dialog, &deny, &allow, DialogKeys { allow: true, deny: true, allow_is_default: true }, &enter);
            assert!(enter.get() && focus_is_allow());
            // an answer on its way: nothing can be pressed, and Enter is nobody's
            apply_keys(&dialog, &deny, &allow, DialogKeys { allow: false, deny: false, allow_is_default: false }, &enter);
            assert!(!allow.is_sensitive() && !deny.is_sensitive());
            assert!(!enter.get());
            // "Allow" cannot be pressed from outside: it is not a button, has no button role, and activating it (what the
            // accessibility bus's "click" does to a button) does nothing
            let pressed = Rc::new(Cell::new(false));
            let p2 = pressed.clone();
            on_real_press(&allow, move || p2.set(true));
            allow.set_sensitive(true);
            assert!(!allow.is::<gtk::Button>());
            assert_ne!(allow.accessible_role(), gtk::AccessibleRole::Button);
            assert!(!allow.activate(), "nothing to activate");
            assert!(!pressed.get());
            assert!(allow.is_focusable(), "Tab reaches it");
            dialog.destroy();
            // (one test: GTK is started once per process, on one thread)
            the_facts_stay_in_view();
            the_dialog_offers_only_what_applies();
            the_note_says_whether_anything_is_recorded();
            the_grants_list_shows_and_removes();
        });
    }

    /// The note under "for how long" speaks of a recording's red dot only for a recording (ours or another program's); the
    /// window's preview and meters say nothing is recorded (they said "while recording…" on a question that records
    /// nothing).
    fn the_note_says_whether_anything_is_recorded() {
        let note = |own: bool, kind: Option<Asked>| {
            let parts = build_dialog("x", None, own, false, kind);
            let said = parts.note.label().to_string();
            parts.window.destroy();
            said
        };
        let recording = tr("While recording, this window shows a red dot and a timer at the top. Nothing is recorded if you deny.");
        assert_eq!(note(true, Some(Asked::Recording)), recording);
        assert_eq!(note(false, None), recording, "another program's request records");
        assert_eq!(note(true, Some(Asked::Preview)), tr("Nothing is recorded: the preview only shows the picture, in this window."));
        assert_eq!(note(true, Some(Asked::Levels)), tr("Nothing is recorded: the meters only show how loud each sound is, in this window."));
    }

    /// "For how long" offers only what the service gives who asks, never a button that does nothing: this window all
    /// three, another program "only now" and its session, one the service cannot be sure of "only now" (with why).
    fn the_dialog_offers_only_what_applies() {
        let offered = |scopes: Vec<Scope>, note: &str, own: bool| {
            let f = RequestFacts { program: "pid 1 · /usr/bin/x".into(), scopes, grant_note: note.into(), window: own, ..RequestFacts::default() };
            let parts = build_dialog("x", Some(&f), own, false, None);
            assert!(parts.scopes.iter().all(|(_, b)| b.is_sensitive() && b.tooltip_text().is_some()), "no decoy");
            assert!(parts.scopes.first().is_some_and(|(s, b)| *s == Scope::Once && b.has_css_class("on")), "only now, chosen");
            let got: Vec<Scope> = parts.scopes.iter().map(|(s, _)| *s).collect();
            parts.window.destroy();
            got
        };
        assert_eq!(offered(vec![Scope::Session, Scope::Always], "", true), vec![Scope::Once, Scope::Session, Scope::Always]);
        assert_eq!(offered(vec![Scope::Session], "", false), vec![Scope::Once, Scope::Session]);
        assert_eq!(offered(vec![], "it runs other programs", false), vec![Scope::Once]);
    }

    /// The Control page's list: a row per grant with "Remove" (calling the removal with its key), and the note only when
    /// there is none or the list could not be had.
    fn the_grants_list_shows_and_removes() {
        use crate::model::GrantRow;
        let panel = crate::control::GrantsPanel::new();
        let removed = Rc::new(RefCell::new(Vec::new()));
        let rows = vec![
            GrantRow {
                key: "always:window".into(),
                scope: "always".into(),
                window: true,
                levels: false,
                pid: None,
                path: String::new(),
                mic: true,
                sound: true,
                others: Vec::new(),
            },
            GrantRow {
                key: "session:process:7:9".into(),
                scope: "session".into(),
                window: false,
                levels: false,
                pid: Some(7),
                path: "/usr/bin/obs".into(),
                mic: false,
                sound: true,
                others: vec!["Firefox".into()],
            },
        ];
        let r = removed.clone();
        panel.show(&rows, None, move |k| r.borrow_mut().push(k));
        let (buttons, note) = panel.shown();
        assert_eq!((buttons.len(), note), (2, false));
        buttons[1].emit_clicked();
        assert_eq!(*removed.borrow(), vec!["session:process:7:9".to_string()]);
        panel.show(&[], None, |_| {});
        assert_eq!(panel.shown(), (Vec::new(), true));
        panel.show(&rows, Some("not the handler"), |_| {});
        assert!(panel.shown().1, "why it is missing is said");
    }

    /// The question asks only about what the request captures: the preview's says no microphone, sound or file (they were
    /// shown with nothing beside them); a recording's says each, with what is set.
    #[test]
    fn the_question_shows_only_what_the_request_captures() {
        let keys = |f: &RequestFacts| fact_rows(f).into_iter().map(|(k, _, _)| k).collect::<Vec<_>>();
        let preview = RequestFacts {
            program: "pid 7 · /usr/bin/kalango-cast-app".into(),
            source: "tela Virtual-1 (prévia)".into(),
            window: true,
            ..RequestFacts::default()
        };
        assert_eq!(keys(&preview), [tr("Program"), tr("Source")]);
        assert!(fact_rows(&preview).iter().all(|(_, v, _)| !v.is_empty()));
        let recording = RequestFacts {
            mic: "desligado".into(),
            desktop_audio: "ligado — Saída".into(),
            app_audio: "Firefox".into(),
            file: "/v/Cast 1.mp4".into(),
            ..preview.clone()
        };
        assert_eq!(keys(&recording), [tr("Program"), tr("Microphone"), tr("Desktop sound"), tr("Programs' sound"), tr("Source"), tr("File")]);
        // who asks and what is captured are said even when the service names nothing
        assert_eq!(keys(&RequestFacts::default()), [tr("Program"), tr("Source")]);
    }

    /// The real consent dialog, laid out and drawn, with the longest request a program can make (the round-4 critic's:
    /// a 255-byte file name of backslashes, a window whose app id and title are 200 backslashes each, device names of
    /// 200 backslashes): the microphone, the computer's sound, the source and the file are each on a single line, outside
    /// the description's scrolling box, and inside the dialog's visible area; "Allow" and "Deny" are too.
    fn the_facts_stay_in_view() {
        let long = |n: usize| format!("\"{}\"", "\\\\".repeat(n));
        let facts = RequestFacts {
            program: format!("pid 4194304 · {}", long(200)),
            source: format!("janela 7 ({}: {})", long(200), long(200)),
            desktop_audio: long(200),
            mic: long(200),
            file: format!("\"/{}/{}.mp4\"", "\\\\".repeat(2000), "\\\\".repeat(251)),
            iso_audio: "um por som, ao lado do arquivo (substituindo os de mesmo nome)".into(),
            replay: format!("os últimos 600 s na memória (não no disco), salvos como clipe só quando pedirem {}", long(100)),
            // and sixteen media files, each as long as the service takes
            media_audio: (0..16).map(|i| format!("LIGADO — \"/v/{i:02}{}.mkv\"", "p".repeat(291))).collect(),
            window: false,
            ..RequestFacts::default()
        };
        let what = format!(
            "Modo: arquivo novo\nArquivo: {}\nFonte: {}\nSom do computador: {}\nMicrofone: {}\nVídeo: H.264, 60 qps\nPasta: {}",
            facts.file,
            facts.source,
            facts.desktop_audio,
            facts.mic,
            long(4000)
        );
        // with the window's own style sheet, as the person sees it
        let provider = gtk::CssProvider::new();
        provider.load_from_string(&stylesheet(false));
        gtk::style_context_add_provider_for_display(&gdk::Display::default().unwrap(), &provider, gtk::STYLE_PROVIDER_PRIORITY_USER + 1);
        let parts = build_dialog(&what, Some(&facts), false, true, None);
        parts.window.present();
        let ctx = glib::MainContext::default();
        let end = Instant::now() + Duration::from_secs(3);
        while Instant::now() < end && parts.window.height() == 0 {
            ctx.iteration(false);
        }
        for _ in 0..50 {
            ctx.iteration(false);
        }
        let (w, h) = (parts.window.width() as f32, parts.window.height() as f32);
        assert_eq!(parts.media.len(), 16, "a row for each media file");
        for (m, file) in parts.media.iter().zip(&facts.media_audio) {
            assert!(m.label() == *file && !m.layout().is_ellipsized() && m.layout().line_count() > 1, "whole, wrapped: {file}");
        }
        assert!(w > 0.0 && h > 0.0, "laid out");
        assert_eq!(parts.facts.len(), 7);
        let in_view = |widget: &gtk::Widget, what: &str| {
            let b = widget.compute_bounds(&parts.window).unwrap_or_else(|| panic!("{what}: no bounds"));
            assert!(b.width() > 0.0 && b.height() > 0.0, "{what} is drawn");
            assert!(
                b.x() >= 0.0 && b.y() >= 0.0 && b.x() + b.width() <= w + 0.5 && b.y() + b.height() <= h + 0.5,
                "{what} {b:?} in the dialog {w}×{h}"
            );
            b
        };
        for (value, name) in parts.facts.iter().zip(["program", "microphone", "computer sound", "source", "file", "ISO files", "replay"]) {
            assert!(!value.is_ancestor(&parts.details), "the {name} is not in the scrolling box");
            let b = in_view(value.upcast_ref(), name);
            // one line (the rest is cut with "…", the whole is in the description)
            assert!(b.height() < 40.0, "the {name} takes one line: {b:?}");
            if name != "ISO files" {
                assert!(value.layout().is_ellipsized(), "the long {name} is cut to fit");
            }
        }
        // the program and the destination are cut in the middle (where they live and their names stay)
        assert_eq!(parts.facts[0].ellipsize(), gtk::pango::EllipsizeMode::Middle);
        assert_eq!(parts.facts[4].ellipsize(), gtk::pango::EllipsizeMode::Middle);
        // the "new request" mark, in view above the facts
        let mark = in_view(parts.new_mark.as_ref().expect("marked new").upcast_ref(), "the new request mark");
        assert!(mark.y() < parts.facts[0].compute_bounds(&parts.window).unwrap().y());
        // and they come before the description, which is the one that scrolls
        let details = in_view(parts.details.upcast_ref(), "the description box");
        let last = parts.facts.last().unwrap().compute_bounds(&parts.window).unwrap();
        assert!(last.y() + last.height() <= details.y() + 0.5, "the facts are above the description");
        assert!(parts.details.vadjustment().upper() > parts.details.vadjustment().page_size(), "the description itself scrolls");
        in_view(parts.allow.upcast_ref(), "Allow");
        in_view(parts.deny.upcast_ref(), "Deny");
        let block = parts.deny_block.as_ref().expect("another program's request");
        in_view(block.upcast_ref(), "Deny and do not ask again");
        assert!(build_dialog("x", None, true, false, Some(Asked::Recording)).deny_block.is_none(), "our own start: plain Deny only");
        // the block answers real input only, like "Allow": not a button, nothing to activate from outside
        assert!(!block.is::<gtk::Button>());
        assert_ne!(block.accessible_role(), gtk::AccessibleRole::Button);
        assert!(!block.is_sensitive(), "armed with Allow");
        assert!(!block.activate());
        // Tab order: "Deny" (where the focus starts), "Allow", the block last; while they are armed, Tab from "Deny"
        // never lands on the block (a quick Tab and Space blocks nothing)
        let focus = || gtk::prelude::RootExt::focus(&parts.window);
        parts.allow.set_sensitive(false);
        parts.deny.grab_focus();
        parts.window.child_focus(gtk::DirectionType::TabForward);
        assert_ne!(focus().as_ref(), Some(block.upcast_ref::<gtk::Widget>()), "while arming");
        parts.allow.set_sensitive(true);
        block.set_sensitive(true);
        parts.deny.grab_focus();
        parts.window.child_focus(gtk::DirectionType::TabForward);
        assert_eq!(focus().as_ref(), Some(parts.allow.upcast_ref::<gtk::Widget>()), "Allow after Deny");
        parts.window.child_focus(gtk::DirectionType::TabForward);
        assert_eq!(focus().as_ref(), Some(block.upcast_ref::<gtk::Widget>()), "the block last");
        parts.window.destroy();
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
        let base = cast_core::testing::path("kalango-cast-app-ready");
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
        let dir = cast_core::testing::path("kalango-cast-app-folder");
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
