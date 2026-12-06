//! First use (page "34 · Kalango Cast", frames "Primeiro uso · 1 perfil / 2 teste da máquina / 3 primeira cena"): the
//! steps bar, the profiles, the test of the machine and the first scene. What the engine really does fills it (the
//! profiles' presets, the encoders the probe finds, the sources the compositor offers); what it does not do yet says so.

use std::path::PathBuf;
use std::rc::Rc;

use cast_core::{tr, trf};
use gtk::glib;
use gtk::prelude::*;

use crate::model::Profile;
use crate::ui::widgets::{hbox, icon, label, line_height, spacer, vbox};

/// The app's settings folder (`$XDG_CONFIG_HOME/kalango/cast`).
fn config_dir() -> Option<PathBuf> {
    let base = std::env::var_os("XDG_CONFIG_HOME")
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
        .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".config")))?;
    Some(base.join("kalango").join("cast"))
}

/// The file that says the first use is done (`$XDG_CONFIG_HOME/kalango/cast/primeiro-uso.feito`).
fn done_marker() -> Option<PathBuf> {
    Some(config_dir()?.join("primeiro-uso.feito"))
}

/// The file that keeps the profile the person chose (`$XDG_CONFIG_HOME/kalango/cast/perfil`: its key).
fn profile_file() -> Option<PathBuf> {
    Some(config_dir()?.join("perfil"))
}

fn profile_key(p: Profile) -> &'static str {
    match p {
        Profile::Gamer => "gamer",
        Profile::Work => "trabalho",
        Profile::Podcast => "podcast",
    }
}

/// The profile kept in `path`, if it holds one (a link there is not followed).
fn read_profile(path: &std::path::Path) -> Option<Profile> {
    use std::io::Read;
    use std::os::unix::fs::OpenOptionsExt;
    let mut text = String::new();
    std::fs::OpenOptions::new().read(true).custom_flags(libc::O_NOFOLLOW).open(path).ok()?.take(64).read_to_string(&mut text).ok()?;
    Profile::ALL.into_iter().find(|p| profile_key(*p) == text.trim())
}

/// Keeps `p` in `path` (the folder made when missing), at once and never through a link: written to a new file of its
/// own (0600, created there, not followed), then renamed over `path` (a link at `path` is replaced, its target untouched).
fn write_profile(path: &std::path::Path, p: Profile) -> std::io::Result<()> {
    use std::io::Write;
    use std::os::unix::fs::OpenOptionsExt;
    let dir = path.parent().ok_or_else(|| std::io::Error::other("no folder"))?;
    std::fs::create_dir_all(dir)?;
    let tmp = dir.join(format!(".perfil-{}", std::process::id()));
    let _ = std::fs::remove_file(&tmp);
    let mut f = std::fs::OpenOptions::new().write(true).create_new(true).mode(0o600).custom_flags(libc::O_NOFOLLOW).open(&tmp)?;
    let written = f.write_all(format!("{}\n", profile_key(p)).as_bytes()).and_then(|_| f.sync_all());
    drop(f);
    if let Err(e) = written.and_then(|_| std::fs::rename(&tmp, path)) {
        let _ = std::fs::remove_file(&tmp);
        return Err(e);
    }
    Ok(())
}

/// The profile the person chose last (on first use or since), if any.
pub fn saved_profile() -> Option<Profile> {
    read_profile(&profile_file()?)
}

/// Keeps the profile the person chose, for the next time the window opens.
pub fn save_profile(p: Profile) {
    if let Some(f) = profile_file() {
        if let Err(e) = write_profile(&f, p) {
            crate::say!("kalango-cast-app: {}: {e}", f.display());
        }
    }
}

/// Whether the window opens on the first use (`$KALANGO_CAST_PRIMEIRO_USO=1` forces it, for captures).
pub fn needed() -> bool {
    if std::env::var_os("KALANGO_CAST_PRIMEIRO_USO").is_some() {
        return true;
    }
    done_marker().is_some_and(|m| !m.exists())
}

fn mark_done() {
    if let Some(m) = done_marker() {
        if let Some(dir) = m.parent() {
            let _ = std::fs::create_dir_all(dir);
        }
        let _ = std::fs::write(m, b"");
    }
}

