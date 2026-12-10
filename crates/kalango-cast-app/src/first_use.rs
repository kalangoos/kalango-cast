//! First use (page "34 · Kalango Cast", frames "Primeiro uso · 1 perfil / 2 teste da máquina / 3 primeira cena"): the
//! steps bar, the profiles (or a `.kalcast.toml` imported, as on the Control page), the test of the machine (the encoders
//! the probe finds, then the Performance page's capacity test: real encoder sessions, with the GPU and CPU read each
//! second) and the first scene (the sources the compositor offers; "Adjust scenes" opens the scene editor).

use std::cell::RefCell;
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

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
        Profile::Custom => "personalizado",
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

/// The steps bar (410 × 24): a numbered disc, the step's name, a 32 px line between steps. A step already done goes
/// back to it (`go` with its index).
fn steps_bar(current: usize, go: &Rc<dyn Fn(usize)>) -> gtk::Box {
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
        let n = label(name, &["t12", if on || i < current { "medium" } else { "muted" }]);
        n.set_valign(gtk::Align::Center);
        if i < current {
            // a step already done: its disc and name are a button back to it
            let inner = hbox(10);
            inner.append(&disc);
            inner.append(&n);
            let back = gtk::Button::builder().child(&inner).css_classes(["step-back"]).build();
            back.set_widget_name(&format!("first-step-{}", i + 1));
            back.set_tooltip_text(Some(&trf("Back to “{step}”", &[("step", name.to_string())])));
            let go = go.clone();
            back.connect_clicked(move |_| go(i));
            b.append(&back);
        } else {
            b.append(&disc);
            b.append(&n);
        }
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

/// The design's picture of a profile (its "prévia", drawn at twice its size: sharp on HiDPI screens); Custom has none.
fn profile_picture(p: Profile) -> Option<&'static [u8]> {
    match p {
        Profile::Gamer => Some(include_bytes!("../../../assets/primeiro-uso/gamer.png").as_slice()),
        Profile::Work => Some(include_bytes!("../../../assets/primeiro-uso/trabalho.png").as_slice()),
        Profile::Podcast => Some(include_bytes!("../../../assets/primeiro-uso/podcast.png").as_slice()),
        Profile::Custom => None,
    }
}

/// The profiles in the cards' order, with the icon of each.
const CARDS: [(Profile, &str); 4] =
    [(Profile::Gamer, "lightning"), (Profile::Work, "display"), (Profile::Podcast, "mic"), (Profile::Custom, "sliders")];

/// A profile card (340 × 420): the picture area, the icon tile, the name, what it is and what it sets.
fn profile_card(p: Profile, icon_name: &'static str) -> gtk::ToggleButton {
    let card = vbox(0);
    let picture = vbox(0);
    picture.add_css_class("first-picture");
    // 190 px as drawn (inside the card's 1 px border); the picture fills it without growing it
    picture.set_size_request(338, 190);
    picture.set_overflow(gtk::Overflow::Hidden);
    match profile_picture(p).and_then(|b| gtk::gdk::Texture::from_bytes(&glib::Bytes::from_static(b)).ok()) {
        Some(t) => {
            let pic = gtk::Picture::for_paintable(&t);
            pic.set_content_fit(gtk::ContentFit::Cover);
            pic.set_can_shrink(true);
            pic.set_can_target(false);
            // (drawn at twice its size: its natural size must not grow the card)
            let holder = crate::studio::unmeasured(&pic);
            holder.set_vexpand(true);
            picture.append(&holder);
        }
        None => {
            // the design's "+": a collection of your own, empty
            let plus = crate::ui::widgets::icon_at("plus", 40, 2.0, &["dim-fg"]);
            plus.set_vexpand(true);
            picture.append(&plus);
        }
    }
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
    let name = label(tr(p.title()), &["first-card-title"]);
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
    let what = label(tr(p.blurb()), &["t12", "text2"]);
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
    let pr = p.preset();
    chips.append(&chip_text(&trf("{n} fps", &[("n", pr.fps.to_string())])));
    chips.append(&chip_text(&trf("{n} Mbps", &[("n", crate::ui::widgets::decimal(f64::from(pr.bitrate_kbps) / 1000.0))])));
    chips.append(&chip_text(match (pr.desktop_audio, pr.mic) {
        (true, true) => tr("Sound + microphone"),
        (true, false) => tr("Computer sound"),
        (false, true) => tr("Microphone"),
        (false, false) => tr("No sound"),
    }));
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
    b.set_widget_name(&format!("first-card-{}", profile_key(p)));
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

/// The name people know a video format by.
pub(crate) fn codec_name(c: cast_core::VideoCodec) -> &'static str {
    match c {
        cast_core::VideoCodec::H264 => "H.264",
        cast_core::VideoCodec::Hevc => "HEVC",
    }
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

/// The name people know a codec by ("h264" is H.264).
pub(crate) fn codec_text(codec: &str) -> String {
    match codec.to_ascii_lowercase().as_str() {
        "h264" | "avc" => "H.264".into(),
        "h265" | "hevc" => "HEVC".into(),
        other => other.to_uppercase(),
    }
}

/// What the first use reads and sets in the Studio.
pub struct Studio {
    pub window: gtk::ApplicationWindow,
    /// The Studio's profile toggles (choosing here selects there).
    pub profiles: Vec<(Profile, gtk::ToggleButton)>,
    pub desktop: gtk::Switch,
    pub mic: gtk::Switch,
    pub cursor: gtk::CheckButton,
    pub folder: Rc<RefCell<PathBuf>>,
    pub folder_label: gtk::Label,
}

impl Studio {
    fn widgets(&self) -> crate::control::ChoiceWidgets<'_> {
        crate::control::ChoiceWidgets {
            profiles: &self.profiles,
            desktop: &self.desktop,
            mic: &self.mic,
            cursor: &self.cursor,
            folder: &self.folder,
            folder_label: &self.folder_label,
        }
    }
}

