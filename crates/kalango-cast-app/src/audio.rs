//! "Áudio (mixer completo)" (page "34 · Kalango Cast"). Kalango Cast records two sounds: the computer's (the default
//! output's monitor) and the microphone (the default input), as Opus 48 kHz in the recording. Those are the channels
//! here, with live level meters (PipeWire, 48 kHz stereo: left and right, only while the page is open and only for the
//! sounds turned on in the Studio), mute and the "Recording" route bound to the Studio's switches. Effects, faders and the other routes
//! belong to Kalango Audio, which the page opens.

use std::process::Command;
use std::rc::Rc;

use cast_core::{tr, trf};
use gtk::glib;
use gtk::prelude::*;

use crate::levels::{meter_y, Look, Meter, METER_H};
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

fn small_btn(text: &str, live: bool, why: &str) -> gtk::Button {
    let b = gtk::Button::builder().label(text).css_classes(["mix-btn"]).sensitive(live).build();
    if !live {
        b.set_tooltip_text(Some(why));
    }
    b
}

/// One channel strip as the design draws it (176 × 574): (strip, device label, meter, dB label, mute button).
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
    // meter, fader and scale: the scale's labels start 4 px above the meter (their middles sit on the levels)
    let body = hbox(0);
    body.set_margin_top(7);
    // the meter's spacers grow inside the meter only: the strip keeps the design's spacing below it
    body.set_vexpand(false);
    let meter = Meter::new(Look::Tall);
    meter.root.set_margin_start(12);
    meter.root.set_margin_top(4);
    body.append(&meter.root);
    body.append(&fader());
    let scale = vbox(39);
    scale.set_margin_start(12);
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
    btns.append(&small_btn("S", false, tr("Solo is in Kalango Audio.")));
    btns.append(&small_btn(tr("Headphones"), false, tr("Monitoring is in Kalango Audio.")));
    s.append(&btns);
    // the effects of the chain live in Kalango Audio: shown as the design shows them, dimmed
    let isolate = hbox(6);
    isolate.add_css_class("mix-row");
    isolate.set_margin_top(10);
    isolate.append(&icon("mic", 14, &["muted-fg"]));
    isolate.append(&label(tr("Isolate voice"), &["t11", "medium", "text2"]));
    isolate.set_tooltip_text(Some(tr("Effects are in Kalango Audio.")));
    isolate.set_opacity(0.6);
    s.append(&isolate);
    for (i, chip) in ["EQ", tr("Comp.")].into_iter().enumerate() {
        let c = label(chip, &["t11", "medium", "text2", "mix-chip"]);
        c.set_halign(gtk::Align::Start);
        c.set_margin_top(if i == 0 { 10 } else { 4 });
        c.set_tooltip_text(Some(tr("Effects are in Kalango Audio.")));
        c.set_opacity(0.6);
        s.append(&c);
    }
    (s, dev, meter, db, mute)
}