/// The steps bar (410 × 24): a numbered disc, the step's name, a 32 px line between steps.
fn steps_bar(current: usize) -> gtk::Box {
    let b = hbox(10);
    b.set_halign(gtk::Align::Center);
    b.set_size_request(-1, 24);
    for (i, name) in [tr("Profile"), tr("Test of the machine"), tr("First scene")].into_iter().enumerate() {
        if i > 0 {
            let line = hbox(0);
            line.add_css_class("step-line");
            line.set_size_request(32, 2);
            line.set_valign(gtk::Align::Center);
            b.append(&line);
        }
        let on = i == current;
        let disc: gtk::Widget = if i < current {
            // a step already done: an accent disc with a check
            let d = hbox(0);
            d.add_css_class("step-done");
            d.set_size_request(22, 22);
            d.set_valign(gtk::Align::Center);
            d.append(&icon("check", 22, &["accent-on"]));
            d.upcast()
        } else {
            let l = label(&(i + 1).to_string(), &["step-disc"]);
            l.set_xalign(0.5);
            l.set_size_request(22, 22);
            l.set_valign(gtk::Align::Center);
            if on {
                l.add_css_class("on");
            }
            l.upcast()
        };
        b.append(&disc);
        let n = label(name, &["t12", if on || i < current { "medium" } else { "muted" }]);
        n.set_valign(gtk::Align::Center);
        b.append(&n);
    }
    b
}

fn heading(title: &str, sub: &str) -> gtk::Box {
    let b = vbox(10);
    let t = label(title, &["first-title"]);
    t.set_halign(gtk::Align::Center);
    t.set_xalign(0.5);
    line_height(&t, 31);
    b.append(&t);
    let s = label(sub, &["t13", "muted"]);
    s.set_halign(gtk::Align::Center);
    s.set_xalign(0.5);
    s.set_wrap(true);
    s.set_max_width_chars(90);
    s.set_justify(gtk::Justification::Center);
    b.append(&s);
    b
}

fn chip_text(text: &str) -> gtk::Label {
    let l = label(text, &["first-chip"]);
    l.set_valign(gtk::Align::Center);
    l
}

/// A profile card (340 × 420): the picture area, the icon tile, the name, what it is and what it sets.
fn profile_card(p: Option<Profile>, icon_name: &'static str) -> gtk::ToggleButton {
    let card = vbox(0);
    let picture = vbox(0);
    picture.add_css_class("first-picture");
    // 190 px as drawn (inside the card's 1 px border); its icon centres itself without growing it
    picture.set_size_request(338, 190);
    let pic_icon = icon(icon_name, 40, &["dim-fg"]);
    pic_icon.set_vexpand(true);
    picture.append(&pic_icon);
    picture.set_vexpand(false);
    card.append(&picture);
    let body = vbox(0);
    body.add_css_class("first-card-body");
    let top = hbox(12);
    let tile = hbox(0);
    tile.add_css_class("first-tile");
    tile.set_size_request(36, 36);
    tile.append(&icon(icon_name, 36, &["accent-fg"]));
    top.append(&tile);
    let name = label(p.map_or(tr("Custom"), |p| tr(p.title())), &["first-card-title"]);
    name.set_valign(gtk::Align::Center);
    line_height(&name, 21);
    top.append(&name);
    top.append(&spacer());
    // the chosen card's check (a 20 px disc), shown only when the card is on
    let check = hbox(0);
    check.add_css_class("first-check");
    check.set_size_request(20, 20);
    check.set_valign(gtk::Align::Center);
    check.append(&icon("check", 20, &["accent-on"]));
    check.set_visible(false);
    top.append(&check);
    body.append(&top);
    let what = label(
        p.map_or(tr("Starts empty: you set everything. Not available yet: the engine has only the three profiles."), |p| tr(p.blurb())),
        &["t12", "text2"],
    );
    what.set_wrap(true);
    what.set_wrap_mode(gtk::pango::WrapMode::WordChar);
    what.set_max_width_chars(1);
    what.set_size_request(300, -1);
    what.set_margin_top(14);
    line_height(&what, 18);
    body.append(&what);
    let gap = vbox(0);
    gap.set_vexpand(true);
    body.append(&gap);
    let sets = label(tr("Sets"), &["t11", "semibold", "muted"]);
    body.append(&sets);
    let chips = hbox(6);
    chips.set_margin_top(7);
    if let Some(p) = p {
        let pr = p.preset();
        chips.append(&chip_text(&trf("{n} fps", &[("n", pr.fps.to_string())])));
        chips.append(&chip_text(&trf("{n} Mbps", &[("n", format!("{}", f64::from(pr.bitrate_kbps) / 1000.0))])));
        chips.append(&chip_text(match (pr.desktop_audio, pr.mic) {
            (true, true) => tr("Sound + microphone"),
            (true, false) => tr("Computer sound"),
            (false, true) => tr("Microphone"),
            (false, false) => tr("No sound"),
        }));
    } else {
        chips.append(&chip_text(tr("Scene 1")));
    }
    body.append(&chips);
    body.set_vexpand(true);
    card.append(&body);
    // 340 × 420 with the button's 1 px border (the chosen card's 2 px is drawn inside, so it does not grow)
    card.set_size_request(338, 418);
    card.set_vexpand(false);
    let b = gtk::ToggleButton::builder().child(&card).css_classes(["first-card"]).build();
    b.set_size_request(340, 420);
    b.connect_toggled(move |b| check.set_visible(b.is_active()));
    b.set_valign(gtk::Align::Start);
    b.set_halign(gtk::Align::Start);
    if p.is_none() {
        b.set_sensitive(false);
        b.set_tooltip_text(Some(tr("The engine has only the three profiles for now.")));
    }
    b
}

