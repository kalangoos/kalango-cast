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

/// A button that opens Kalango Audio (`text` beside `icon_name`; `what`: what is done there, for the tooltip). When
/// it is not installed, the click says how to get it, in a popover by the button; a failed start says why there too.
pub fn audio_app_button(text: &str, icon_name: &'static str, what: &str, classes: &[&str]) -> gtk::Button {
    audio_app_button_with(text, icon_name, what, classes, Rc::new(find_audio_app))
}

/// [`audio_app_button`], finding Kalango Audio with `find` (the tests' own).
fn audio_app_button_with(text: &str, icon_name: &'static str, what: &str, classes: &[&str], find: Rc<dyn Fn() -> Option<AudioApp>>) -> gtk::Button {
    let inner = hbox(6);
    inner.append(&icon(icon_name, 14, &["text2"]));
    let l = label(text, &["t12", "medium"]);
    l.set_ellipsize(gtk::pango::EllipsizeMode::End);
    inner.append(&l);
    let b = gtk::Button::builder().child(&inner).css_classes(classes.iter().copied().chain(["audio-app"]).collect::<Vec<_>>()).build();
    b.set_tooltip_text(Some(&trf("Opens Kalango Audio: {what}", &[("what", what.to_string())])));
    b.update_property(&[gtk::accessible::Property::Label(text)]);
    let pop = gtk::Popover::new();
    pop.set_parent(&b);
    let said = wrap("", &["t12"]);
    said.set_max_width_chars(48);
    said.set_margin_top(10);
    said.set_margin_bottom(10);
    said.set_margin_start(12);
    said.set_margin_end(12);
    pop.set_child(Some(&said));
    b.connect_clicked(move |b| {
        let shown = match find() {
            Some(app) => match open_audio_app(&app, b.upcast_ref()) {
                Ok(()) => None,
                Err(why) => Some(trf("Kalango Audio did not start: {why}", &[("why", why)])),
            },
            None => Some(how_to_get_audio().to_string()),
        };
        if let Some(text) = shown {
            said.set_label(&text);
            pop.popup();
        }
    });
    b
}

/// One channel strip as the design draws it (176 × 574): (strip, device label, meter, dB label, mute button). The
/// volume, solo, monitoring and effects are Kalango Audio's: the strip opens it.
fn strip(title: &str, ic: &'static str) -> (gtk::Box, gtk::Label, Rc<Meter>, gtk::Label, gtk::ToggleButton) {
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
    let more =
        audio_app_button(tr("Kalango Audio"), "sliders", tr("this sound's volume, solo, headphones, voice isolation and effects"), &["mix-btn"]);
    more.set_hexpand(true);
    btns.append(&more);
    s.append(&btns);
    let what = wrap(tr("Volume, solo, headphones, voice isolation and effects are set in Kalango Audio."), &["t11", "muted"]);
    what.set_margin_top(10);
    s.append(&what);
    (s, dev, meter, db, mute)
}

/// The page. `desktop` and `mic` are the Studio's sound switches (what the recording takes).
/// `now`: the line that says what the recording in progress captures (filled by the window from its status; hidden when
/// nothing records), above the routes, which are the next recording's choices.
pub fn page(desktop: gtk::Switch, mic: gtk::Switch, iso: gtk::CheckButton, now: gtk::Label) -> gtk::Box {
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
    let (s_mic, mic_dev, mic_meter, mic_db, mic_mute) = strip(tr("Microphone"), "mic");
    let (s_desk, desk_dev, desk_meter, desk_db, desk_mute) = strip(tr("Computer sound"), "volume");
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
    for (j, t) in [tr("Streaming"), tr("Recording · program"), tr("Own ISO track")].iter().enumerate() {
        let l = label(t, &["t11", "semibold", "text2"]);
        line_height(&l, 13);
        l.set_size_request(255, -1);
        l.set_margin_bottom(1);
        grid.attach(&l, j as i32 + 1, 0, 1, 1);
    }
    for (i, (name, sw)) in [(tr("Microphone"), &mic), (tr("Computer sound"), &desktop)].into_iter().enumerate() {
        let n = label(name, &["t12"]);
        line_height(&n, 16);
        grid.attach(&n, 0, i as i32 + 1, 1, 1);
        for j in 0..3 {
            let c = gtk::CheckButton::new();
            c.add_css_class("route-box");
            c.set_halign(gtk::Align::Start);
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
    let go = audio_app_button(tr("Open in Kalango Audio"), "sliders", tr("the microphone's chain"), &["after-btn", "primary"]);
    go.set_halign(gtk::Align::Start);
    go.set_margin_top(6);
    there.append(&go);
    right.append(&there);
    body.append(&right);
    root.append(&body);
    crate::ui::widgets::reflow(&body, 1300, vec![(right.clone().upcast(), 420)]);

    // M = the Studio's switch off
    for (m, sw) in [(&mic_mute, &mic), (&desk_mute, &desktop)] {
        sw.bind_property("active", m, "active").bidirectional().sync_create().invert_boolean().build();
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

/// The page's rules.
pub const CSS: &str = r#"
.mix-strip { padding: 8px 11px 0 11px; border-radius: 6px; background: @k_surface; border: 1px solid @k_border; }
.mix-strip.selected { border-color: @k_accent; }
.mix-row { min-height: 24px; padding: 0 8px; border-radius: 4px; background: @k_surface2; border: 1px solid @k_border; }
.mix-left { padding-top: 16px; }
.mix-side { padding: 14px 16px 14px 15px; background: @k_base; border-left: 1px solid @k_border; }
.mix-iso { padding: 9px 13px 7px 11px; border-radius: 6px; background: @k_surface; border: 1px solid @k_border; }
checkbutton.route-box { padding: 0; min-height: 0; min-width: 0; }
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

    /// The button opens Kalango Audio when it is there (its program runs), and says how to get it when it is not
    /// (nothing runs); a program that cannot start says why.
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
            let b = audio_app_button_with("Kalango Audio", "sliders", "x", &[], Rc::new(move || f2.borrow().clone()));
            row.append(&b);
            window.set_child(Some(&row));
            window.present();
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
            let said = || pop().child().and_downcast::<gtk::Label>().unwrap().label().to_string();
            // not installed: how to get it, and nothing runs
            b.emit_clicked();
            assert!(pop().is_visible());
            assert_eq!(said(), how_to_get_audio());
            assert!(!marker.exists());
            pop().popdown();
            // installed: it runs (no popover)
            *found.borrow_mut() = Some(AudioApp::Program(fake.clone()));
            b.emit_clicked();
            let end = std::time::Instant::now() + std::time::Duration::from_secs(5);
            while !marker.exists() {
                assert!(std::time::Instant::now() < end, "Kalango Audio's program ran");
                std::thread::sleep(std::time::Duration::from_millis(20));
            }
            assert!(!pop().is_visible());
            // a program that cannot start: why
            *found.borrow_mut() = Some(AudioApp::Program(dir.join("gone")));
            b.emit_clicked();
            assert!(pop().is_visible());
            assert!(said().starts_with(&trf("Kalango Audio did not start: {why}", &[("why", String::new())])), "{}", said());
            window.destroy();
        });
    }
}
