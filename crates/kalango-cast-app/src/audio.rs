//! "Áudio (mixer completo)" (page "34 · Kalango Cast"). Kalango Cast records two sounds: the computer's (the default
//! output's monitor) and the microphone (the default input), as Opus 48 kHz in the recording. Those are the channels
//! here, with live level meters (PipeWire, 48 kHz stereo: left and right, only while the page is open and only for the
//! sounds turned on in the Studio), mute and the "Recording" and ISO routes bound to the Studio's choices. The volume,
//! solo, monitoring, voice isolation and the effects of each sound are Kalango Audio's: every place that offers them
//! opens it ([`audio_app_button`]), or says how to get it when it is not installed.

use std::ffi::OsStr;
use std::path::PathBuf;
use std::process::Command;
use std::rc::Rc;

use cast_core::{tr, trf};
use gtk::prelude::*;
use gtk::{gio, glib};

use crate::levels::{Look, Meter};
use crate::ui::widgets::{hbox, icon, label, line_height, spacer, vbox};

/// The default device's description (`wpctl`), off the GTK thread.
fn device_name(target: &str) -> Option<String> {
    let out = cast_core::fork::output(Command::new("wpctl").args(["inspect", target])).ok()?;
    let text = String::from_utf8_lossy(&out.stdout).to_string();
    text.lines().find_map(|l| l.split_once("node.description = ").map(|(_, v)| v.trim().trim_matches('"').to_string()))
}

fn wrap(text: &str, classes: &[&str]) -> gtk::Label {
    let l = label(text, classes);
    l.set_wrap(true);
    l.set_max_width_chars(1);
    l.set_hexpand(true);
    l
}

/// Kalango Audio's desktop entry (its launcher, as the system's menu opens it).
const AUDIO_ENTRY: &str = "os.kalango.Audio.desktop";
/// Kalango Audio's program.
const AUDIO_PROGRAM: &str = "kalango-audio";

/// Where Kalango Audio is on this computer.
#[derive(Clone, Debug, PartialEq)]
pub enum AudioApp {
    /// Its launcher (the desktop entry), opened as the system's menu opens it.
    Entry,
    /// Its program, found in the PATH.
    Program(PathBuf),
}

/// Kalango Audio's program in `path` (a PATH): the first `kalango-audio` there that is a file one may run.
pub fn audio_program_in(path: Option<&OsStr>) -> Option<PathBuf> {
    use std::os::unix::fs::PermissionsExt;
    std::env::split_paths(path?)
        .map(|d| d.join(AUDIO_PROGRAM))
        .find(|p| std::fs::metadata(p).is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0))
}

/// Where Kalango Audio is (looked at each time: installed while the app runs, it is found at the next click).
pub fn find_audio_app() -> Option<AudioApp> {
    if gio::DesktopAppInfo::new(AUDIO_ENTRY).is_some() {
        return Some(AudioApp::Entry);
    }
    audio_program_in(std::env::var_os("PATH").as_deref()).map(AudioApp::Program)
}

/// Opens Kalango Audio in its own window (it runs on its own: closing Kalango Cast does not close it); why not.
pub fn open_audio_app(app: &AudioApp, from: &gtk::Widget) -> Result<(), String> {
    match app {
        AudioApp::Entry => {
            let info = gio::DesktopAppInfo::new(AUDIO_ENTRY).ok_or_else(|| tr("Kalango Audio is not installed.").to_string())?;
            let ctx = from.display().app_launch_context();
            info.launch(&[], Some(&ctx)).map_err(|e| e.message().to_string())
        }
        AudioApp::Program(bin) => {
            let mut cmd = Command::new(bin);
            let mut child = cast_core::fork::spawn(&mut cmd).map_err(|e| cast_core::text::humane(&e.to_string()))?;
            // the app runs on its own; this thread waits for it (no zombie)
            std::thread::spawn(move || {
                let _ = child.wait();
            });
            Ok(())
        }
    }
}

/// What a place that offers Kalango Audio's controls says when it is not installed.
pub fn how_to_get_audio() -> &'static str {
    tr("Kalango Audio is not installed. It sets each sound's volume, solo and headphones, isolates the voice and applies the effects (equalizer, compressor, gate, ducking, delay, input gain) before the sound reaches the recording. On KalangoOS it is in the Central de Apps; elsewhere, github.com/kalangoos/kalango-audio (./install.sh).")
}

/// How Kalango Audio is found: on this computer, or (the tests) their own.
type FindAudioApp = Rc<dyn Fn() -> Option<AudioApp>>;