/// Imports the `.kalcast.toml` at `path` into the Studio (as the Control page does, strictly) and lights its profile's
/// card among `cards`; what `note` says is how it went. The profile imported, or why not.
fn import_into(st: &Studio, cards: &[(Profile, gtk::ToggleButton)], note: &gtk::Label, path: &std::path::Path) -> Result<Profile, String> {
    let widgets = st.widgets();
    match crate::control::import_choices(path, &widgets.choices()) {
        Ok((c, said)) => {
            widgets.apply(&c);
            if let Some((_, b)) = cards.iter().find(|(p, _)| *p == c.profile) {
                b.set_active(true);
            }
            note.set_label(&cast_core::text::escape_unsafe(&said));
            Ok(c.profile)
        }
        Err(e) => {
            let why = cast_core::text::escape_unsafe(&e);
            note.set_label(&trf("Not imported: {why}", &[("why", why.clone())]));
            Err(why)
        }
    }
}

/// One size of the test of the machine: its disc (waiting, running, room or not), what it is at and how far.
struct SizeRow {
    root: gtk::Box,
    disc: gtk::Box,
    sub: gtk::Label,
    bar: gtk::ProgressBar,
}

impl SizeRow {
    fn new(name: &str) -> SizeRow {
        let root = hbox(12);
        root.add_css_class("first-row");
        let disc = hbox(0);
        disc.set_size_request(20, 20);
        disc.set_valign(gtk::Align::Start);
        root.append(&disc);
        let col = vbox(4);
        col.set_hexpand(true);
        let n = label(name, &["t13", "semibold"]);
        line_height(&n, 16);
        col.append(&n);
        let sub = label(tr("waiting"), &["t11", "muted"]);
        sub.set_wrap(true);
        sub.set_max_width_chars(90);
        col.append(&sub);
        let bar = gtk::ProgressBar::new();
        bar.add_css_class("first-bar");
        bar.set_visible(false);
        col.append(&bar);
        root.append(&col);
        let r = SizeRow { root, disc, sub, bar };
        r.set_disc("enc-off", None);
        r
    }

    /// The disc's look: its class and its icon (None: plain).
    fn set_disc(&self, class: &str, icon_name: Option<&'static str>) {
        while let Some(c) = self.disc.first_child() {
            self.disc.remove(&c);
        }
        for k in ["enc-ok", "enc-off", "enc-run"] {
            self.disc.remove_css_class(k);
        }
        self.disc.add_css_class(class);
        if let Some(i) = icon_name {
            self.disc.append(&icon(i, 20, &[if class == "enc-ok" { "accent-on" } else { "muted-fg" }]));
        }
    }
}

/// The test of the machine's widgets that its messages fill.
struct TestParts {
    rows: Vec<SizeRow>,
    gpu: gtk::Label,
    cpu: gtk::Label,
    rate: gtk::Label,
    holds: gtk::Label,
    note: gtk::Label,
    cont: gtk::Button,
    /// "Skip test": gone once the test ends (nothing left to skip).
    skip: gtk::Button,
    /// The rates measured so far (size, sessions, fps per session).
    cells: RefCell<Vec<(usize, usize, f64)>>,
}