/// The channel's fader as the design draws it (a 4 px track, a 20 × 12 knob at unity): the volume itself is set in
/// Kalango Audio.
fn fader() -> gtk::Overlay {
    let track = vbox(0);
    track.add_css_class("mix-track");
    track.set_size_request(4, METER_H as i32);
    track.set_halign(gtk::Align::Center);
    let lane = vbox(0);
    lane.set_size_request(20, METER_H as i32);
    lane.append(&track);
    let f = gtk::Overlay::builder().child(&lane).valign(gtk::Align::Start).build();
    let knob = vbox(0);
    knob.add_css_class("mix-knob");
    knob.set_size_request(20, 12);
    knob.set_valign(gtk::Align::Start);
    knob.set_margin_top(meter_y(0.0) as i32 - 6);
    f.add_overlay(&knob);
    f.set_margin_start(27);
    f.set_margin_top(4);
    f.set_tooltip_text(Some(tr("The channel's volume is set in Kalango Audio.")));
    f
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

    // routes
    let routes = vbox(0);
    routes.add_css_class("perf-panel");
    routes.set_vexpand(true);
    let rh = hbox(37);
    let rt = label(tr("Where each sound goes"), &["t13", "semibold"]);
    line_height(&rt, 16);
    rh.append(&rt);
    let rs = label(
        tr("Recording is the Studio's switch; ISO puts each sound in a file of its own; streaming and monitoring come later"),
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
    for (j, t) in [tr("Streaming"), tr("Recording · program"), tr("Own ISO track"), tr("Headphones (monitor)")].iter().enumerate() {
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
        for j in 0..4 {
            let c = gtk::CheckButton::new();
            c.add_css_class("route-box");
            c.set_halign(gtk::Align::Start);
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
    let iso = hbox(8);
    iso.add_css_class("mix-iso");
    iso.set_margin_top(13);
    let iic = icon("mic", 16, &["muted-fg"]);
    iic.set_valign(gtk::Align::Start);
    iso.append(&iic);
    let ic = vbox(3);
    ic.set_hexpand(true);
    let it = label(tr("Isolate voice · real time"), &["t12", "semibold"]);
    line_height(&it, 15);
    ic.append(&it);
    ic.append(&wrap(tr("Removes keyboard, fan and echo: in Kalango Audio, before the sound reaches the recording."), &["t11", "muted"]));
    iso.append(&ic);
    let isw = gtk::Switch::builder().sensitive(false).valign(gtk::Align::Start).css_classes(["toggle30"]).build();
    iso.append(&isw);
    right.append(&iso);
    let eq_caps = label(tr("EQUALIZER"), &["caps"]);
    line_height(&eq_caps, 12);
    eq_caps.set_margin_top(12);
    right.append(&eq_caps);
    // the curve lives in Kalango Audio: the design's box with its grid and the 0 dB line, flat, and where to set it
    let eq = gtk::Overlay::new();
    eq.set_margin_top(6);
    let eq_box = hbox(0);
    eq_box.add_css_class("mix-eq");
    eq_box.set_size_request(388, 110);
    for k in 0..8 {
        if k > 0 {
            let g = vbox(0);
            g.add_css_class("mix-eq-grid");
            g.set_size_request(1, -1);
            eq_box.append(&g);
        }
        let cell = vbox(0);
        cell.set_hexpand(true);
        eq_box.append(&cell);
    }
    eq.set_child(Some(&eq_box));
    let zero = vbox(0);
    zero.add_css_class("mix-eq-zero");
    zero.set_size_request(-1, 1);
    zero.set_valign(gtk::Align::Center);
    eq.add_overlay(&zero);
    let eq_note = label(tr("In Kalango Audio"), &["t10", "dim"]);
    eq_note.set_valign(gtk::Align::End);
    eq_note.set_halign(gtk::Align::Start);
    eq_note.set_margin_start(8);
    eq_note.set_margin_bottom(6);
    eq.add_overlay(&eq_note);
    right.append(&eq);
    for (i, t) in [tr("Compressor"), tr("Gate"), tr("Ducking"), tr("Delay"), tr("Input gain")].into_iter().enumerate() {
        let n = label(t, &["t12", "medium"]);
        line_height(&n, 15);
        n.set_margin_top(if i == 0 { 12 } else { 10 });
        right.append(&n);
        let d = label(tr("In Kalango Audio"), &["t11", "muted"]);
        line_height(&d, 13);
        d.set_margin_top(2);
        right.append(&d);
        // the design's slider track (its value is set in Kalango Audio)
        let track = vbox(0);
        track.add_css_class("mix-slider");
        track.set_size_request(-1, 3);
        track.set_margin_top(12);
        track.set_margin_bottom(5);
        right.append(&track);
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
    crate::levels::watch(root.upcast_ref(), &mic, &desktop, (mic_meter, mic_db), (desk_meter, desk_db));
    root
}

/// The page's rules.
pub const CSS: &str = r#"
.mix-strip { padding: 8px 11px 0 11px; border-radius: 6px; background: @k_surface; border: 1px solid @k_border; }
.mix-strip.selected { border-color: @k_accent; }
.mix-track { background: @k_control; }
.mix-knob { background: @k_knob; border-radius: 2px; }
.mix-row { min-height: 24px; padding: 0 8px; border-radius: 4px; background: @k_surface2; border: 1px solid @k_border; }
.mix-chip { min-height: 20px; padding: 0 8px; border-radius: 4px; background: @k_control; }
.mix-left { padding-top: 16px; }
.mix-side { padding: 14px 16px 14px 15px; background: @k_base; border-left: 1px solid @k_border; }
.mix-iso { padding: 9px 13px 7px 11px; border-radius: 6px; background: @k_surface; border: 1px solid @k_border; }
.mix-eq { border-radius: 4px; background: @k_sunken; border: 1px solid @k_border; }
.mix-eq-grid { background: @k_border; }
.mix-eq-zero { background: @k_divider; }
.mix-slider { background: @k_control; border-radius: 2px; }
checkbutton.route-box { padding: 0; min-height: 0; min-width: 0; }
.mix-more { padding: 10px 12px; border-radius: 6px; border: 1px dashed @k_border; }
button.mix-btn, togglebutton.mix-btn, button.mix-btn:checked { min-height: 24px; min-width: 0; padding: 0 8px; border-radius: 4px; background: @k_surface2; border: 1px solid @k_border; box-shadow: none; font-size: 11px; font-weight: 600; }
button.mix-btn:checked { background: @k_coral; color: @k_accent_fg; border-color: @k_coral; }
scale:disabled { opacity: 0.4; }
"#;