thread_local! {
    /// The widgets shown only with Kalango Audio installed (true) or only without it (false), and how it is found.
    static WITH_AUDIO_APP: std::cell::RefCell<Vec<(glib::WeakRef<gtk::Widget>, bool, FindAudioApp)>> = std::cell::RefCell::default();
}

/// `w` is shown only while Kalango Audio is installed (`with`), or only while it is not: as it is now, and again
/// whenever one of these widgets comes on screen (installed or removed while the app runs, it shows at once).
pub fn show_with_audio_app(w: &impl IsA<gtk::Widget>, with: bool) {
    show_with_audio_app_found(w.upcast_ref(), with, Rc::new(find_audio_app));
}

fn show_with_audio_app_found(w: &gtk::Widget, with: bool, find: FindAudioApp) {
    w.set_visible(find().is_some() == with);
    WITH_AUDIO_APP.with(|v| v.borrow_mut().push((w.downgrade(), with, find)));
    w.connect_map(|_| {
        // (each one shown as Kalango Audio is now: one coming on screen looks for all)
        let all: Vec<(gtk::Widget, bool, FindAudioApp)> = WITH_AUDIO_APP.with(|v| {
            let mut v = v.borrow_mut();
            v.retain(|(w, _, _)| w.upgrade().is_some());
            v.iter().filter_map(|(w, with, find)| w.upgrade().map(|w| (w, *with, find.clone()))).collect()
        });
        for (w, with, find) in all {
            w.set_visible(find().is_some() == with);
        }
    });
}

/// A line where Kalango Audio's buttons would be, shown only while it is not installed: `text` says why they are not.
pub fn without_audio_app_note(text: &str) -> gtk::Label {
    let note = wrap(text, &["t11", "muted"]);
    note.set_widget_name("audio-app-missing");
    show_with_audio_app(&note, false);
    note
}

/// The sound a Kalango Audio button is about, and where it is there. Kalango Audio opens on no sound of its own: it takes
/// no argument, D-Bus call or address that would pick a session or a block (its window opens on its sessions, and it
/// runs one copy per start), so the button says which block to open.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AudioPlace {
    Mic,
    Computer,
    Both,
}

impl AudioPlace {
    /// Where the sound is in Kalango Audio (its blocks' names as it shows them).
    pub fn there(self) -> &'static str {
        match self {
            AudioPlace::Mic => tr(
                "In Kalango Audio, the microphone is the “Microphone or input” block of your session: open the session and pick that block (Kalango Cast cannot open it there for you).",
            ),
            AudioPlace::Computer => tr(
                "In Kalango Audio, the computer's sound is the “System sound” block of your session: open the session and pick that block (Kalango Cast cannot open it there for you).",
            ),
            AudioPlace::Both => tr(
                "In Kalango Audio, the microphone is the “Microphone or input” block of your session and the computer's sound its “System sound” block: open the session and pick the block (Kalango Cast cannot open it there for you).",
            ),
        }
    }
}

/// A button that opens Kalango Audio (`text` beside `icon_name`; `what`: what is done there, for the tooltip), shown
/// only while it is installed (a page says why it is not with [`without_audio_app_note`]). It says where `place` is
/// there: in its tooltip, and once Kalango Audio is opening, in a note by the button that stays until it is closed (the
/// window that opens takes the focus). Removed meanwhile, the click says how to get it, in that note; a failed start
/// says why there too.
pub fn audio_app_button(text: &str, icon_name: &'static str, what: &str, place: AudioPlace, classes: &[&str]) -> gtk::Button {
    audio_app_button_with(text, icon_name, what, place, classes, Rc::new(find_audio_app))
}