/// What a size's verdicts say: alone, with 2 and with 4 ISO tracks.
fn verdict_word(v: cast_encode::capacity::Verdict) -> &'static str {
    use cast_encode::capacity::Verdict;
    match v {
        Verdict::Ample => tr("room"),
        Verdict::AtLimit => tr("at the limit"),
        Verdict::No => tr("no"),
    }
}

impl TestParts {
    /// One message of the capacity test, shown.
    fn show(&self, m: &crate::performance::Test) {
        use crate::performance::{capacity_verdict, Test, CAPACITY_SHAPE};
        let (_, sessions) = CAPACITY_SHAPE;
        match m {
            Test::Step(i, j) => {
                if let Some(r) = self.rows.get(*i) {
                    r.set_disc("enc-run", None);
                    r.bar.set_visible(true);
                    r.sub.set_label(&if *j == 0 {
                        tr("encoding alone…").to_string()
                    } else {
                        trf("encoding with {n} ISO tracks…", &[("n", (j * 2).to_string())])
                    });
                }
            }
            Test::Cell(i, j, fps) => {
                self.cells.borrow_mut().push((*i, *j, *fps));
                self.rate.set_label(&trf("{n} fps", &[("n", format!("{fps:.0}"))]));
                let Some(r) = self.rows.get(*i) else { return };
                r.bar.set_fraction((*j + 1) as f64 / sessions as f64);
                if j + 1 == sessions {
                    let cells = self.cells.borrow();
                    let words: Vec<&str> = (0..sessions)
                        .map(|k| cells.iter().find(|(a, b, _)| a == i && *b == k).map_or("—", |(_, _, f)| verdict_word(capacity_verdict(*f))))
                        .collect();
                    r.sub.set_label(&trf(
                        "alone: {a} · with 2 ISO: {b} · with 4 ISO: {c}",
                        &[("a", words[0].to_string()), ("b", words[1].to_string()), ("c", words[2].to_string())],
                    ));
                    r.bar.set_visible(false);
                    let alone = cells.iter().find(|(a, b, _)| a == i && *b == 0).map(|(_, _, f)| capacity_verdict(*f));
                    if alone == Some(cast_encode::capacity::Verdict::No) {
                        r.set_disc("enc-off", Some("close"));
                    } else {
                        r.set_disc("enc-ok", Some("check"));
                    }
                }
            }
            Test::Reading(cpu, gpu) => {
                self.gpu.set_label(&gpu.map_or_else(|| tr("no reading").to_string(), |g| trf("{n} %", &[("n", g.to_string())])));
                if let Some(c) = cpu {
                    self.cpu.set_label(&trf("{n} %", &[("n", c.round().to_string())]));
                }
            }
            Test::Done(r) => {
                match r {
                    Ok(c) => {
                        self.holds.set_label(&c.summary().unwrap_or_else(|| tr("not 720p60 with room").to_string()));
                        self.note
                            .set_label(&trf("Tested with {encoder}. The result stays on the Performance page.", &[("encoder", c.encoder.clone())]));
                    }
                    Err(e) => {
                        for row in &self.rows {
                            row.bar.set_visible(false);
                        }
                        self.note.set_label(&trf("The test did not finish: {why}", &[("why", cast_core::text::escape_unsafe(e))]));
                    }
                }
                self.cont.set_sensitive(true);
                self.skip.set_visible(false);
            }
        }
    }
}

/// What a key does on the profile step.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum StepKey {
    /// Picks the card at this index.
    Pick(usize),
    Continue,
}

/// `key` on the profile step with card `at` of `n` chosen: ← → pick the card beside (round), Enter continues.
fn profile_step_key(key: gtk::gdk::Key, at: usize, n: usize) -> Option<StepKey> {
    use gtk::gdk::Key;
    if n == 0 {
        return None;
    }
    match key {
        Key::Left | Key::KP_Left => Some(StepKey::Pick((at + n - 1) % n)),
        Key::Right | Key::KP_Right => Some(StepKey::Pick((at + 1) % n)),
        Key::Return | Key::KP_Enter | Key::ISO_Enter => Some(StepKey::Continue),
        _ => None,
    }
}

