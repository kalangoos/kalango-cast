//! "Áudio (mixer completo)" (page "34 · Kalango Cast"). Kalango Cast records two sounds: the computer's (the default
//! output's monitor) and the microphone (the default input), as Opus 48 kHz in the recording. Those are the channels
//! here, with live level meters (PipeWire, 8 kHz mono, only while the page is open and only for the sounds turned on
//! in the Studio), mute and the "Recording" route bound to the Studio's switches. Effects, faders and the other routes
//! belong to Kalango Audio, which the page opens.

use std::cell::RefCell;
use std::process::Command;
use std::rc::Rc;
use std::time::Duration;

use cast_core::{tr, trf};
use gtk::glib;
use gtk::prelude::*;

use crate::ui::widgets::{hbox, icon, label, line_height, spacer, vbox};

/// The meters' floor, dBFS.
const FLOOR_DB: f64 = -60.0;

/// The peak of float samples, dBFS (`FLOOR_DB` for silence).
pub fn peak_db(pcm: &[f32]) -> f64 {
    let peak = pcm.iter().fold(0f32, |m, v| m.max(v.abs()));
    if peak <= 0.0 {
        return FLOOR_DB;
    }
    (20.0 * f64::from(peak).log10()).clamp(FLOOR_DB, 6.0)
}

/// The meters' sink on Kalango Cast's own sound capture (the engine's PipeWire streams, in Rust): the peak of every
/// 0,1 s of each stream goes to the page. No allocation per buffer; a full channel drops the reading, never blocks.
struct MeterSink {
    tx: async_channel::Sender<(usize, f64)>,
    peak: [f32; 2],
    frames: [usize; 2],
}

impl cast_capture::audio::AudioSink for MeterSink {
    fn samples(&mut self, index: usize, pcm: &[f32], frames: usize, _first_ns: i64) {
        let Some(i) = (index < 2).then_some(index) else { return };
        self.peak[i] = pcm.iter().fold(self.peak[i], |m, v| m.max(v.abs()));
        self.frames[i] += frames;
        if self.frames[i] >= 4800 {
            let db = peak_db(&[self.peak[i]]);
            let _ = self.tx.try_send((i, db));
            self.peak[i] = 0.0;
            self.frames[i] = 0;
        }
    }
}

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

fn small_btn(text: &str, live: bool, why: &str) -> gtk::Button {
    let b = gtk::Button::builder().label(text).css_classes(["mix-btn"]).sensitive(live).build();
    if !live {
        b.set_tooltip_text(Some(why));
    }
    b
}