/// [`audio_app_button`], finding Kalango Audio with `find` (the tests' own).
fn audio_app_button_with(text: &str, icon_name: &'static str, what: &str, place: AudioPlace, classes: &[&str], find: FindAudioApp) -> gtk::Button {
    let inner = hbox(6);
    inner.append(&icon(icon_name, 14, &["text2"]));
    let l = label(text, &["t12", "medium"]);
    l.set_ellipsize(gtk::pango::EllipsizeMode::End);
    inner.append(&l);
    let b = gtk::Button::builder().child(&inner).css_classes(classes.iter().copied().chain(["audio-app"]).collect::<Vec<_>>()).build();
    b.set_tooltip_text(Some(&format!("{}\n{}", trf("Opens Kalango Audio: {what}", &[("what", what.to_string())]), place.there())));
    b.update_property(&[gtk::accessible::Property::Label(text)]);
    let pop = gtk::Popover::new();
    pop.set_parent(&b);
    pop.set_widget_name("audio-app-said");
    let row = hbox(4);
    let said = wrap("", &["t12"]);
    said.set_max_width_chars(48);
    said.set_margin_top(10);
    said.set_margin_bottom(10);
    said.set_margin_start(12);
    row.append(&said);
    let close = gtk::Button::builder().child(&icon("close", 12, &["text2"])).css_classes(["flat"]).valign(gtk::Align::Start).build();
    close.set_tooltip_text(Some(tr("Close")));
    close.set_margin_top(4);
    close.set_margin_end(4);
    {
        let pop = pop.downgrade();
        close.connect_clicked(move |_| {
            if let Some(p) = pop.upgrade() {
                p.popdown();
            }
        });
    }
    row.append(&close);
    pop.set_child(Some(&row));
    show_with_audio_app_found(b.upcast_ref(), true, find.clone());
    b.connect_clicked(move |b| {
        let (text, stays) = match find() {
            Some(app) => match open_audio_app(&app, b.upcast_ref()) {
                Ok(()) => (place.there().to_string(), true),
                Err(why) => (trf("Kalango Audio did not start: {why}", &[("why", why)]), false),
            },
            None => (how_to_get_audio().to_string(), false),
        };
        said.set_label(&text);
        // (where to go in Kalango Audio stays while its window comes up and takes the focus: closed by its ×)
        pop.set_autohide(!stays);
        close.set_visible(stays);
        said.set_margin_end(if stays { 0 } else { 12 });
        crate::ui::widgets::popup_inward(&pop, b);
    });
    b
}

/// One channel strip as the design draws it (176 × 574): (strip, device label, meter, dB label, mute button). The
/// volume, solo, monitoring and effects are Kalango Audio's: the strip opens it.
fn strip(title: &str, ic: &'static str, place: AudioPlace) -> (gtk::Box, gtk::Label, Rc<Meter>, gtk::Label, gtk::ToggleButton) {
    let s = vbox(0);
    s.add_css_class("mix-strip");
    // the design's 176 × 574 (a size request counts the border, as the design does)
    s.set_size_request(176, 574);
    s.set_hexpand(false);
    s.set_vexpand(false);
    s.set_valign(gtk::Align::Start);
    let h = hbox(6);
    h.append(&icon(ic, 14, &["teal-fg"]));
    let t = label(title, &["t12", "semibold"]);
    line_height(&t, 15);
    h.append(&t);
    s.append(&h);
    let dev = label("", &["t11", "muted"]);
    line_height(&dev, 13);
    dev.set_ellipsize(gtk::pango::EllipsizeMode::End);
    dev.set_max_width_chars(1);
    dev.set_hexpand(true);
    dev.set_margin_top(6);
    s.append(&dev);
    // the meter and its scale: the scale's labels start 4 px above the meter (their middles sit on the levels)
    let body = hbox(0);
    body.set_margin_top(7);
    // the meter's spacers grow inside the meter only: the strip keeps the design's spacing below it
    body.set_vexpand(false);
    let meter = Meter::new(Look::Tall);
    meter.root.set_margin_start(12);
    meter.root.set_margin_top(4);
    body.append(&meter.root);
    let scale = vbox(39);
    scale.set_margin_start(24);
    for t in ["+6", "0", "−12", "−24", "−48"] {
        let l = label(t, &["t10", "dim", "mono"]);
        line_height(&l, 13);
        scale.append(&l);
    }
    body.append(&scale);
    s.append(&body);
    let db = label("—", &["t12", "medium", "mono"]);
    line_height(&db, 16);
    db.set_halign(gtk::Align::Start);
    db.set_margin_start(12);
    db.set_margin_top(8);
    s.append(&db);
    let btns = hbox(6);
    btns.set_margin_top(10);
    let mute = gtk::ToggleButton::builder()
        .label("M")
        .css_classes(["mix-btn"])
        .tooltip_text(tr("Mute: this sound is not recorded (the Studio's switch)"))
        .build();
    btns.append(&mute);
    let more = audio_app_button(
        tr("Kalango Audio"),
        "sliders",
        tr("this sound's volume, solo, headphones, voice isolation and effects"),
        place,
        &["mix-btn"],
    );
    more.set_hexpand(true);
    btns.append(&more);
    s.append(&btns);
    // (and where: Kalango Audio opens on no sound of its own)
    let what = wrap(
        if place == AudioPlace::Mic {
            tr("Volume, solo, headphones, voice isolation and effects are set in Kalango Audio, in its “Microphone or input” block.")
        } else {
            tr("Volume, solo, headphones, voice isolation and effects are set in Kalango Audio, in its “System sound” block.")
        },
        &["t11", "muted"],
    );
    what.set_margin_top(10);
    s.append(&what);
    (s, dev, meter, db, mute)
}