fn primary(text: &str) -> gtk::Button {
    gtk::Button::builder().label(text).css_classes(["first-primary"]).build()
}

fn secondary(text: &str, icon_name: Option<&'static str>) -> gtk::Button {
    let inner = hbox(6);
    if let Some(i) = icon_name {
        inner.append(&icon(i, 14, &["text2"]));
    }
    inner.append(&label(text, &["t12", "medium", "text2"]));
    gtk::Button::builder().child(&inner).css_classes(["first-secondary"]).build()
}

/// One line of the test of the machine: a status disc (teal check when the encoder works), its name and, under it,
/// the device and codecs, or why it is not there.
fn encoder_row(name: &str, ok: bool, detail: &str) -> gtk::Box {
    let r = hbox(12);
    r.add_css_class("first-row");
    let disc = hbox(0);
    disc.add_css_class(if ok { "enc-ok" } else { "enc-off" });
    disc.set_size_request(20, 20);
    disc.set_valign(gtk::Align::Start);
    disc.append(&icon(if ok { "check" } else { "close" }, 20, &[if ok { "accent-on" } else { "muted-fg" }]));
    r.append(&disc);
    let col = vbox(2);
    let n = label(name, &["t13", "semibold"]);
    line_height(&n, 16);
    col.append(&n);
    let d = label(detail, &["t11", "muted"]);
    d.set_wrap(true);
    d.set_max_width_chars(90);
    col.append(&d);
    r.append(&col);
    r
}

/// The name people know an encoder by.
pub(crate) fn encoder_name(kind: &str) -> String {
    match kind.to_ascii_lowercase().as_str() {
        "nvenc" => "NVENC".into(),
        "vaapi" => "VA-API".into(),
        "openh264" => "OpenH264".into(),
        other => other.to_uppercase(),
    }
}