/// One channel strip: (strip, device label, meter bar, dB label, mute button).
fn strip(title: &str, ic: &'static str) -> (gtk::Box, gtk::Label, gtk::LevelBar, gtk::Label, gtk::ToggleButton) {
    let s = vbox(8);
    s.add_css_class("mix-strip");
    s.set_size_request(176, -1);
    s.set_hexpand(false);
    let h = hbox(8);
    h.append(&icon(ic, 14, &["teal-fg"]));
    h.append(&label(title, &["t12", "semibold"]));
    s.append(&h);
    let dev = label("", &["t11", "muted"]);
    dev.set_ellipsize(gtk::pango::EllipsizeMode::End);
    dev.set_max_width_chars(1);
    dev.set_hexpand(true);
    s.append(&dev);
    let body = hbox(10);
    body.set_vexpand(true);
    body.set_margin_top(8);
    let bar = gtk::LevelBar::builder().orientation(gtk::Orientation::Vertical).inverted(true).min_value(0.0).max_value(1.0).build();
    bar.add_css_class("mix-meter");
    bar.set_size_request(10, 280);
    bar.remove_offset_value(Some(gtk::LEVEL_BAR_OFFSET_LOW));
    bar.remove_offset_value(Some(gtk::LEVEL_BAR_OFFSET_HIGH));
    bar.remove_offset_value(Some(gtk::LEVEL_BAR_OFFSET_FULL));
    body.append(&bar);
    let fader = gtk::Scale::with_range(gtk::Orientation::Vertical, -48.0, 6.0, 1.0);
    fader.set_inverted(true);
    fader.set_value(0.0);
    fader.set_sensitive(false);
    fader.set_tooltip_text(Some(tr("The channel's volume is set in Kalango Audio.")));
    fader.add_css_class("mix-fader");
    body.append(&fader);
    let scale = vbox(0);
    scale.set_vexpand(true);
    for (i, t) in ["+6", "0", "−12", "−24", "−48"].iter().enumerate() {
        if i > 0 {
            scale.append(&spacer_v());
        }
        scale.append(&label(t, &["t11", "muted", "mono"]));
    }
    body.append(&scale);
    s.append(&body);
    let db = label("—", &["t12", "medium", "mono"]);
    db.set_halign(gtk::Align::Start);
    s.append(&db);
    let btns = hbox(4);
    let mute = gtk::ToggleButton::builder()
        .label("M")
        .css_classes(["mix-btn"])
        .tooltip_text(tr("Mute: this sound is not recorded (the Studio's switch)"))
        .build();
    btns.append(&mute);
    btns.append(&small_btn("S", false, tr("Solo is in Kalango Audio.")));
    btns.append(&small_btn(tr("Headphones"), false, tr("Monitoring is in Kalango Audio.")));
    s.append(&btns);
    for chip in [tr("Isolate voice"), "EQ", tr("Comp.")] {
        let c = label(chip, &["t11", "medium", "first-chip"]);
        c.set_halign(gtk::Align::Start);
        c.set_tooltip_text(Some(tr("Effects are in Kalango Audio.")));
        c.set_opacity(0.6);
        s.append(&c);
    }
    (s, dev, bar, db, mute)
}