/// The page. `desktop` and `mic` are the Studio's sound switches (what the recording takes).
/// `now`: the line that says what the recording in progress captures (filled by the window from its status; hidden when
/// nothing records), above the routes, which are the next recording's choices.
pub fn page(desktop: gtk::Switch, mic: gtk::Switch, iso: gtk::CheckButton, now: gtk::Label, mute_now: [gtk::ToggleButton; 2]) -> gtk::Box {
    let root = vbox(0);
    root.add_css_class("after-page");
    let head = hbox(8);
    head.add_css_class("after-head");
    let titles = vbox(3);
    titles.set_valign(gtk::Align::Center);
    let title = label(tr("Audio"), &["t16", "semibold"]);
    line_height(&title, 19);
    titles.append(&title);
    titles.append(&crate::ui::widgets::subtitle(tr(
        "What the recording takes: the computer's sound and the microphone · the full mixer is Kalango Audio",
    )));
    head.append(&titles);
    head.append(&spacer());
    let chip = hbox(6);
    chip.add_css_class("perf-chip");
    chip.set_valign(gtk::Align::Center);
    chip.append(&label(tr("48 kHz · Opus in 20 ms packets"), &["t11", "medium"]));
    head.append(&chip);
    let open = audio_app_button(
        tr("Open in Kalango Audio"),
        "sliders",
        tr("each sound's volume, solo, headphones, voice isolation and effects"),
        AudioPlace::Both,
        &["after-btn"],
    );
    open.set_valign(gtk::Align::Center);
    head.append(&open);
    root.append(&head);
    let line = hbox(0);
    line.add_css_class("hline");
    root.append(&line);

    let body = hbox(0);
    body.set_vexpand(true);
    let left = vbox(16);
    left.add_css_class("after-left");
    left.add_css_class("mix-left");
    left.set_hexpand(true);
    let channels = hbox(12);
    channels.set_valign(gtk::Align::Start);
    let (s_mic, mic_dev, mic_meter, mic_db, mic_mute) = strip(tr("Microphone"), "mic", AudioPlace::Mic);
    let (s_desk, desk_dev, desk_meter, desk_db, desk_mute) = strip(tr("Computer sound"), "volume", AudioPlace::Computer);
    s_mic.add_css_class("selected");
    channels.append(&s_mic);
    channels.append(&s_desk);
    let more = vbox(8);
    more.add_css_class("mix-more");
    more.set_size_request(176, 574);
    more.set_hexpand(false);
    more.set_valign(gtk::Align::Start);
    more.append(&wrap(tr("Other sounds (a call, a song, a browser tab, chat alerts) are channels of Kalango Audio; the recording takes the computer's sound, which includes them."), &["t11", "muted"]));
    channels.append(&more);
    left.append(&channels);
    // "Show levels" while the person has not allowed the meters to read the sounds
    let levels_place = hbox(0);
    left.append(&levels_place);

    // routes
    let routes = vbox(0);
    routes.add_css_class("perf-panel");
    routes.set_vexpand(true);
    let rh = hbox(37);
    let rt = label(tr("Where each sound goes"), &["t13", "semibold"]);
    line_height(&rt, 16);
    rh.append(&rt);
    let rs = label(
        tr("Recording is the Studio's switch; ISO puts each sound in a file of its own; the live takes what is recorded; the headphones are Kalango Audio's"),
        &["t11", "muted"],
    );
    rs.set_ellipsize(gtk::pango::EllipsizeMode::End);
    rs.set_valign(gtk::Align::End);
    rh.append(&rs);
    routes.append(&rh);
    now.set_xalign(0.0);
    now.set_wrap(true);
    now.set_visible(false);
    routes.append(&now);
    let grid = gtk::Grid::builder().row_spacing(10).build();
    grid.set_margin_top(16);
    let names = vbox(0);
    names.set_size_request(226, -1);
    grid.attach(&names, 0, 0, 1, 1);
    let mut heads = Vec::new();
    for (j, t) in [tr("Streaming"), tr("Recording · program"), tr("Own ISO track")].iter().enumerate() {
        let l = label(t, &["t11", "semibold", "text2"]);
        line_height(&l, 13);
        l.set_size_request(255, -1);
        l.set_margin_bottom(1);
        heads.push(l.clone());
        if j == 2 {
            // the ISO column is one choice for every sound: its name turns it on and off too
            let head = gtk::Button::builder().child(&l).css_classes(["route-head"]).halign(gtk::Align::Start).build();
            head.set_tooltip_text(Some(tr("Each sound also in a file of its own next to the recording (Opus, the same clock).")));
            let iso = iso.clone();
            head.connect_clicked(move |_| iso.set_active(!iso.is_active()));
            grid.attach(&head, j as i32 + 1, 0, 1, 1);
        } else {
            grid.attach(&l, j as i32 + 1, 0, 1, 1);
        }
    }
    // the design's columns (226 + 3 × 255 px) where the window has room (the side panel beside the page); narrower,
    // they share what there is, so the page never asks for more than the window
    {
        let names = names.downgrade();
        let heads: Vec<_> = heads.iter().map(|l| l.downgrade()).collect();
        crate::ui::widgets::on_window_width(move |w| {
            let wide = w >= SIDE_BY_SIDE;
            if let Some(names) = names.upgrade() {
                names.set_size_request(if wide { 226 } else { 150 }, -1);
            }
            for l in heads.iter().filter_map(|l| l.upgrade()) {
                l.set_size_request(if wide { 255 } else { 150 }, -1);
            }
        });
    }
    for (i, (name, sw)) in [(tr("Microphone"), &mic), (tr("Computer sound"), &desktop)].into_iter().enumerate() {
        let n = label(name, &["t12"]);
        line_height(&n, 16);
        grid.attach(&n, 0, i as i32 + 1, 1, 1);
        for j in 0..3 {
            let c = gtk::CheckButton::new();
            c.add_css_class("route-box");
            // the whole cell takes the click, not only the little box
            c.set_halign(gtk::Align::Fill);
            if j == 0 {
                // the live takes the recording's sounds, mixed into one: what it carries is what is recorded (shown,
                // set by the recording's switch)
                sw.bind_property("active", &c, "active").sync_create().build();
                c.set_sensitive(false);
            } else if j == 1 {
                sw.bind_property("active", &c, "active").bidirectional().sync_create().build();
            } else {
                // the engine writes every sound of the recording to its own file, or none: one choice for both
                iso.bind_property("active", &c, "active").bidirectional().sync_create().build();
                c.set_tooltip_text(Some(tr("Each sound also in a file of its own next to the recording (Opus, the same clock).")));
            }
            grid.attach(&c, j + 1, i as i32 + 1, 1, 1);
        }
    }
    routes.append(&grid);
    left.append(&routes);
    body.append(&left);

    // the selected channel's chain
    let right = vbox(0);
    right.add_css_class("mix-side");
    // 420 with its left border; it never takes the room the strips need (its wrapped texts would ask to grow)
    right.set_size_request(420, -1);
    right.set_hexpand(false);
    let rt = label(tr("Microphone"), &["t14", "semibold"]);
    line_height(&rt, 17);
    right.append(&rt);
    let chain = wrap(tr("Chain: capture → Opus 48 kHz, with no effects in Kalango Cast."), &["t11", "muted"]);
    line_height(&chain, 13);
    chain.set_margin_top(3);
    right.append(&chain);
    // what Kalango Audio does with this sound, said as it is (it is set there, never here), and the way to it
    let there = vbox(6);
    there.add_css_class("mix-iso");
    there.set_margin_top(13);
    let tt = label(tr("In Kalango Audio"), &["t12", "semibold"]);
    line_height(&tt, 15);
    there.append(&tt);
    for t in [
        tr("Voice isolation in real time: removes keyboard, fan and echo before the sound reaches the recording"),
        tr("Equalizer, compressor, gate, ducking and delay"),
        tr("Input gain and the volume of each sound"),
        tr("Solo and headphones (monitoring)"),
        tr("Other sounds (a call, a song, a browser tab) as channels of their own"),
    ] {
        let r = hbox(8);
        let dot = label("·", &["t12", "muted"]);
        dot.set_valign(gtk::Align::Start);
        r.append(&dot);
        r.append(&wrap(t, &["t11", "text2"]));
        there.append(&r);
    }
    let go = audio_app_button(tr("Open in Kalango Audio"), "sliders", tr("the microphone's chain"), AudioPlace::Mic, &["after-btn", "primary"]);
    go.set_halign(gtk::Align::Start);
    go.set_margin_top(6);
    there.append(&go);
    // without it: no button that cannot open it, and why
    let missing = without_audio_app_note(how_to_get_audio());
    missing.set_margin_top(6);
    there.append(&missing);
    right.append(&there);
    body.append(&right);
    root.append(&body);
    crate::ui::widgets::reflow(&body, SIDE_BY_SIDE, vec![(right.clone().upcast(), 420)]);

    // M: while the recording takes this sound, it silences it now (the Studio's Mute, shown then); else it is the
    // Studio's switch off (the next recording)
    for (m, sw, now) in [(&mic_mute, &mic, &mute_now[1]), (&desk_mute, &desktop, &mute_now[0])] {
        mute_button(m, sw, now);
    }
    // device names
    {
        let (mic_dev, desk_dev) = (mic_dev.clone(), desk_dev.clone());
        let (tx, rx) = async_channel::bounded::<(Option<String>, Option<String>)>(1);
        std::thread::spawn(move || {
            let _ = tx.send_blocking((device_name("@DEFAULT_AUDIO_SOURCE@"), device_name("@DEFAULT_AUDIO_SINK@")));
        });
        glib::spawn_future_local(async move {
            if let Ok((m, d)) = rx.recv().await {
                mic_dev.set_label(&m.map(|s| cast_core::text::escape_unsafe(&s)).unwrap_or_else(|| tr("Default input").into()));
                desk_dev.set_label(
                    &d.map(|s| trf("Monitor of {name}", &[("name", cast_core::text::escape_unsafe(&s))]))
                        .unwrap_or_else(|| tr("Default output").into()),
                );
            }
        });
    }
    // meters while the page is open, only for the sounds the Studio takes
    crate::levels::watch(root.upcast_ref(), &mic, &desktop, (mic_meter, mic_db), (desk_meter, desk_db), &levels_place);
    root
}