/// The first use page. `profiles` are the Studio's scene buttons (choosing here selects there); `sources` is a list the
/// app fills with what the compositor offers (the same as the Studio's); `finish` opens the Studio.
pub fn page(profiles: Vec<(Profile, gtk::ToggleButton)>, sources: &gtk::ListBox, finish: impl Fn() + 'static) -> gtk::Box {
    let root = vbox(0);
    root.add_css_class("first-use");
    let steps = gtk::Stack::new();
    steps.set_transition_type(gtk::StackTransitionType::SlideLeftRight);
    steps.set_transition_duration(240);
    steps.set_vexpand(true);
    let finish: Rc<dyn Fn()> = Rc::new(move || {
        mark_done();
        finish();
    });

    // ---- 1: profile
    let s1 = vbox(0);
    s1.add_css_class("first-step");
    s1.append(&steps_bar(0));
    let h = heading(tr("What will you use Kalango Cast for?"), tr("Choose a profile: it sets the frame rate, the quality and the sound."));
    h.set_margin_top(36);
    s1.append(&h);
    // four 340 px cards in a row on wide windows; they wrap (2 × 2, then 1) on narrow ones
    let cards = gtk::FlowBox::builder()
        .homogeneous(true)
        .min_children_per_line(1)
        .max_children_per_line(4)
        .selection_mode(gtk::SelectionMode::None)
        .column_spacing(20)
        .row_spacing(20)
        .build();
    cards.set_halign(gtk::Align::Center);
    cards.set_margin_top(40);
    let mut card_btns: Vec<(Profile, gtk::ToggleButton)> = Vec::new();
    for (p, ic) in [(Profile::Gamer, "lightning"), (Profile::Work, "display"), (Profile::Podcast, "mic")] {
        let b = profile_card(Some(p), ic);
        if let Some((_, first)) = card_btns.first() {
            b.set_group(Some(first));
        }
        cards.append(&b);
        card_btns.push((p, b));
    }
    cards.append(&profile_card(None, "sliders"));
    s1.append(&cards);
    let gap = vbox(0);
    gap.set_vexpand(true);
    s1.append(&gap);
    let foot1 = hbox(8);
    foot1.add_css_class("first-foot");
    foot1.append(&label(tr("← → choose · Enter continues"), &["t11", "dim"]));
    foot1.append(&spacer());
    let import = secondary(tr("Import settings (.kalcast.toml)"), Some("download"));
    import.add_css_class("text");
    import.set_sensitive(false);
    import.set_tooltip_text(Some(tr("Settings files are not in the engine yet.")));
    foot1.append(&import);
    let cont1 = primary(tr("Continue with Gamer"));
    foot1.append(&cont1);
    s1.append(&foot1);
    steps.add_named(&s1, Some("1"));
    if let Some((_, b)) = card_btns.first() {
        b.set_active(true);
    }
    for (p, b) in &card_btns {
        let cont1 = cont1.clone();
        let p = *p;
        b.connect_toggled(move |b| {
            if b.is_active() {
                cont1.set_label(&trf("Continue with {p}", &[("p", tr(p.title()).to_string())]));
            }
        });
    }

    // ---- 2: test of the machine (the encoders the probe finds; the load test is not in the engine)
    let s2 = vbox(0);
    s2.add_css_class("first-step");
    s2.append(&steps_bar(1));
    let h2 = heading(
        tr("What this machine can do"),
        tr("The encoders it has decide the quality. The load test (40 seconds measuring GPU, CPU and dropped frames) is not in the engine yet."),
    );
    h2.set_margin_top(36);
    s2.append(&h2);
    let progress = vbox(14);
    progress.add_css_class("first-panel");
    progress.set_size_request(860, 300);
    progress.set_halign(gtk::Align::Center);
    {
        // 860 px from the design; the window's width on narrow ones
        let progress = progress.clone();
        crate::ui::widgets::on_window_width(move |w| {
            let wide = w >= 1100;
            progress.set_size_request(if wide { 860 } else { -1 }, 300);
            progress.set_halign(if wide { gtk::Align::Center } else { gtk::Align::Fill });
        });
    }
    progress.set_margin_top(40);
    progress.append(&label(tr("Encoders found"), &["t13", "semibold"]));
    let enc_list = vbox(14);
    let looking = label(tr("Looking for encoders…"), &["t12", "muted"]);
    enc_list.append(&looking);
    progress.append(&enc_list);
    s2.append(&progress);
    let measures = gtk::FlowBox::builder()
        .homogeneous(true)
        .min_children_per_line(2)
        .max_children_per_line(4)
        .selection_mode(gtk::SelectionMode::None)
        .column_spacing(12)
        .row_spacing(12)
        .build();
    measures.set_halign(gtk::Align::Center);
    measures.set_margin_top(20);
    for name in [tr("GPU"), tr("CPU"), tr("Frame rate"), tr("Dropped")] {
        let m = vbox(4);
        m.add_css_class("first-measure");
        m.set_size_request(206, 69);
        m.append(&label(name, &["t11", "muted"]));
        let v = label("—", &["first-measure-value"]);
        v.set_tooltip_text(Some(tr("Measured while recording; the load test is not in the engine yet.")));
        m.append(&v);
        measures.append(&m);
    }
    s2.append(&measures);
    let gap2 = vbox(0);
    gap2.set_vexpand(true);
    s2.append(&gap2);
    let foot2 = hbox(8);
    foot2.add_css_class("first-foot");
    foot2.append(&spacer());
    let skip = secondary(tr("Skip test"), None);
    foot2.append(&skip);
    let cont2 = primary(tr("Continue"));
    foot2.append(&cont2);
    s2.append(&foot2);
    steps.add_named(&s2, Some("2"));
    // the probe opens the encoders' libraries (no file, no network): off the GTK thread
    {
        let (tx, rx) = async_channel::bounded::<Vec<(String, bool, String)>>(1);
        std::thread::spawn(move || {
            let found: Vec<(String, bool, String)> = cast_encode::probe()
                .into_iter()
                .map(|c| {
                    let codecs: Vec<String> = c.codecs.iter().map(|k| format!("{k:?}")).collect();
                    let detail = if c.available {
                        format!(
                            "{}{}{}",
                            if c.hardware { "GPU · " } else { "CPU · " },
                            codecs.join(" + "),
                            if c.device.is_empty() { String::new() } else { format!(" · {}", c.device) }
                        )
                    } else {
                        c.reason.unwrap_or_default()
                    };
                    (encoder_name(&format!("{:?}", c.kind)), c.available, detail)
                })
                .collect();
            let _ = tx.send_blocking(found);
        });
        let enc_list = enc_list.clone();
        glib::spawn_future_local(async move {
            if let Ok(found) = rx.recv().await {
                while let Some(c) = enc_list.first_child() {
                    enc_list.remove(&c);
                }
                if found.is_empty() {
                    enc_list.append(&label(tr("No encoder answered."), &["t12", "muted"]));
                }
                for (name, ok, detail) in found {
                    let safe = cast_core::text::escape_unsafe(&detail);
                    enc_list.append(&encoder_row(&name, ok, &safe));
                }
            }
        });
    }

    // ---- 3: first scene (what the compositor offers)
    let s3 = vbox(0);
    s3.add_css_class("first-step");
    s3.append(&steps_bar(2));
    let h3 = heading(
        tr("Your first scene is ready"),
        tr("These are the screens and windows the compositor offers. Pick one in the Studio and press Record."),
    );
    h3.set_margin_top(36);
    s3.append(&h3);
    let row = hbox(24);
    row.set_halign(gtk::Align::Center);
    row.set_valign(gtk::Align::Start);
    row.set_margin_top(32);
    let preview = vbox(0);
    preview.add_css_class("first-picture");
    preview.set_size_request(640, 360);
    preview.set_valign(gtk::Align::Start);
    let pv = label(tr("The picture appears in the file: the engine does not send it to this window yet."), &["t12", "muted"]);
    pv.set_wrap(true);
    pv.set_max_width_chars(40);
    pv.set_justify(gtk::Justification::Center);
    pv.set_xalign(0.5);
    pv.set_vexpand(true);
    preview.append(&pv);
    row.append(&preview);
    // what the compositor offers, as the design's cards (436 × 60, 8 apart), level with the picture's top
    let found = vbox(8);
    found.set_size_request(436, 360);
    found.set_valign(gtk::Align::Start);
    sources.add_css_class("first-found");
    let scroll = gtk::ScrolledWindow::builder().hscrollbar_policy(gtk::PolicyType::Never).child(sources).build();
    scroll.set_size_request(436, 360);
    found.append(&scroll);
    row.append(&found);
    s3.append(&row);
    crate::ui::widgets::reflow(&row, 1300, vec![]);
    let gap3 = vbox(0);
    gap3.set_vexpand(true);
    s3.append(&gap3);
    let foot3 = hbox(8);
    foot3.add_css_class("first-foot");
    foot3.append(&spacer());
    let adjust = secondary(tr("Adjust scenes"), Some("sliders"));
    adjust.add_css_class("text");
    adjust.set_sensitive(false);
    adjust.set_tooltip_text(Some(tr("The engine has no scenes yet: a scene with its sources and their places comes with the scene editor.")));
    foot3.append(&adjust);
    let open = primary(tr("Open the Studio"));
    foot3.append(&open);
    s3.append(&foot3);
    steps.add_named(&s3, Some("3"));

    // the flow
    {
        let steps = steps.clone();
        let card_btns = card_btns.clone();
        let profiles = profiles.clone();
        cont1.connect_clicked(move |_| {
            // the chosen profile becomes the Studio's selected scene (the app's logic applies its preset)
            if let Some((p, _)) = card_btns.iter().find(|(_, b)| b.is_active()) {
                if let Some((_, sb)) = profiles.iter().find(|(q, _)| q == p) {
                    sb.set_active(true);
                }
            }
            steps.set_visible_child_name("2");
        });
    }
    for b in [&skip, &cont2] {
        let steps = steps.clone();
        b.connect_clicked(move |_| steps.set_visible_child_name("3"));
    }
    {
        let finish = finish.clone();
        open.connect_clicked(move |_| finish());
    }
    root.append(&steps);
    root
}