/// The first use page. `st` is what it sets in the Studio; `sources` is a list the app fills with what the compositor
/// offers (the same as the Studio's); `finish` opens the Studio, `adjust` the scene editor.
pub fn page(st: Studio, sources: &gtk::ListBox, finish: impl Fn() + 'static, adjust: impl Fn() + 'static) -> gtk::Box {
    let st = Rc::new(st);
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
    // back to a step already done (its disc in the steps bar, or "Back")
    let go: Rc<dyn Fn(usize)> = {
        let steps = steps.downgrade();
        Rc::new(move |i| {
            if let Some(s) = steps.upgrade() {
                s.set_visible_child_name(&(i + 1).to_string());
            }
        })
    };

    // ---- 1: profile
    let s1 = vbox(0);
    s1.add_css_class("first-step");
    s1.append(&steps_bar(0, &go));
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
    for (p, ic) in CARDS {
        let b = profile_card(p, ic);
        if let Some((_, first)) = card_btns.first() {
            b.set_group(Some(first));
        }
        cards.append(&b);
        card_btns.push((p, b));
    }
    s1.append(&cards);
    let gap = vbox(0);
    gap.set_vexpand(true);
    s1.append(&gap);
    let foot1 = hbox(8);
    foot1.add_css_class("first-foot");
    foot1.append(&label(tr("← → choose · Enter continues"), &["t11", "dim"]));
    foot1.append(&spacer());
    // a configuration exported from the Control page (or by hand): read strictly, as there
    let imported = label("", &["t11", "muted"]);
    imported.set_widget_name("first-imported");
    imported.set_valign(gtk::Align::Center);
    imported.set_ellipsize(gtk::pango::EllipsizeMode::End);
    imported.set_max_width_chars(60);
    foot1.append(&imported);
    let import = secondary(tr("Import settings (.kalcast.toml)"), Some("download"));
    import.add_css_class("text");
    import.set_widget_name("first-import");
    foot1.append(&import);
    let cont1 = primary(tr("Continue with Gamer"));
    foot1.append(&cont1);
    s1.append(&foot1);
    steps.add_named(&s1, Some("1"));
    // the profile chosen before (or Gamer, the first)
    let chosen = saved_profile().and_then(|p| card_btns.iter().position(|(q, _)| *q == p)).unwrap_or(0);
    if let Some((_, b)) = card_btns.get(chosen) {
        b.set_active(true);
        cont1.set_label(&trf("Continue with {p}", &[("p", tr(card_btns[chosen].0.title()).to_string())]));
    }
    // "← → choose · Enter continues": the arrows pick the card beside, Enter continues (as the note under them says)
    {
        let keys = gtk::EventControllerKey::new();
        keys.set_propagation_phase(gtk::PropagationPhase::Capture);
        let (cards, cont1, import) = (card_btns.clone(), cont1.clone(), import.clone());
        keys.connect_key_pressed(move |c, key, _, mods| {
            if mods.intersects(gtk::gdk::ModifierType::CONTROL_MASK | gtk::gdk::ModifierType::ALT_MASK) {
                return glib::Propagation::Proceed;
            }
            let at = cards.iter().position(|(_, b)| b.is_active()).unwrap_or(0);
            match profile_step_key(key, at, cards.len()) {
                Some(StepKey::Pick(to)) => {
                    cards[to].1.set_active(true);
                    cards[to].1.grab_focus();
                }
                Some(StepKey::Continue) => {
                    // Enter on the import button imports; anywhere else on the step it continues
                    let focus = c.widget().and_then(|w| w.root()).and_then(|r| r.focus());
                    if focus.is_some_and(|f| f == *import.upcast_ref::<gtk::Widget>() || f.is_ancestor(&import)) {
                        return glib::Propagation::Proceed;
                    }
                    cont1.emit_clicked();
                }
                None => return glib::Propagation::Proceed,
            }
            glib::Propagation::Stop
        });
        s1.add_controller(keys);
        // the keys reach the step only with the focus in it: the chosen card has it when the step shows
        let cards = card_btns.clone();
        s1.connect_map(move |_| {
            if let Some((_, b)) = cards.iter().find(|(_, b)| b.is_active()) {
                b.grab_focus();
            }
        });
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
    {
        let (st, card_btns, imported) = (st.clone(), card_btns.clone(), imported.clone());
        import.connect_clicked(move |_| {
            let ask = crate::files::Ask {
                title: tr("Import a configuration").into(),
                pick: crate::files::Pick::Open,
                kind: Some(crate::files::configurations()),
                folder: None,
            };
            let (st2, card_btns, imported) = (st.clone(), card_btns.clone(), imported.clone());
            crate::files::choose(Some(st.window.upcast_ref()), ask, move |path| {
                let _ = import_into(&st2, &card_btns, &imported, &path);
            });
        });
    }

    // ---- 2: test of the machine (the encoders the probe finds, then the capacity test: real encoder sessions)
    let s2 = vbox(0);
    s2.add_css_class("first-step");
    s2.append(&steps_bar(1, &go));
    let h2 = heading(
        tr("Testing what this machine can take"),
        tr("About 40 seconds of real encoder sessions at 720p, 1080p and 1440p, alone and with 2 or 4 ISO tracks."),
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
    let rows: Vec<SizeRow> = crate::performance::capacity_sizes().iter().map(|name| SizeRow::new(name)).collect();
    for r in &rows {
        progress.append(&r.root);
    }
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
    let mut values = Vec::new();
    for (name, why) in [
        (tr("GPU"), tr("The whole GPU's use, read each second during the test")),
        (tr("CPU"), tr("The whole machine's CPU use, read each second during the test")),
        (tr("Frame rate"), tr("Frames per second each session encoded in the last measure")),
        (tr("Holds"), tr("The largest size with room, and how many ISO tracks it takes")),
    ] {
        let m = vbox(4);
        m.add_css_class("first-measure");
        m.set_size_request(206, 69);
        m.append(&label(name, &["t11", "muted"]));
        let v = label("—", &["first-measure-value"]);
        v.set_tooltip_text(Some(why));
        m.append(&v);
        measures.append(&m);
        values.push(v);
    }
    s2.append(&measures);
    let test_note =
        label(tr("Nothing is recorded or sent during the test: the encoder works on made-up frames and throws them away."), &["t11", "dim"]);
    test_note.set_widget_name("first-test-note");
    test_note.set_wrap(true);
    test_note.set_max_width_chars(90);
    test_note.set_justify(gtk::Justification::Center);
    test_note.set_halign(gtk::Align::Center);
    test_note.set_margin_top(16);
    s2.append(&test_note);
    let gap2 = vbox(0);
    gap2.set_vexpand(true);
    s2.append(&gap2);
    let foot2 = hbox(8);
    foot2.add_css_class("first-foot");
    let back2 = secondary(tr("Back"), None);
    back2.set_widget_name("first-back-2");
    {
        let go = go.clone();
        back2.connect_clicked(move |_| go(0));
    }
    foot2.append(&back2);
    foot2.append(&spacer());
    let skip = secondary(tr("Skip test"), None);
    skip.set_widget_name("first-skip");
    foot2.append(&skip);
    let cont2 = primary(tr("Continue"));
    // on once the test ends (or is skipped)
    cont2.set_sensitive(false);
    foot2.append(&cont2);
    s2.append(&foot2);
    steps.add_named(&s2, Some("2"));
    let test = Rc::new(TestParts {
        rows,
        gpu: values[0].clone(),
        cpu: values[1].clone(),
        rate: values[2].clone(),
        holds: values[3].clone(),
        note: test_note.clone(),
        cont: cont2.clone(),
        skip: skip.clone(),
        cells: RefCell::new(Vec::new()),
    });
    // the test runs once, when its step shows; skipping stops it after the measure under way
    let stop = Arc::new(AtomicBool::new(false));
    let started = Rc::new(std::cell::Cell::new(false));
    let start_test = {
        let (test, stop, started) = (test.clone(), stop.clone(), started.clone());
        move || {
            if started.replace(true) {
                return;
            }
            let (tx, rx) = async_channel::unbounded::<crate::performance::Test>();
            crate::performance::run_capacity(tx, stop.clone());
            let test = test.clone();
            glib::spawn_future_local(async move {
                while let Ok(m) = rx.recv().await {
                    test.show(&m);
                    if matches!(m, crate::performance::Test::Done(_)) {
                        break;
                    }
                }
            });
        }
    };
    // the probe opens the encoders' libraries (no file, no network): off the GTK thread
    {
        let (tx, rx) = async_channel::bounded::<Vec<(String, bool, String)>>(1);
        std::thread::spawn(move || {
            let found: Vec<(String, bool, String)> = cast_encode::probe()
                .into_iter()
                .map(|c| {
                    let codecs: Vec<&str> = c.codecs.iter().map(|k| codec_name(*k)).collect();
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
    s3.append(&steps_bar(2, &go));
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
    let pv = label(tr("The Studio shows the picture of the screen or window you pick (the system asks you first)."), &["t12", "muted"]);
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
    let back3 = secondary(tr("Back"), None);
    back3.set_widget_name("first-back-3");
    {
        let go = go.clone();
        back3.connect_clicked(move |_| go(1));
    }
    foot3.append(&back3);
    foot3.append(&spacer());
    let adjust_btn = secondary(tr("Adjust scenes"), Some("sliders"));
    adjust_btn.add_css_class("text");
    adjust_btn.set_widget_name("first-adjust");
    foot3.append(&adjust_btn);
    let open = primary(tr("Open the Studio"));
    foot3.append(&open);
    s3.append(&foot3);
    steps.add_named(&s3, Some("3"));

    // the flow
    {
        let steps = steps.clone();
        let card_btns = card_btns.clone();
        let st = st.clone();
        cont1.connect_clicked(move |_| {
            // the chosen profile becomes the Studio's selected scene (the app's logic applies its preset)
            if let Some((p, _)) = card_btns.iter().find(|(_, b)| b.is_active()) {
                if let Some((_, sb)) = st.profiles.iter().find(|(q, _)| q == p) {
                    sb.set_active(true);
                }
            }
            steps.set_visible_child_name("2");
            start_test();
        });
    }
    {
        let (steps, stop) = (steps.clone(), stop.clone());
        skip.connect_clicked(move |b| {
            stop.store(true, Ordering::Release);
            // skipped: nothing left to skip (the measure under way ends, and Continue comes on with it)
            b.set_visible(false);
            steps.set_visible_child_name("3");
        });
    }
    {
        let steps = steps.clone();
        cont2.connect_clicked(move |_| steps.set_visible_child_name("3"));
    }
    {
        let finish = finish.clone();
        open.connect_clicked(move |_| finish());
    }
    {
        // the first use is over, and the scene editor opens on the scenes it made
        adjust_btn.connect_clicked(move |_| {
            mark_done();
            adjust();
        });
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
list.sources.first-found > row:hover, list.sources.first-found > row:active, list.sources.first-found > row:selected { background: @k_surface; }
button.step-back { padding: 0 4px; min-height: 24px; border-radius: 4px; background: transparent; border: none; box-shadow: none; }
button.step-back:hover { background: @k_control; }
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
button.first-primary:disabled { opacity: 0.45; }
button.first-primary { min-height: 36px; padding: 0 12px; border-radius: 4px; background: @k_accent; color: @k_accent_fg; border: none; box-shadow: none; font-size: 12px; font-weight: 500; }
button.first-secondary { min-height: 36px; padding: 0 12px 0 10px; border-radius: 4px; background: transparent; border: 1px solid @k_border; box-shadow: none; }
.first-panel { padding: 24px 30px; border-radius: 8px; background: @k_surface; border: 1px solid @k_border; }
.first-row { min-height: 28px; }
.first-measure { padding: 12px 16px; border-radius: 8px; background: @k_sunken; border: 1px solid @k_border; }
.first-measure-value { font-size: 18px; font-weight: 600; color: @k_text; }
.enc-run { border-radius: 99px; background: @k_accent; }
progressbar.first-bar trough { min-height: 4px; border-radius: 99px; background: @k_control; }
progressbar.first-bar progress { min-height: 4px; border-radius: 99px; background: @k_accent; }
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

    /// "← → choose · Enter continues" is what the keys do: the arrows pick the card beside (going round), Enter
    /// continues; other keys are left to the focused control.
    #[test]
    fn the_arrows_choose_and_enter_continues() {
        use gtk::gdk::Key;
        assert_eq!(profile_step_key(Key::Right, 0, 4), Some(StepKey::Pick(1)));
        assert_eq!(profile_step_key(Key::Right, 3, 4), Some(StepKey::Pick(0)), "round");
        assert_eq!(profile_step_key(Key::Left, 0, 4), Some(StepKey::Pick(3)), "round");
        assert_eq!(profile_step_key(Key::KP_Left, 2, 4), Some(StepKey::Pick(1)));
        assert_eq!(profile_step_key(Key::Return, 2, 4), Some(StepKey::Continue));
        assert_eq!(profile_step_key(Key::KP_Enter, 2, 4), Some(StepKey::Continue));
        assert_eq!(profile_step_key(Key::space, 2, 4), None, "Space toggles the focused card itself");
        assert_eq!(profile_step_key(Key::Right, 0, 0), None);
    }

    /// The first use's widget tests on every run of the tests, on a private display.
    #[test]
    fn the_first_use_on_a_private_display() {
        crate::on_private_display("first_use::tests::every_profile_is_a_card_to_choose");
        crate::on_private_display("first_use::tests::the_steps_bar_goes_back");
    }

    /// Every profile, Custom too, is a card one can choose, with a picture (the design's, or Custom's "+"); the codecs
    /// are named as people know them.
    #[test]
    #[ignore = "needs a display (headless: xvfb-run -a)"]
    fn every_profile_is_a_card_to_choose() {
        crate::on_gtk(|| {
            assert_eq!(CARDS.len(), Profile::ALL.len(), "a card per profile");
            for (p, ic) in CARDS {
                let b = profile_card(p, ic);
                assert!(b.is_sensitive(), "{p:?}: a card that cannot be chosen");
                assert!(b.tooltip_text().is_none(), "{p:?}: no 'not yet' hint");
                assert_eq!(profile_picture(p).is_some(), p != Profile::Custom, "{p:?}");
            }
            assert_eq!(codec_name(cast_core::VideoCodec::H264), "H.264");
            assert_eq!(codec_name(cast_core::VideoCodec::Hevc), "HEVC");
        });
    }

    /// The steps already done are buttons back to them; the step on and the ones ahead are not.
    #[test]
    #[ignore = "needs a display (headless: xvfb-run -a)"]
    fn the_steps_bar_goes_back() {
        crate::on_gtk(|| {
            let went = Rc::new(std::cell::Cell::new(None));
            let go: Rc<dyn Fn(usize)> = {
                let went = went.clone();
                Rc::new(move |i| went.set(Some(i)))
            };
            fn buttons(w: &gtk::Widget, out: &mut Vec<gtk::Button>) {
                if let Some(b) = w.downcast_ref::<gtk::Button>() {
                    out.push(b.clone());
                }
                let mut c = w.first_child();
                while let Some(x) = c {
                    buttons(&x, out);
                    c = x.next_sibling();
                }
            }
            for (current, back) in [(0usize, 0usize), (1, 1), (2, 2)] {
                let mut bs = Vec::new();
                buttons(steps_bar(current, &go).upcast_ref(), &mut bs);
                assert_eq!(bs.len(), back, "step {current}: one button per step done");
                for (i, b) in bs.iter().enumerate() {
                    b.emit_clicked();
                    assert_eq!(went.take(), Some(i), "back to step {i}");
                }
            }
        });
    }

    fn studio_widgets() -> Studio {
        let mut profiles: Vec<(Profile, gtk::ToggleButton)> = Vec::new();
        for p in Profile::ALL {
            let b = gtk::ToggleButton::new();
            if let Some((_, first)) = profiles.first() {
                b.set_group(Some(first));
            }
            profiles.push((p, b));
        }
        profiles[1].1.set_active(true);
        Studio {
            window: gtk::ApplicationWindow::builder().build(),
            profiles,
            desktop: gtk::Switch::new(),
            mic: gtk::Switch::new(),
            cursor: gtk::CheckButton::new(),
            folder: Rc::new(RefCell::new(PathBuf::from("/tmp/x"))),
            folder_label: gtk::Label::new(None),
        }
    }

    /// The first use's import is the Control page's, strict: a good file sets the Studio and lights its profile's card;
    /// a bad one changes nothing and says why.
    #[test]
    #[ignore = "needs a display (headless: xvfb-run -a)"]
    fn importing_a_configuration_sets_the_studio() {
        crate::on_gtk(|| {
            let dir = cast_core::testing::path("kalango-cast-first-import");
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::create_dir_all(&dir).unwrap();
            let st = studio_widgets();
            let mut cards: Vec<(Profile, gtk::ToggleButton)> = Vec::new();
            for p in Profile::ALL {
                let b = gtk::ToggleButton::new();
                if let Some((_, first)) = cards.first() {
                    b.set_group(Some(first));
                }
                cards.push((p, b));
            }
            cards[0].1.set_active(true);
            let note = gtk::Label::new(None);
            // the folder it names is one of the person's own that exists (importing checks it, as Choose folder does)
            std::fs::create_dir_all(dir.join("Vídeos")).unwrap();
            let good = dir.join("a.kalcast.toml");
            let text = crate::control::to_toml(&crate::control::Choices {
                profile: Profile::Podcast,
                desktop_audio: false,
                mic: true,
                cursor: false,
                folder: dir.join("Vídeos"),
            });
            std::fs::write(&good, text).unwrap();
            assert_eq!(import_into(&st, &cards, &note, &good), Ok(Profile::Podcast));
            assert!(st.profiles.iter().any(|(p, b)| *p == Profile::Podcast && b.is_active()), "the Studio's profile");
            assert!(cards.iter().any(|(p, b)| *p == Profile::Podcast && b.is_active()), "the card lit");
            assert!(!st.desktop.is_active() && st.mic.is_active() && !st.cursor.is_active());
            assert_eq!(*st.folder.borrow(), dir.join("Vídeos"));
            assert_eq!(note.label(), tr("Imported: the Studio now uses these choices."));
            // a key it does not know: nothing changes, and why
            let bad = dir.join("b.kalcast.toml");
            std::fs::write(&bad, "[perfil]\ntipo = \"gamer\"\n[som]\nvolume = true\n").unwrap();
            assert!(import_into(&st, &cards, &note, &bad).is_err());
            assert!(st.profiles.iter().any(|(p, b)| *p == Profile::Podcast && b.is_active()), "unchanged");
            assert!(note.label().starts_with(&trf("Not imported: {why}", &[("why", String::new())])), "{}", note.label());
            // too big to be a configuration
            let big = dir.join("c.kalcast.toml");
            std::fs::write(&big, "#".repeat(70 * 1024)).unwrap();
            assert!(import_into(&st, &cards, &note, &big).is_err());
            let _ = std::fs::remove_dir_all(&dir);
        });
    }

    /// The test of the machine shows what its messages say: the size measured, its verdicts once its three cells are
    /// in, the readings, what the machine holds, and Continue on at the end (also when it fails).
    #[test]
    #[ignore = "needs a display (headless: xvfb-run -a)"]
    fn the_test_of_the_machine_shows_its_measures() {
        use crate::performance::{Capacity, Test};
        crate::on_gtk(|| {
            let parts = TestParts {
                rows: crate::performance::capacity_sizes().iter().map(|n| SizeRow::new(n)).collect(),
                gpu: gtk::Label::new(None),
                cpu: gtk::Label::new(None),
                rate: gtk::Label::new(None),
                holds: gtk::Label::new(None),
                note: gtk::Label::new(None),
                cont: gtk::Button::new(),
                skip: gtk::Button::new(),
                cells: RefCell::new(Vec::new()),
            };
            parts.cont.set_sensitive(false);
            parts.show(&Test::Step(1, 1));
            assert!(parts.rows[1].sub.label().contains('2'), "{}", parts.rows[1].sub.label());
            assert!(parts.rows[1].bar.is_visible());
            parts.show(&Test::Reading(Some(11.4), Some(64)));
            assert_eq!((parts.cpu.label().as_str(), parts.gpu.label().as_str()), ("11 %", "64 %"));
            parts.show(&Test::Reading(None, None));
            assert_eq!(parts.gpu.label().as_str(), tr("no reading"), "no NVML: said, not made up");
            let mut c = Capacity { when: 1, encoder: "NVENC".into(), ..Capacity::default() };
            for (j, fps) in [300.0, 70.0, 20.0].into_iter().enumerate() {
                parts.show(&Test::Cell(1, j, fps));
                c.fps.push((1, j, fps));
            }
            assert_eq!(parts.rate.label().as_str(), trf("{n} fps", &[("n", "20".into())]));
            let sub = parts.rows[1].sub.label();
            assert!([tr("room"), tr("at the limit"), tr("no")].iter().all(|w| sub.contains(w)), "{sub}");
            assert!(!parts.rows[1].bar.is_visible());
            assert!(!parts.cont.is_sensitive(), "on only at the end");
            assert!(parts.skip.is_visible(), "the test can be skipped while it runs");
            c.fps.extend([(0, 0, 300.0), (0, 1, 300.0), (0, 2, 300.0)]);
            parts.show(&Test::Done(Ok(c.clone())));
            assert_eq!(parts.holds.label().as_str(), c.summary().unwrap().as_str());
            assert!(parts.note.label().contains("NVENC"));
            assert!(parts.cont.is_sensitive());
            assert!(!parts.skip.is_visible(), "nothing left to skip once the test ends");
            // a test that could not run says why, and lets the person go on
            parts.cont.set_sensitive(false);
            parts.show(&Test::Done(Err("No encoder is available on this machine.".into())));
            assert!(parts.note.label().contains("No encoder"), "{}", parts.note.label());
            assert!(parts.cont.is_sensitive());
        });
    }
}