/// `m` ("M") is the Studio's Mute `now` while it is shown (a recording takes the sound: silence now), else the switch
/// `sw` off (the next recording); it shows which one it is.
fn mute_button(m: &gtk::ToggleButton, sw: &gtk::Switch, now: &gtk::ToggleButton) {
    let syncing = Rc::new(std::cell::Cell::new(false));
    let show: Rc<dyn Fn()> = {
        let (m, sw, now, syncing) = (m.clone(), sw.clone(), now.clone(), syncing.clone());
        Rc::new(move || {
            let recording = now.is_visible();
            let want = if recording { now.is_active() } else { !sw.is_active() };
            if m.is_active() != want {
                syncing.set(true);
                m.set_active(want);
                syncing.set(false);
            }
            m.set_tooltip_text(Some(if recording {
                tr("Silence in place of this sound in the recording and on the live, until you turn it back on")
            } else {
                tr("Mute: this sound is not recorded (the Studio's switch)")
            }));
        })
    };
    show();
    let s = show.clone();
    sw.connect_active_notify(move |_| s());
    let s = show.clone();
    now.connect_active_notify(move |_| s());
    now.connect_visible_notify(move |_| show());
    let (sw, now) = (sw.clone(), now.clone());
    m.connect_toggled(move |m| {
        if syncing.get() {
            return;
        }
        if now.is_visible() {
            now.set_active(m.is_active());
        } else {
            sw.set_active(!m.is_active());
        }
    });
}