/// The first use's rules (sizes and colours of the design).
pub const CSS: &str = r#"
.first-use { background: @k_bg; }
.first-step { padding: 24px 40px 28px 40px; }
.step-disc { min-width: 22px; min-height: 22px; border-radius: 99px; background: @k_control; color: @k_muted; font-size: 11px; font-weight: 700; }
.step-disc.on { background: @k_accent; color: @k_accent_fg; }
.step-line { min-height: 2px; background: @k_divider; }
.first-title { font-size: 26px; font-weight: 600; color: @k_text; }
list.sources.first-found { background: transparent; }
list.sources.first-found > row { min-height: 58px; padding: 0 13px; margin: 0 0 8px 0; border-radius: 6px; background: @k_surface; border: 1px solid @k_border; }
button.first-card { padding: 0; border-radius: 8px; background: @k_surface; border: 1px solid @k_border; box-shadow: none; }
button.first-card:checked { border-color: @k_accent; box-shadow: inset 0 0 0 1px @k_accent; }
button.first-card:disabled { opacity: 0.6; }
.first-picture { border-radius: 8px 8px 0 0; background: @k_sunken; }
.first-row .first-picture, .first-step > box > .first-picture { border-radius: 8px; border: 1px solid @k_border; }
.first-card-body { padding: 14px 19px 43px 19px; }
.first-tile { border-radius: 6px; background: alpha(@k_accent, 0.14); }
.first-card-title { font-size: 17px; font-weight: 600; color: @k_text; }
.step-done { border-radius: 99px; background: @k_accent; }
.enc-ok { border-radius: 99px; background: @k_teal; }
.enc-off { border-radius: 99px; background: @k_control; }
.first-check { border-radius: 99px; background: @k_accent; }
.accent-on { color: @k_accent_fg; }
button.first-secondary.text { border: none; }
.first-chip { font-size: 11px; font-weight: 500; color: @k_text2; background: @k_control; border-radius: 4px; padding: 3px 8px; }
.first-foot { min-height: 36px; }
button.first-primary { min-height: 36px; padding: 0 12px; border-radius: 4px; background: @k_accent; color: @k_accent_fg; border: none; box-shadow: none; font-size: 12px; font-weight: 500; }
button.first-secondary { min-height: 36px; padding: 0 12px 0 10px; border-radius: 4px; background: transparent; border: 1px solid @k_border; box-shadow: none; }
.first-panel { padding: 24px 30px; border-radius: 8px; background: @k_surface; border: 1px solid @k_border; }
.first-row { min-height: 28px; }
.first-measure { padding: 12px 16px; border-radius: 8px; background: @k_sunken; border: 1px solid @k_border; }
.first-measure-value { font-size: 18px; font-weight: 600; color: @k_text; }
"#;