fn spacer_v() -> gtk::Box {
    let b = vbox(0);
    b.set_vexpand(true);
    b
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
    let have_audio_app = std::env::var_os("PATH").is_some_and(|p| std::env::split_paths(&p).any(|d| d.join("kalango-audio").is_file()));
    let open = {
        let r = hbox(6);
        r.append(&icon("sliders", 14, &["text2"]));
        r.append(&label(tr("Open in Kalango Audio"), &["t12", "medium"]));
        gtk::Button::builder().child(&r).css_classes(["after-btn"]).valign(gtk::Align::Center).sensitive(have_audio_app).build()
    };
    if !have_audio_app {
        open.set_tooltip_text(Some(tr("Kalango Audio is not installed.")));
    }
    open.connect_clicked(|_| {
        // the app runs on its own; this thread waits for it (no zombie)
        std::thread::spawn(|| {
            let spawned = cast_core::fork::spawn(&mut Command::new("kalango-audio"));
            if let Ok(mut c) = spawned {
                let _ = c.wait();
            }
        });
    });
    head.append(&open);
    root.append(&head);
    let line = hbox(0);
    line.add_css_class("hline");
    root.append(&line);

    let body = hbox(0);
    body.set_vexpand(true);
    let left = vbox(16);
    left.add_css_class("after-left");
    left.set_hexpand(true);
    let channels = hbox(12);
    let (s_mic, mic_dev, mic_bar, mic_db, mic_mute) = strip(tr("Microphone"), "mic");
    let (s_desk, desk_dev, desk_bar, desk_db, desk_mute) = strip(tr("Computer sound"), "volume");
    s_mic.add_css_class("selected");
    channels.append(&s_mic);
    channels.append(&s_desk);
    let more = vbox(8);
    more.add_css_class("mix-more");
    more.set_size_request(176, -1);
    more.set_hexpand(false);
    more.append(&wrap(tr("Other sounds (a call, a song, a browser tab, chat alerts) are channels of Kalango Audio; the recording takes the computer's sound, which includes them."), &["t11", "muted"]));
    channels.append(&more);
    left.append(&channels);

    // routes
    let routes = vbox(10);
    routes.add_css_class("perf-panel");
    let rh = hbox(12);
    rh.append(&label(tr("Where each sound goes"), &["t13", "semibold"]));
    rh.append(&label(
        tr("Recording is the Studio's switch; ISO puts each sound in a file of its own; streaming and monitoring come later"),
        &["t11", "muted"],
    ));
    routes.append(&rh);
    now.set_xalign(0.0);
    now.set_wrap(true);
    now.set_visible(false);
    routes.append(&now);
    let grid = gtk::Grid::builder().row_spacing(8).column_spacing(48).build();
    for (j, t) in [tr("Streaming"), tr("Recording · program"), tr("Own ISO track"), tr("Headphones (monitor)")].iter().enumerate() {
        grid.attach(&label(t, &["t11", "medium", "muted"]), j as i32 + 1, 0, 1, 1);
    }
    for (i, (name, sw)) in [(tr("Microphone"), &mic), (tr("Computer sound"), &desktop)].into_iter().enumerate() {
        grid.attach(&label(name, &["t12", "text2"]), 0, i as i32 + 1, 1, 1);
        for j in 0..4 {
            let c = gtk::CheckButton::new();
            if j == 1 {
                sw.bind_property("active", &c, "active").bidirectional().sync_create().build();
            } else if j == 2 {
                // the engine writes every sound of the recording to its own file, or none: one choice for both
                iso.bind_property("active", &c, "active").bidirectional().sync_create().build();
                c.set_tooltip_text(Some(tr("Each sound also in a file of its own next to the recording (Opus, the same clock).")));
            } else {
                c.set_sensitive(false);
                c.set_tooltip_text(Some(tr("Not in the engine yet.")));
            }
            grid.attach(&c, j + 1, i as i32 + 1, 1, 1);
        }
    }
    routes.append(&grid);
    left.append(&routes);
    body.append(&left);

    // the selected channel's chain
    let right = vbox(10);
    right.add_css_class("after-right");
    right.set_size_request(420, -1);
    right.append(&label(tr("Microphone"), &["t14", "semibold"]));
    right.append(&wrap(tr("Chain: capture → Opus 48 kHz, with no effects in Kalango Cast."), &["t11", "muted"]));
    let iso = hbox(10);
    iso.add_css_class("after-auto");
    let ic = vbox(2);
    ic.set_hexpand(true);
    ic.append(&label(tr("Isolate voice · real time"), &["t12", "semibold"]));
    ic.append(&wrap(tr("Removes keyboard, fan and echo: in Kalango Audio, before the sound reaches the recording."), &["t11", "muted"]));
    iso.append(&ic);
    iso.append(&gtk::Switch::builder().sensitive(false).valign(gtk::Align::Center).build());
    right.append(&iso);
    for (t, d) in [
        (tr("Equalizer"), tr("In Kalango Audio")),
        (tr("Compressor"), tr("In Kalango Audio")),
        (tr("Gate"), tr("In Kalango Audio")),
        (tr("Ducking"), tr("In Kalango Audio")),
        (tr("Delay"), tr("In Kalango Audio")),
        (tr("Input gain"), tr("In Kalango Audio")),
    ] {
        let r = vbox(4);
        r.set_margin_top(6);
        r.append(&label(t, &["t12", "medium"]));
        r.append(&label(d, &["t11", "muted"]));
        let sc = gtk::Scale::with_range(gtk::Orientation::Horizontal, 0.0, 1.0, 0.01);
        sc.set_value(0.5);
        sc.set_sensitive(false);
        r.append(&sc);
        right.append(&r);
    }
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
    let capture: Rc<RefCell<Option<cast_capture::audio::AudioCapture>>> = Rc::new(RefCell::new(None));
    let stop_all = {
        let capture = capture.clone();
        move || {
            if let Some(c) = capture.borrow_mut().take() {
                c.stop();
            }
        }
    };
    let start: Rc<dyn Fn()> = {
        let (capture, stop_all) = (capture.clone(), stop_all.clone());
        let (mic, desktop) = (mic.clone(), desktop.clone());
        Rc::new(move || {
            stop_all();
            use cast_capture::audio::AudioTarget;
            let mut targets = Vec::new();
            let mut bars = Vec::new();
            for (on, target, bar, db) in [
                (mic.is_active(), AudioTarget::Mic { source: None }, mic_bar.clone(), mic_db.clone()),
                (desktop.is_active(), AudioTarget::Desktop { sink: None }, desk_bar.clone(), desk_db.clone()),
            ] {
                bar.set_value(0.0);
                db.set_label(if on { "…" } else { tr("off") });
                if on {
                    targets.push(target);
                    bars.push((bar, db));
                }
            }
            if targets.is_empty() {
                return;
            }
            let (tx, rx) = async_channel::bounded::<(usize, f64)>(16);
            match cast_capture::audio::AudioCapture::start(targets, Box::new(MeterSink { tx, peak: [0.0; 2], frames: [0; 2] })) {
                Ok(c) => *capture.borrow_mut() = Some(c),
                Err(_) => {
                    for (_, db) in &bars {
                        db.set_label(tr("no meter"));
                    }
                    return;
                }
            }
            glib::spawn_future_local(async move {
                while let Ok((i, d)) = rx.recv().await {
                    let Some((bar, db)) = bars.get(i) else { continue };
                    bar.set_value((d - FLOOR_DB) / (6.0 - FLOOR_DB));
                    db.set_label(&if d <= FLOOR_DB { "−∞ dB".to_string() } else { format!("{} dB", d.round() as i64).replace('-', "−") });
                }
            });
        })
    };
    {
        let start = start.clone();
        root.connect_map(move |_| start());
    }
    {
        let stop_all = stop_all.clone();
        root.connect_unmap(move |_| stop_all());
    }
    for sw in [&mic, &desktop] {
        let (start, root) = (start.clone(), root.clone());
        sw.connect_active_notify(move |_| {
            if root.is_mapped() {
                // a short pause so the old meter has gone before the new one opens the device
                let start = start.clone();
                glib::timeout_add_local_once(Duration::from_millis(50), move || start());
            }
        });
    }
    root
}