/// From this window width the side panel stands beside the page (below, under it) and the routes keep the design's
/// columns (a window's width: the rail and the paddings counted, the page fits in it; the test `no_page_asks_for_more_than_the_window` holds it).
const SIDE_BY_SIDE: i32 = 1540;

/// The page's rules.
pub const CSS: &str = r#"
.mix-strip { padding: 8px 11px 0 11px; border-radius: 6px; background: @k_surface; border: 1px solid @k_border; }
.mix-strip.selected { border-color: @k_accent; }
.mix-row { min-height: 24px; padding: 0 8px; border-radius: 4px; background: @k_surface2; border: 1px solid @k_border; }
.mix-left { padding-top: 16px; }
.mix-side { padding: 14px 16px 14px 15px; background: @k_base; border-left: 1px solid @k_border; }
.mix-iso { padding: 9px 13px 7px 11px; border-radius: 6px; background: @k_surface; border: 1px solid @k_border; }
checkbutton.route-box { padding: 0; min-height: 0; min-width: 0; }
button.route-head { background: transparent; border: none; box-shadow: none; padding: 0; min-height: 0; border-radius: 4px; }
button.route-head:hover label { color: @k_text; }
.mix-more { padding: 10px 12px; border-radius: 6px; border: 1px dashed @k_border; }
button.mix-btn, togglebutton.mix-btn, button.mix-btn:checked { min-height: 24px; min-width: 0; padding: 0 8px; border-radius: 4px; background: @k_surface2; border: 1px solid @k_border; box-shadow: none; font-size: 11px; font-weight: 600; }
button.mix-btn:checked { background: @k_coral; color: @k_accent_fg; border-color: @k_coral; }
scale:disabled { opacity: 0.4; }
"#;

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    /// Kalango Audio's program is the first `kalango-audio` in the PATH that is a file one may run.
    #[test]
    fn kalango_audio_is_found_only_where_it_can_run() {
        let dir = cast_core::testing::path("audio-app-path");
        let (a, b) = (dir.join("a"), dir.join("b"));
        std::fs::create_dir_all(&a).unwrap();
        std::fs::create_dir_all(b.join(AUDIO_PROGRAM)).unwrap();
        // not runnable, a folder of that name: neither is it
        std::fs::write(a.join(AUDIO_PROGRAM), "#!/bin/sh\n").unwrap();
        let path = std::env::join_paths([&a, &b]).unwrap();
        assert_eq!(audio_program_in(Some(&path)), None);
        std::fs::set_permissions(a.join(AUDIO_PROGRAM), std::fs::Permissions::from_mode(0o755)).unwrap();
        assert_eq!(audio_program_in(Some(&path)), Some(a.join(AUDIO_PROGRAM)));
        assert_eq!(audio_program_in(None), None);
    }

    /// [`m_silences_now_while_recording_now`] on every run of the tests, on a private display.
    #[test]
    fn m_silences_now_while_recording() {
        crate::on_private_display("audio::tests::m_silences_now_while_recording_now");
    }

    /// "M": the Studio's switch off before recording; while the recording takes the sound (its Mute shown), the Mute
    /// itself (silence now), the switch left as it was; it shows the Mute's state then.
    #[test]
    #[ignore = "needs a display (headless: xvfb-run -a)"]
    fn m_silences_now_while_recording_now() {
        crate::on_gtk(|| {
            let (m, sw, now) = (gtk::ToggleButton::new(), gtk::Switch::new(), gtk::ToggleButton::new());
            sw.set_active(true);
            now.set_visible(false);
            mute_button(&m, &sw, &now);
            assert!(!m.is_active());
            m.set_active(true);
            assert!(!sw.is_active(), "before recording: the switch off");
            m.set_active(false);
            assert!(sw.is_active());
            // recording: the Mute shows
            now.set_visible(true);
            m.set_active(true);
            assert!(now.is_active(), "silenced now");
            assert!(sw.is_active(), "the switch stays");
            now.set_active(false);
            assert!(!m.is_active(), "it shows the Mute's state");
        });
    }

    /// [`the_iso_column_turns_on_by_its_name_or_its_cells_now`] on every run of the tests, on a private display.
    #[test]
    fn the_iso_column_turns_on_by_its_name_or_its_cells() {
        crate::on_private_display("audio::tests::the_iso_column_turns_on_by_its_name_or_its_cells_now");
    }

    /// "Own ISO track": its name turns the ISO files on and off, and each of its cells takes the click across the
    /// column (not only on the little box); every place shows the same choice, the Studio's.
    #[test]
    #[ignore = "needs a display (headless: xvfb-run -a)"]
    fn the_iso_column_turns_on_by_its_name_or_its_cells_now() {
        crate::on_gtk(|| {
            let iso = gtk::CheckButton::new();
            let mutes = [gtk::ToggleButton::new(), gtk::ToggleButton::new()];
            let root = page(gtk::Switch::new(), gtk::Switch::new(), iso.clone(), gtk::Label::new(None), mutes);
            let mut all = Vec::new();
            let mut stack = vec![root.clone().upcast::<gtk::Widget>()];
            while let Some(w) = stack.pop() {
                let mut c = w.first_child();
                while let Some(k) = c {
                    stack.push(k.clone());
                    c = k.next_sibling();
                }
                all.push(w);
            }
            let head = all
                .iter()
                .find_map(|w| w.downcast_ref::<gtk::Button>().filter(|b| b.has_css_class("route-head")).cloned())
                .expect("the ISO column's name");
            head.emit_clicked();
            assert!(iso.is_active(), "on by its name");
            let cells: Vec<gtk::CheckButton> =
                all.iter().filter_map(|w| w.downcast_ref::<gtk::CheckButton>().filter(|c| c.has_css_class("route-box")).cloned()).collect();
            assert_eq!(cells.len(), 6);
            assert!(cells.iter().all(|c| c.halign() == gtk::Align::Fill), "each cell takes the click across its column");
            let iso_cells: Vec<_> = cells.iter().filter(|c| c.is_sensitive() && c.tooltip_text().is_some()).collect();
            assert_eq!(iso_cells.len(), 2);
            assert!(iso_cells.iter().all(|c| c.is_active()));
            iso_cells[1].set_active(false);
            assert!(!iso.is_active() && !iso_cells[0].is_active(), "one choice for both");
            head.emit_clicked();
            assert!(iso.is_active());
        });
    }

    /// Each place names its block as Kalango Audio shows it: the microphone, its “Microphone or input”; the computer's
    /// sound, its “System sound”; both, both.
    #[test]
    fn each_button_says_which_block_is_its_sound_in_kalango_audio() {
        let (mic, system) = (tr("“Microphone or input”"), tr("“System sound”"));
        assert!(AudioPlace::Mic.there().contains(mic) && !AudioPlace::Mic.there().contains(system));
        assert!(AudioPlace::Computer.there().contains(system) && !AudioPlace::Computer.there().contains(mic));
        assert!(AudioPlace::Both.there().contains(mic) && AudioPlace::Both.there().contains(system));
    }

    /// The button shows only with Kalango Audio there (a line says why it is not, in its place), and again as soon as
    /// one of them comes on screen after it was installed; it opens Kalango Audio (its program runs) and says which
    /// block is the sound there, in a note that stays (Kalango Audio's window takes the focus) until its × closes it;
    /// removed meanwhile, the click says how to get it (nothing runs); a program that cannot start says why.
    #[test]
    #[ignore = "needs a display: DISPLAY (the button is built)"]
    fn the_button_opens_kalango_audio_or_says_how_to_get_it() {
        crate::gtk_thread::on_gtk(|| {
            let dir = cast_core::testing::path("audio-app-button");
            std::fs::create_dir_all(&dir).unwrap();
            let marker = dir.join("ran");
            let fake = dir.join(AUDIO_PROGRAM);
            std::fs::write(&fake, format!("#!/bin/sh\necho opened > '{}'\n", marker.display())).unwrap();
            std::fs::set_permissions(&fake, std::fs::Permissions::from_mode(0o755)).unwrap();
            let window = gtk::Window::new();
            let row = hbox(0);
            let found: Rc<std::cell::RefCell<Option<AudioApp>>> = Rc::default();
            let f2 = found.clone();
            let b = audio_app_button_with("Kalango Audio", "sliders", "x", AudioPlace::Mic, &[], Rc::new(move || f2.borrow().clone()));
            // said before the click too
            assert!(b.tooltip_text().unwrap().ends_with(AudioPlace::Mic.there()), "{:?}", b.tooltip_text());
            let f3 = found.clone();
            let note = wrap("why", &[]);
            show_with_audio_app_found(note.upcast_ref(), false, Rc::new(move || f3.borrow().clone()));
            row.append(&b);
            row.append(&note);
            window.set_child(Some(&row));
            window.present();
            let settle = || {
                let ctx = glib::MainContext::default();
                let end = std::time::Instant::now() + std::time::Duration::from_millis(150);
                while std::time::Instant::now() < end {
                    ctx.iteration(false);
                }
            };
            settle();
            // not installed: no button, the line says why
            assert!(!b.is_visible() && note.is_visible());
            // installed meanwhile: shown when the page comes back on screen
            *found.borrow_mut() = Some(AudioApp::Program(fake.clone()));
            row.set_visible(false);
            settle();
            row.set_visible(true);
            settle();
            assert!(b.is_visible() && !note.is_visible(), "found when it comes on screen again");
            // removed while shown: the click says how to get it
            *found.borrow_mut() = None;
            let pop = || {
                let mut c = b.first_child();
                while let Some(w) = c {
                    if let Ok(p) = w.clone().downcast::<gtk::Popover>() {
                        return p;
                    }
                    c = w.next_sibling();
                }
                panic!("the button's popover")
            };
            let row_of = || pop().child().and_downcast::<gtk::Box>().unwrap();
            let said = || row_of().first_child().and_downcast::<gtk::Label>().unwrap().label().to_string();
            let close = || row_of().last_child().and_downcast::<gtk::Button>().unwrap();
            // not installed: how to get it, and nothing runs
            b.emit_clicked();
            assert!(pop().is_visible() && pop().is_autohide() && !close().is_visible());
            assert_eq!(said(), how_to_get_audio());
            assert!(!marker.exists());
            pop().popdown();
            // installed: it runs, and where the microphone is there is said, until it is closed
            *found.borrow_mut() = Some(AudioApp::Program(fake.clone()));
            b.emit_clicked();
            let end = std::time::Instant::now() + std::time::Duration::from_secs(5);
            while !marker.exists() {
                assert!(std::time::Instant::now() < end, "Kalango Audio's program ran");
                std::thread::sleep(std::time::Duration::from_millis(20));
            }
            assert!(pop().is_visible() && !pop().is_autohide() && close().is_visible());
            assert_eq!(said(), AudioPlace::Mic.there());
            close().emit_clicked();
            settle();
            assert!(!pop().is_visible(), "closed by its ×");
            // a program that cannot start: why
            *found.borrow_mut() = Some(AudioApp::Program(dir.join("gone")));
            b.emit_clicked();
            assert!(pop().is_visible());
            assert!(said().starts_with(&trf("Kalango Audio did not start: {why}", &[("why", String::new())])), "{}", said());
            assert!(pop().is_autohide() && !close().is_visible());
            window.destroy();
        });
    }
}