#[cfg(test)]
mod tests {
    use super::*;

    /// The profile chosen (on first use or later) is kept and read back; anything else in the file is no profile.
    #[test]
    fn the_chosen_profile_is_kept() {
        let dir = cast_core::testing::path("kalango-cast-app-profile");
        let _ = std::fs::remove_dir_all(&dir);
        let f = dir.join("kalango").join("cast").join("perfil");
        assert_eq!(read_profile(&f), None, "nothing chosen yet");
        for p in Profile::ALL {
            write_profile(&f, p).unwrap();
            assert_eq!(read_profile(&f), Some(p));
        }
        std::fs::write(&f, "cinema\n").unwrap();
        assert_eq!(read_profile(&f), None);
        // a link put there: never followed, neither to read nor to write; the file is the person's alone
        use std::os::unix::fs::{MetadataExt, PermissionsExt};
        let target = dir.join("alvo");
        std::fs::write(&target, "gamer\n").unwrap();
        std::fs::remove_file(&f).unwrap();
        std::os::unix::fs::symlink(&target, &f).unwrap();
        assert_eq!(read_profile(&f), None, "a link is not read");
        write_profile(&f, Profile::Podcast).unwrap();
        assert_eq!(std::fs::read_to_string(&target).unwrap(), "gamer\n", "the link's target is untouched");
        let meta = std::fs::symlink_metadata(&f).unwrap();
        assert!(meta.file_type().is_file(), "the link was replaced by the file");
        assert_eq!(meta.permissions().mode() & 0o777, 0o600);
        // SAFETY: getuid has no preconditions
        assert_eq!(meta.uid(), unsafe { libc::getuid() });
        assert_eq!(read_profile(&f), Some(Profile::Podcast));
        let leftovers: Vec<_> =
            std::fs::read_dir(f.parent().unwrap()).unwrap().flatten().filter(|e| e.file_name().to_string_lossy().starts_with(".perfil-")).collect();
        assert!(leftovers.is_empty(), "no temporary file left");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