/// The page's rules.
pub const CSS: &str = r#"
.mix-strip { padding: 10px 12px; border-radius: 6px; background: @k_surface; border: 1px solid @k_border; }
.mix-strip.selected { border-color: alpha(@k_text, 0.5); }
.mix-more { padding: 10px 12px; border-radius: 6px; border: 1px dashed @k_border; }
button.mix-btn, togglebutton.mix-btn, button.mix-btn:checked { min-height: 24px; min-width: 24px; padding: 0 8px; border-radius: 4px; background: @k_surface2; border: 1px solid @k_border; box-shadow: none; font-size: 11px; font-weight: 500; }
button.mix-btn:checked { background: @k_coral; color: @k_accent_fg; border-color: @k_coral; }
levelbar.mix-meter trough { min-width: 8px; border-radius: 2px; background: @k_sunken; border: none; }
levelbar.mix-meter block.filled { border-radius: 2px; background: @k_teal; }
levelbar.mix-meter block.empty { background: transparent; }
scale.mix-fader trough { min-width: 4px; background: @k_control2; }
scale:disabled { opacity: 0.4; }
"#;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn peaks_are_in_dbfs() {
        assert_eq!(peak_db(&[0.0, 0.0]), FLOOR_DB);
        assert!(peak_db(&[0.0, 1.0]).abs() < 1e-9);
        assert!((peak_db(&[0.5, -0.25]) + 6.02).abs() < 0.05);
        assert!((peak_db(&[-0.5]) + 6.02).abs() < 0.05, "a negative peak counts the same");
        assert_eq!(peak_db(&[1e-9]), FLOOR_DB);
    }

    #[test]
    fn the_meter_sends_a_reading_every_tenth_of_a_second() {
        use cast_capture::audio::AudioSink;
        let (tx, rx) = async_channel::bounded(16);
        let mut m = MeterSink { tx, peak: [0.0; 2], frames: [0; 2] };
        let loud = vec![0.5f32; 960 * 2];
        for _ in 0..4 {
            m.samples(1, &loud, 960, 0);
        }
        assert!(rx.try_recv().is_err(), "under 4800 frames: nothing yet");
        m.samples(1, &loud, 960, 0);
        let (i, db) = rx.try_recv().unwrap();
        assert_eq!(i, 1);
        assert!((db + 6.02).abs() < 0.05);
        m.samples(5, &loud, 960, 0);
        assert!(rx.try_recv().is_err(), "an unknown stream is ignored");
    }
}
