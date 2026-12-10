//! "Pós-gravação" (page "34 · Kalango Cast", frame "Pós-gravação"): what was recorded. The engine writes MP4 files to the
//! output folder: they are listed, played, shown in the folder and opened in the Craft apps installed here (FilmCraft,
//! EffectCraft, SoundCraft), and saved as a project file for other editors (DaVinci Resolve, Premiere Pro, Final Cut
//! Pro, OpenTimelineIO: [`crate::project_export`]), by hand or automatically when a recording ends. The Director's summary,
//! highlights and titles are [`crate::after_director`]'s; the design's "the Director sends the highlights to FilmCraft" is
//! not offered (the clips are the person's to approve first).

use std::cell::RefCell;
use std::path::{Path, PathBuf};
use std::rc::Rc;

use cast_core::{tr, trf};
use gtk::glib;
use gtk::prelude::*;

use crate::after_director;
use crate::project_export::{self, Auto, Kind};
use crate::recap;
use crate::ui::widgets::{hbox, icon, label, line_height, spacer, vbox};

thread_local! {
    /// What the page does when a recording was saved.
    static SAVED: RefCell<Option<Rc<dyn Fn()>>> = const { RefCell::new(None) };
    /// The recording another page asked this one to show ([`want_open`]).
    static OPEN: RefCell<Option<PathBuf>> = const { RefCell::new(None) };
}

/// The page, when next filled, shows `recording` (asked for on another page: the recovery card's "Open in After
/// recording"), not the newest in its place.
pub fn want_open(recording: &Path) {
    OPEN.with(|o| *o.borrow_mut() = Some(recording.to_path_buf()));
}

/// A recording of this app was saved (and its project files, when they were asked for): the page, if seen, shows it. On
/// the GTK thread.
pub fn recording_saved() {
    let show = SAVED.with(|s| s.borrow().clone());
    if let Some(show) = show {
        show();
    }
}

/// Lists the folder again (set once the page is made).
type Refill = Rc<RefCell<Option<Rc<dyn Fn()>>>>;

/// Shows a recording (or none) in the page.
type Pick = Rc<dyn Fn(Option<&Recording>)>;

/// A recording in the output folder.
#[derive(Clone, Debug, PartialEq)]
pub struct Recording {
    pub path: PathBuf,
    pub bytes: u64,
    /// Seconds since the epoch of its last change.
    pub modified: i64,
}

/// Where a file goes among the ones written at the same moment: a recording's own name first, then its other files
/// (`<name> · 9x16.mp4`, `<name> · 1x1.mp4`, `<name> · ISO …`) right after it.
fn family(p: &Path) -> (String, bool, String) {
    let name = p.file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_default();
    let stem = name.rsplit_once('.').map_or(name.as_str(), |(s, _)| s);
    match stem.split_once(" · ") {
        Some((base, _)) => (base.to_string(), true, name.clone()),
        None => (stem.to_string(), false, name.clone()),
    }
}

/// The MP4 files of a folder, newest first, a recording's other formats right after it (no file is opened: only the
/// folder's entries and their sizes).
pub fn list(dir: &Path) -> Vec<Recording> {
    let mut out: Vec<Recording> = std::fs::read_dir(dir)
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|e| {
            let p = e.path();
            let is_mp4 = p.extension().and_then(|x| x.to_str()).is_some_and(|x| x.eq_ignore_ascii_case("mp4"));
            let md = e.metadata().ok()?;
            if !is_mp4 || !md.is_file() {
                return None;
            }
            let modified = md.modified().ok()?.duration_since(std::time::UNIX_EPOCH).ok()?.as_secs() as i64;
            Some(Recording { path: p, bytes: md.len(), modified })
        })
        .collect();
    out.sort_by(|a, b| b.modified.cmp(&a.modified).then_with(|| family(&a.path).cmp(&family(&b.path))));
    out
}

/// "1,2 GB" / "830 MB" / "12 kB" in the person's language (comma decimals in pt-BR, as the design writes them).
pub fn human_size(bytes: u64) -> String {
    let (v, unit) = match bytes {
        b if b >= 1_000_000_000 => (b as f64 / 1e9, "GB"),
        b if b >= 1_000_000 => (b as f64 / 1e6, "MB"),
        b => (b as f64 / 1e3, "kB"),
    };
    let s = if v < 10.0 { format!("{v:.1}") } else { format!("{v:.0}") };
    format!("{} {unit}", s.replace('.', ","))
}

fn when(secs: i64) -> String {
    glib::DateTime::from_unix_local(secs).ok().and_then(|d| d.format("%d/%m %H:%M").ok()).map(|s| s.to_string()).unwrap_or_default()
}

/// What a file of the list is, said under its name (a highlight cut from a recording was "recording · MP4"; a project's
/// sound track and an ISO picture were "highlight" and "ISO sound track"): a recording, one of its other formats, an
/// ISO file (a sound or a source's picture), a sound track copied for its project, or a clip cut from a recording that
/// is in the list.
fn row_kind(path: &Path, all: &[Recording]) -> &'static str {
    let stem = path.file_stem().map(|n| n.to_string_lossy().to_string()).unwrap_or_default();
    for f in cast_core::Format::ALL {
        if stem.ends_with(&format!(" · {}", f.file_tag())) {
            return match f {
                cast_core::Format::Vertical => tr("recording in 9:16 · MP4"),
                cast_core::Format::Square => tr("recording in 1:1 · MP4"),
                cast_core::Format::Landscape => tr("recording in 16:9 · MP4"),
            };
        }
    }
    // (its name does not say whether it is a sound or a picture: one alone in its own file, the ISO setting's name)
    if stem.contains(" · ISO ") {
        return tr("ISO file · MP4");
    }
    if crate::otio_export::is_track_file(path) {
        return tr("sound track of the project (.otio) · MP4");
    }
    let cut_from = stem.split_once(" · ").map(|(base, _)| path.with_file_name(format!("{base}.mp4")));
    if cut_from.is_some_and(|main| all.iter().any(|r| r.path == main)) {
        return tr("highlight in 9:16 · MP4");
    }
    tr("recording · MP4")
}

/// The recording made since the listing `before` (the newest new one that is a recording itself, not a highlight, a
/// format's copy or a sound track of one): shown first once it ends, rather than the one shown before it. None on the
/// first listing (the newest is shown anyway).
fn just_made(before: &[Recording], now: &[Recording]) -> Option<PathBuf> {
    if before.is_empty() {
        return None;
    }
    let new = |r: &&Recording| !before.iter().any(|b| b.path == r.path);
    now.iter().filter(new).find(|r| row_kind(&r.path, now) == tr("recording · MP4")).map(|r| r.path.clone())
}

fn file_name(p: &Path) -> String {
    cast_core::text::escape_unsafe(&p.file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_default())
}

/// The Craft apps of the design's "Abrir em…", with what they get; only the ones installed here can be pressed.
const CRAFT: [(&str, &str, &str); 3] =
    [("FilmCraft", "filmcraft", "video"), ("EffectCraft", "effectcraft", "spark"), ("SoundCraft", "soundcraft", "music")];

pub fn installed(bin: &str) -> bool {
    std::env::var_os("PATH").is_some_and(|paths| std::env::split_paths(&paths).any(|d| d.join(bin).is_file()))
}

/// What can be pressed, worked out again from what there is each time the page is filled (never from what was
/// pressable before): a recording to act on, and each Craft app installed here.
#[derive(Clone, Copy, Debug, PartialEq)]
struct Actions {
    reveal: bool,
    film: bool,
    craft: [bool; CRAFT.len()],
    /// The "Arquivo final" card (shows the recording in its folder).
    final_file: bool,
    /// "Outros editores": the project files.
    export: bool,
}

fn actions(have: bool, installed: impl Fn(&str) -> bool) -> Actions {
    Actions {
        reveal: have,
        film: have && installed("filmcraft"),
        craft: CRAFT.map(|(_, bin, _)| have && installed(bin)),
        final_file: have,
        export: have,
    }
}

/// What a Craft app's card says: whether it is here, and whether there is a recording for it.
fn craft_note(installed: bool, have: bool) -> &'static str {
    match (installed, have) {
        (false, _) => tr("Not installed"),
        (true, true) => tr("Installed: opens the recording"),
        (true, false) => tr("Installed: no recording to open yet"),
    }
}

/// What saving a file did, said: where it is, or why it is not.
fn saved_text(path: &Path, done: Result<(), String>) -> String {
    let shown = cast_core::text::escape_unsafe(&path.display().to_string());
    match done {
        Ok(()) => trf("Saved: {path}", &[("path", shown)]),
        Err(why) => trf("Not saved: {why}", &[("why", trf("{path}: {why}", &[("path", shown), ("why", why)]))]),
    }
}

fn open_in(bin: &str, file: &Path) {
    // the app starts as the person's own program, off the GTK thread
    let (bin, file) = (bin.to_string(), file.to_path_buf());
    std::thread::spawn(move || {
        // this thread waits for the app (no zombie left when it closes)
        let spawned = cast_core::fork::spawn(std::process::Command::new(bin).arg(file));
        if let Ok(mut c) = spawned {
            let _ = c.wait();
        }
    });
}

fn show_in_folder(window: &gtk::Window, file: &Path) {
    crate::dialogs::reveal(window, crate::dialogs::Reveal::FileIn(file.to_path_buf()));
}

fn panel() -> gtk::Box {
    let p = vbox(0);
    p.add_css_class("studio-panel");
    p
}

fn later_note(text: &str) -> gtk::Label {
    let l = label(text, &["t11", "muted"]);
    l.set_wrap(true);
    l.set_max_width_chars(1);
    l.set_hexpand(true);
    l
}

/// The page. `folder` is the output folder the Studio records to (it changes when the person chooses another).
pub fn page(window: &gtk::ApplicationWindow, folder: Rc<RefCell<PathBuf>>) -> gtk::Box {
    let root = vbox(0);
    root.add_css_class("after-page");
    let selected: Rc<RefCell<Option<Recording>>> = Rc::new(RefCell::new(None));

    // header (56 px): what, how much, actions
    let head = hbox(8);
    head.add_css_class("after-head");
    let titles = vbox(3);
    titles.set_valign(gtk::Align::Center);
    let title = label(tr("After recording"), &["t16", "semibold"]);
    line_height(&title, 19);
    titles.append(&title);
    let summary = crate::ui::widgets::subtitle("");
    titles.append(&summary);
    head.append(&titles);
    head.append(&spacer());
    let head_btn = |text: &str, ic: &'static str, primary: bool| {
        let r = hbox(6);
        r.append(&icon(ic, 14, &[if primary { "on-accent" } else { "text2" }]));
        r.append(&label(text, &["t12", "medium"]));
        let b = gtk::Button::builder().child(&r).css_classes(["after-btn"]).valign(gtk::Align::Center).build();
        if primary {
            b.add_css_class("primary");
        }
        b
    };
    let reveal = head_btn(tr("Show in folder"), "folder", false);
    head.append(&reveal);
    let film = head_btn(tr("Open in FilmCraft"), "send", true);
    head.append(&film);
    root.append(&head);
    let line = hbox(0);
    line.add_css_class("hline");
    root.append(&line);

    let body = hbox(0);
    body.set_vexpand(true);
    let left = vbox(16);
    left.add_css_class("after-left");
    left.set_hexpand(true);
    let top = hbox(16);
    // the player (533 × 300)
    let video = gtk::Video::new();
    video.add_css_class("after-player");
    video.set_size_request(533, 300);
    video.set_autoplay(false);
    video.set_valign(gtk::Align::Start);
    top.append(&video);
    // the recordings of the folder (in the design's place of the chapters)
    let list_col = vbox(6);
    list_col.set_hexpand(true);
    let lh = hbox(8);
    lh.append(&label(&tr("Recordings in this folder").to_uppercase(), &["t11", "semibold", "muted", "caps"]));
    lh.append(&spacer());
    let refresh = gtk::Button::builder().css_classes(["toolbtn"]).tooltip_text(tr("Update the list")).build();
    refresh.set_child(Some(&icon("undo", 24, &["muted-fg"])));
    lh.append(&refresh);
    list_col.append(&lh);
    let rows = gtk::ListBox::builder().selection_mode(gtk::SelectionMode::Single).css_classes(["sources"]).name("after-recordings").build();
    let empty = later_note("");
    let scroll = gtk::ScrolledWindow::builder().hscrollbar_policy(gtk::PolicyType::Never).child(&rows).build();
    scroll.set_size_request(-1, 268);
    list_col.append(&scroll);
    list_col.append(&empty);
    top.append(&list_col);
    left.append(&top);

    // the timeline and sharing (1276 × 472)
    let tl = panel();
    tl.set_vexpand(true);
    let tlb = vbox(10);
    tlb.add_css_class("studio-panel-body");
    tlb.set_margin_top(12);
    tlb.append(&label(tr("Chapters (the markers of the recording)"), &["t12", "semibold"]));
    let chapters = vbox(4);
    tlb.append(&chapters);
    let chapters_note = later_note("");
    tlb.append(&chapters_note);
    let track = hbox(12);
    track.append(&label(tr("Program"), &["t11", "muted"]));
    let bar = hbox(0);
    bar.add_css_class("after-track");
    bar.set_hexpand(true);
    bar.set_size_request(-1, 30);
    track.append(&bar);
    tlb.append(&track);
    // (the Director's summary goes here: made below, once the page's parts it uses are)
    let summary_place = vbox(0);
    summary_place.set_margin_top(16);
    tlb.append(&summary_place);
    let share_t = label(tr("Share"), &["t13", "semibold"]);
    share_t.set_margin_top(16);
    tlb.append(&share_t);
    let share = hbox(12);
    share.set_homogeneous(true);
    let share_card = |title: &str, what: &str, ic: &'static str, live: bool| {
        let c = hbox(12);
        c.append(&icon(ic, 20, &[if live { "accent-fg" } else { "muted-fg" }]));
        let col = vbox(4);
        col.append(&label(title, &["t12", "semibold"]));
        col.append(&later_note(what));
        c.append(&col);
        let b = gtk::Button::builder().child(&c).css_classes(["after-share"]).sensitive(live).build();
        b.set_size_request(-1, 76);
        b.set_hexpand(true);
        b
    };
    let s1 = share_card(
        tr("Summary and chapters"),
        tr("The summary and the markers as chapters, in Markdown with the times: for the class or the meeting's notes."),
        "doc",
        true,
    );
    let s2 = share_card(
        tr("Highlights in 9:16"),
        tr("Short vertical clips of the best moments, with their captions: you choose which ones first."),
        "phone",
        true,
    );
    s2.set_widget_name("share-highlights");
    let s3 = share_card(tr("Final file"), tr("The MP4 as recorded, with no re-encoding: show it in its folder."), "folder", true);
    // each shown only when it has something to act on (set when the page is filled): never a card that cannot be pressed
    for s in [&s1, &s2, &s3] {
        s.set_visible(false);
    }
    share.append(&s1);
    share.append(&s2);
    share.append(&s3);
    tlb.append(&share);
    // what saving the summary did: where it went, or why not (O08: it was saved, or not, in silence)
    let share_note = later_note("");
    share_note.set_widget_name("after-share-note");
    share_note.set_visible(false);
    tlb.append(&share_note);
    tl.append(&tlb);
    left.append(&tl);
    body.append(&left);

    // the right column (420 px): open in, suggestions
    // the design's column: every gap as drawn (title, line, three 52 px editors 6 apart, chips, automatic, titles)
    let right = vbox(0);
    right.add_css_class("after-right");
    // 420 as drawn: its wrapped texts would otherwise ask it to share the window's extra width
    right.set_size_request(420, -1);
    right.set_hexpand(false);
    let open_t = label(tr("Open in…"), &["t14", "semibold"]);
    line_height(&open_t, 17);
    right.append(&open_t);
    let open_s = later_note(tr("The file goes as it is, with no re-encoding."));
    open_s.set_margin_top(3);
    right.append(&open_s);
    let mut craft_btns: Vec<(gtk::Button, &'static str, gtk::Label)> = Vec::new();
    for (i, (name, bin, ic)) in CRAFT.into_iter().enumerate() {
        let r = hbox(10);
        let tile = hbox(0);
        tile.add_css_class("add-tile");
        tile.set_size_request(32, 32);
        tile.set_valign(gtk::Align::Center);
        tile.append(&icon(ic, 32, &["accent-fg"]));
        r.append(&tile);
        // the name 8 px from the top, as drawn (a one-line text below does not move it)
        let col = vbox(3);
        col.set_valign(gtk::Align::Start);
        col.set_margin_top(7);
        let n = label(name, &["t12", "semibold"]);
        line_height(&n, 15);
        col.append(&n);
        // what it says and whether it can be pressed: set when the page is filled (the folder's recordings are known)
        let note = label(craft_note(installed(bin), false), &["t11", "muted"]);
        line_height(&note, 13);
        col.append(&note);
        r.append(&col);
        let b = gtk::Button::builder().child(&r).css_classes(["after-open"]).visible(false).build();
        b.set_size_request(388, 52);
        b.set_margin_top(if i == 0 { 13 } else { 6 });
        right.append(&b);
        craft_btns.push((b, bin, note));
    }
    // the Craft apps that are not here (their buttons are not shown): said, and where they come from
    let craft_missing = later_note("");
    craft_missing.set_margin_top(6);
    right.append(&craft_missing);
    let others = label(tr("Other editors (project file)"), &["t11", "medium", "muted"]);
    line_height(&others, 13);
    others.set_margin_top(10);
    right.append(&others);
    let chips = hbox(6);
    chips.set_margin_top(7);
    // each saves the chosen recording's project file for its editor (on only with a recording: set when the page is filled)
    let export_btns: Vec<(gtk::Button, Kind)> = Kind::ALL
        .into_iter()
        .map(|kind| {
            let b = gtk::Button::builder().label(kind.label()).css_classes(["first-chip", "after-chip"]).visible(false).build();
            b.set_tooltip_text(Some(kind.about()));
            chips.append(&b);
            (b, kind)
        })
        .collect();
    right.append(&chips);
    // what the last export did (or why there is nothing to export)
    let export_note = later_note("");
    export_note.set_margin_top(6);
    export_note.set_visible(false);
    right.append(&export_note);
    // "Automático ao terminar": the project files written next to each recording of this app when it ends
    let auto = hbox(8);
    auto.add_css_class("after-auto");
    auto.add_css_class("after-auto-row");
    auto.set_margin_top(14);
    auto.set_size_request(-1, 58);
    let aic = icon("spark", 16, &["accent-fg"]);
    aic.set_valign(gtk::Align::Start);
    aic.set_margin_top(3);
    auto.append(&aic);
    let ac = vbox(3);
    ac.set_hexpand(true);
    let at = label(tr("Automatic when it ends"), &["t12", "semibold"]);
    line_height(&at, 15);
    ac.append(&at);
    ac.append(&later_note(tr("When a recording of this app ends, the project files chosen here are written next to it.")));
    // which files (shown with the switch on)
    let auto_kinds = gtk::FlowBox::builder().selection_mode(gtk::SelectionMode::None).column_spacing(6).row_spacing(6).build();
    auto_kinds.set_margin_top(6);
    auto_kinds.set_visible(false);
    let kind_btns: Vec<(gtk::ToggleButton, Kind)> = Kind::ALL
        .into_iter()
        .map(|kind| {
            let b = gtk::ToggleButton::builder().label(kind.label()).css_classes(["first-chip", "after-chip", "after-kind"]).build();
            b.set_tooltip_text(Some(kind.about()));
            auto_kinds.insert(&b, -1);
            (b, kind)
        })
        .collect();
    // and open the project in FilmCraft: offered only when FilmCraft is here (it opens these files from its command line)
    let open_fc = gtk::ToggleButton::builder().label(tr("Open in FilmCraft")).css_classes(["first-chip", "after-chip", "after-kind"]).build();
    open_fc.set_tooltip_text(Some(tr("Also open the project in FilmCraft when the recording ends (the .otio file when it is chosen)")));
    open_fc.set_visible(installed("filmcraft"));
    auto_kinds.insert(&open_fc, -1);
    ac.append(&auto_kinds);
    let auto_note = later_note("");
    auto_note.set_visible(false);
    ac.append(&auto_note);
    auto.append(&ac);
    // on once what was kept is read (when the page is filled)
    let auto_sw = gtk::Switch::builder().valign(gtk::Align::Start).sensitive(false).css_classes(["toggle30"]).build();
    auto_sw.set_tooltip_text(Some(tr("Write the chosen project files next to each recording when it ends")));
    auto_sw.set_margin_top(3);
    auto.append(&auto_sw);
    right.append(&auto);
    let chip = hbox(6);
    chip.add_css_class("first-chip");
    chip.add_css_class("after-recode");
    chip.set_halign(gtk::Align::Start);
    chip.set_margin_top(8);
    let chip_dot = hbox(0);
    chip_dot.add_css_class("after-dot");
    chip_dot.set_size_request(6, 6);
    chip_dot.set_valign(gtk::Align::Center);
    chip.append(&chip_dot);
    let chip_l = label("", &["t11", "medium"]);
    chip.append(&chip_l);
    right.append(&chip);
    let sug = label(tr("Suggested titles"), &["t14", "semibold"]);
    line_height(&sug, 17);
    sug.set_margin_top(14);
    right.append(&sug);
    let titles_place = vbox(0);
    titles_place.set_margin_top(7);
    right.append(&titles_place);
    body.append(&right);
    root.append(&body);
    // narrow windows: the right column goes under, then the player over the list, then the sharing cards stack
    crate::ui::widgets::reflow(&body, 1400, vec![(right.clone().upcast(), 420)]);
    crate::ui::widgets::reflow(&top, 1100, vec![]);
    crate::ui::widgets::reflow(&share, 1100, vec![]);

    let current: Rc<RefCell<Vec<Recording>>> = Rc::new(RefCell::new(Vec::new()));
    // the recording to show once the folder is listed again (None: the one shown), and the listing, for the Director
    let next: Rc<RefCell<Option<PathBuf>>> = Rc::default();
    let refill: Refill = Rc::default();
    // "Summary and chapters" can be saved when there is one of them
    let can_save: Rc<dyn Fn()> = {
        let (selected, s1) = (selected.clone(), s1.clone());
        Rc::new(move || {
            let some = selected
                .borrow()
                .as_ref()
                .is_some_and(|r| after_director::summary_of(&r.path).is_some() || !cast_core::markers::read(&recap::main_of(&r.path)).is_empty());
            // (with neither, the chapters and the summary above say why there is nothing to save)
            s1.set_visible(some);
        })
    };
    let director = after_director::panels(after_director::Page {
        refresh: {
            let (next, refill) = (next.clone(), refill.clone());
            Box::new(move |at| {
                *next.borrow_mut() = at;
                let f = refill.borrow().clone();
                if let Some(f) = f {
                    f();
                }
            })
        },
        play: {
            let video = video.clone();
            Box::new(move |at| {
                if let Some(m) = video.media_stream() {
                    m.seek((at * 1e6) as i64);
                    m.play();
                }
            })
        },
        changed: {
            let can_save = can_save.clone();
            Box::new(move || can_save())
        },
        highlights: {
            let s2 = s2.clone();
            // (with neither captions nor markers, the chapters and the summary above say so)
            Box::new(move |there| s2.set_visible(there))
        },
    });
    summary_place.append(&director.summary);
    tlb.append(&director.highlights);
    titles_place.append(&director.titles);
    {
        let director = director.clone();
        s2.connect_clicked(move |_| director.find_highlights());
    }
    // the chosen recording: title, player, chapters (its markers file)
    let pick: Pick = {
        let (title, video, selected, chapters, chapters_note, can_save) =
            (title.clone(), video.clone(), selected.clone(), chapters.clone(), chapters_note.clone(), can_save.clone());
        Rc::new(move |r: Option<&Recording>| {
            let same = selected.borrow().as_ref().map(|s| s.path.clone()) == r.map(|r| r.path.clone());
            while let Some(c) = chapters.first_child() {
                chapters.remove(&c);
            }
            let Some(r) = r else {
                title.set_label(tr("After recording"));
                video.set_media_stream(None::<&gtk::MediaStream>);
                *selected.borrow_mut() = None;
                chapters_note.set_label("");
                can_save();
                director.show(None);
                return;
            };
            title.set_label(&trf("After recording · {name}", &[("name", file_name(&r.path))]));
            // (the one shown already plays on)
            if !same {
                video.set_media_stream(Some(&crate::player::Recording::open(&r.path)));
            }
            *selected.borrow_mut() = Some(r.clone());
            director.show(Some(&r.path));
            let marks = cast_core::markers::read(&recap::main_of(&r.path));
            for m in &marks {
                let row = hbox(12);
                row.add_css_class("after-chapter");
                row.append(&label(&cast_core::markers::clock(m.at_s), &["t11", "mono", "muted"]));
                row.append(&label(&m.label, &["t12", "medium"]));
                chapters.append(&row);
            }
            chapters_note.set_label(if marks.is_empty() {
                tr("No markers in this recording: while recording, M or the flag marks a moment.")
            } else {
                ""
            });
            can_save();
        })
    };
    {
        let (current, pick) = (current.clone(), pick.clone());
        rows.connect_row_selected(move |_, row| {
            if let Some(r) = row.and_then(|row| current.borrow().get(row.index() as usize).cloned()) {
                pick(Some(&r));
            }
        });
    }
    // "Automático ao terminar": what is kept, shown in the switch and the files' buttons (`loading`: set by the page,
    // not by the person)
    let auto_state: Rc<RefCell<Auto>> = Rc::new(RefCell::new(Auto::default()));
    let loading = Rc::new(std::cell::Cell::new(false));
    // read once, the first time the page is shown: from then on what the person sets here is the truth (a later read
    // could land before a write still on its way and undo it)
    let auto_read = Rc::new(std::cell::Cell::new(false));
    let show_auto: Rc<dyn Fn(&Auto)> = {
        let (sw, kinds, btns, open_fc, loading) = (auto_sw.clone(), auto_kinds.clone(), kind_btns.clone(), open_fc.clone(), loading.clone());
        Rc::new(move |a: &Auto| {
            loading.set(true);
            sw.set_active(a.on);
            sw.set_sensitive(true);
            kinds.set_visible(a.on);
            for (b, k) in &btns {
                b.set_active(a.kinds.contains(k));
            }
            open_fc.set_active(a.open_in_filmcraft);
            open_fc.set_visible(installed("filmcraft"));
            loading.set(false);
        })
    };
    let keep: Rc<dyn Fn(Auto)> = {
        let note = auto_note.clone();
        Rc::new(move |a: Auto| {
            let rx = project_export::keep_auto(project_export::auto_path(), a);
            let note = note.clone();
            glib::spawn_future_local(async move {
                if let Ok(Err(why)) = rx.recv().await {
                    note.set_label(&trf("Could not save: {why}", &[("why", cast_core::text::humane(&why))]));
                    note.set_visible(true);
                }
            });
        })
    };
    {
        let (state, show, keep, loading) = (auto_state.clone(), show_auto.clone(), keep.clone(), loading.clone());
        auto_sw.connect_active_notify(move |sw| {
            if loading.get() {
                return;
            }
            let a = {
                let mut a = state.borrow_mut();
                a.on = sw.is_active();
                // turned on with nothing chosen: DaVinci Resolve's file (the one of these editors that runs on Linux)
                if a.on && a.kinds.is_empty() {
                    a.kinds = vec![Kind::Resolve];
                }
                a.clone()
            };
            show(&a);
            keep(a);
        });
    }
    {
        let (state, keep, loading) = (auto_state.clone(), keep.clone(), loading.clone());
        open_fc.connect_toggled(move |b| {
            if loading.get() {
                return;
            }
            let a = {
                let mut a = state.borrow_mut();
                a.open_in_filmcraft = b.is_active();
                a.clone()
            };
            keep(a);
        });
    }
    for (b, _) in &kind_btns {
        let (state, show, keep, loading, btns) = (auto_state.clone(), show_auto.clone(), keep.clone(), loading.clone(), kind_btns.clone());
        b.connect_toggled(move |_| {
            if loading.get() {
                return;
            }
            let a = {
                let mut a = state.borrow_mut();
                a.kinds = btns.iter().filter(|(b, _)| b.is_active()).map(|(_, k)| *k).collect();
                // nothing chosen: nothing to do when a recording ends, so it is off
                if a.kinds.is_empty() {
                    a.on = false;
                }
                a.clone()
            };
            show(&a);
            keep(a);
        });
    }
    // what is there only with a recording (with none: no empty list, no chapters, summary or sharing card, no project
    // files' line, no re-encoding chip, no titles; one line says why, T49)
    let only_with: Vec<gtk::Widget> = vec![
        scroll.clone().upcast(),
        tl.clone().upcast(),
        others.clone().upcast(),
        chips.clone().upcast(),
        chip.clone().upcast(),
        sug.clone().upcast(),
        titles_place.clone().upcast(),
    ];
    // filling: the folder's recordings and what is kept, read off the GTK thread
    let fill = {
        let only_with = only_with.clone();
        let (rows, empty, summary, film, reveal, chip_l, current, pick, s3) =
            (rows.clone(), empty.clone(), summary.clone(), film.clone(), reveal.clone(), chip_l.clone(), current.clone(), pick.clone(), s3.clone());
        let (video, track, share_t, share, open_s, craft_missing) =
            (video.clone(), track.clone(), share_t.clone(), share.clone(), open_s.clone(), craft_missing.clone());
        let craft = craft_btns.iter().map(|(b, bin, note)| (b.clone(), *bin, note.clone())).collect::<Vec<_>>();
        let (exports, export_note, auto_state, show_auto, auto_note, auto_read) =
            (export_btns.clone(), export_note.clone(), auto_state.clone(), show_auto.clone(), auto_note.clone(), auto_read.clone());
        let folder = folder.clone();
        let (selected, next) = (selected.clone(), next.clone());
        move || {
            let dir = folder.borrow().clone();
            let (selected, next) = (selected.clone(), next.clone());
            let (tx, rx) = async_channel::bounded::<(Vec<Recording>, Option<Auto>)>(1);
            let d2 = dir.clone();
            let read_auto = !auto_read.get();
            std::thread::spawn(move || {
                let _ = tx.send_blocking((list(&d2), read_auto.then(|| project_export::load_auto(&project_export::auto_path()))));
            });
            let (rows, empty, summary, film, reveal, craft, chip_l, current, pick, s3) = (
                rows.clone(),
                empty.clone(),
                summary.clone(),
                film.clone(),
                reveal.clone(),
                craft.clone(),
                chip_l.clone(),
                current.clone(),
                pick.clone(),
                s3.clone(),
            );
            let (exports, export_note, auto_state, show_auto, auto_note, auto_read) =
                (exports.clone(), export_note.clone(), auto_state.clone(), show_auto.clone(), auto_note.clone(), auto_read.clone());
            let (video, track, share_t, share, open_s, craft_missing) =
                (video.clone(), track.clone(), share_t.clone(), share.clone(), open_s.clone(), craft_missing.clone());
            let only_with = only_with.clone();
            glib::spawn_future_local(async move {
                let Ok((recs, auto)) = rx.recv().await else { return };
                if let Some(auto) = auto.filter(|_| !auto_read.get()) {
                    auto_read.set(true);
                    show_auto(&auto);
                    *auto_state.borrow_mut() = auto;
                }
                if let Some(said) = project_export::last_auto() {
                    auto_note.set_label(&said);
                    auto_note.set_visible(true);
                }
                while let Some(r) = rows.row_at_index(0) {
                    rows.remove(&r);
                }
                let total: u64 = recs.iter().map(|r| r.bytes).sum();
                // the recordings themselves: a recording's other files (its 9:16, its ISO, the .otio's sound tracks) are not more recordings
                let made = recs.iter().filter(|r| !family(&r.path).1).count();
                let args =
                    [("n", made.to_string()), ("size", human_size(total)), ("dir", cast_core::text::escape_unsafe(&dir.display().to_string()))];
                summary.set_label(&if made == 1 {
                    trf("1 recording · {size} · {dir}", &args)
                } else {
                    trf("{n} recordings · {size} · {dir}", &args)
                });
                chip_l.set_label(&trf("0 s of re-encoding · {size} opened where it is", &[("size", human_size(total))]));
                empty.set_label(if recs.is_empty() { tr("No recording in this folder yet: press Record in the Studio.") } else { "" });
                for r in &recs {
                    let b = hbox(14);
                    b.add_css_class("after-row");
                    let mark = hbox(0);
                    mark.add_css_class("after-mark");
                    mark.set_size_request(3, 24);
                    mark.set_valign(gtk::Align::Center);
                    b.append(&mark);
                    let t = label(&when(r.modified), &["t11", "muted", "mono"]);
                    b.append(&t);
                    let col = vbox(2);
                    col.set_hexpand(true);
                    let n = label(&file_name(&r.path), &["t12", "medium"]);
                    n.set_ellipsize(gtk::pango::EllipsizeMode::Middle);
                    n.set_max_width_chars(1);
                    n.set_hexpand(true);
                    col.append(&n);
                    col.append(&label(row_kind(&r.path, &recs), &["t11", "muted"]));
                    b.append(&col);
                    b.append(&label(&human_size(r.bytes), &["t11", "semibold", "text2"]));
                    rows.append(&gtk::ListBoxRow::builder().child(&b).build());
                }
                let have = !recs.is_empty();
                for w in &only_with {
                    w.set_visible(have);
                }
                let can = actions(have, installed);
                // only what can be pressed is there (no player over nothing, no Program bar of nothing, no button that
                // cannot act); with no recording, the list's line says why
                film.set_visible(can.film);
                reveal.set_visible(can.reveal);
                video.set_visible(have);
                track.set_visible(have);
                share_t.set_visible(have);
                share.set_visible(have);
                s3.set_visible(can.final_file);
                for ((b, bin, note), on) in craft.iter().zip(can.craft) {
                    b.set_visible(on);
                    note.set_label(craft_note(installed(bin), have));
                }
                open_s.set_label(if have {
                    tr("The file goes as it is, with no re-encoding.")
                } else {
                    tr("No recording in this folder yet: press Record in the Studio.")
                });
                let missing: Vec<&str> = CRAFT.iter().filter(|(_, bin, _)| !installed(bin)).map(|(name, _, _)| *name).collect();
                craft_missing.set_label(&if missing.is_empty() {
                    String::new()
                } else {
                    trf("Not installed here: {apps} (on KalangoOS, in the Central de Apps).", &[("apps", missing.join(", "))])
                });
                craft_missing.set_visible(have && !missing.is_empty());
                for (b, _) in &exports {
                    b.set_visible(can.export);
                }
                // with no recording the project files' line is not there (the column's first line says why)
                if !can.export {
                    export_note.set_visible(false);
                }
                // a recording that came since the last listing, the newest (one just made): shown before the one that was
                let new_one = just_made(&current.borrow(), &recs);
                *current.borrow_mut() = recs.clone();
                // the one asked for (opened from another page, a summary asked elsewhere, a recording just renamed), else
                // one just made, else the one shown, else the newest
                let asked = OPEN
                    .with(|o| o.borrow_mut().take())
                    .into_iter()
                    .chain(after_director::wanted())
                    .chain(next.borrow_mut().take())
                    .chain(new_one)
                    .chain(selected.borrow().as_ref().map(|r| r.path.clone()));
                let i = asked.into_iter().find_map(|p| recs.iter().position(|r| r.path == p)).unwrap_or(0);
                pick(recs.get(i));
                if let Some(row) = rows.row_at_index(i as i32) {
                    rows.select_row(Some(&row));
                }
            });
        }
    };
    let fill = Rc::new(fill);
    {
        // (weak: the listing holds the panels that ask for it)
        let fill = Rc::downgrade(&fill);
        *refill.borrow_mut() = Some(Rc::new(move || {
            if let Some(f) = fill.upgrade() {
                f();
            }
        }));
    }
    {
        let fill = fill.clone();
        root.connect_map(move |_| fill());
    }
    {
        // a recording that ends with the page open shows up in it (not over one being watched: its turn comes next time)
        let (fill, root, video) = (fill.clone(), root.downgrade(), video.clone());
        SAVED.with(|s| {
            *s.borrow_mut() = Some(Rc::new(move || {
                if root.upgrade().is_some_and(|r| r.is_mapped()) && !video.media_stream().is_some_and(|m| m.is_playing()) {
                    fill();
                }
            }))
        });
    }
    {
        let fill = fill.clone();
        refresh.connect_clicked(move |_| fill());
    }
    let win: gtk::Window = window.clone().upcast();
    {
        let (selected, win) = (selected.clone(), win.clone());
        reveal.connect_clicked(move |_| {
            if let Some(r) = selected.borrow().as_ref() {
                show_in_folder(&win, &r.path);
            }
        });
    }
    {
        let (selected, win, share_note) = (selected.clone(), win.clone(), share_note.clone());
        s1.connect_clicked(move |_| {
            let Some(r) = selected.borrow().clone() else { return };
            let marks = cast_core::markers::read(&recap::main_of(&r.path));
            let name = r.path.file_stem().map(|n| n.to_string_lossy().to_string()).unwrap_or_default();
            let text = recap::markdown(&name, after_director::summary_of(&r.path).as_deref(), &marks);
            let ask = crate::files::Ask {
                title: tr("Save the chapters").into(),
                pick: crate::files::Pick::Save(format!("{name} · {}.md", tr("chapters"))),
                kind: None,
                folder: r.path.parent().map(Path::to_path_buf),
            };
            let share_note = share_note.clone();
            crate::files::choose(Some(&win), ask, move |path| {
                // written off the GTK thread; what happened is said under the cards
                let (tx, rx) = async_channel::bounded(1);
                let to = path.clone();
                std::thread::spawn(move || {
                    let _ = tx.send_blocking(std::fs::write(&to, &text).map_err(|e| cast_core::text::humane(&e.to_string())));
                });
                glib::spawn_future_local(async move {
                    let Ok(done) = rx.recv().await else { return };
                    share_note.set_label(&saved_text(&path, done));
                    share_note.set_visible(true);
                });
            });
        });
    }
    {
        let (selected, win) = (selected.clone(), win.clone());
        s3.connect_clicked(move |_| {
            if let Some(r) = selected.borrow().as_ref() {
                show_in_folder(&win, &r.path);
            }
        });
    }
    {
        let selected = selected.clone();
        film.connect_clicked(move |_| {
            if let Some(r) = selected.borrow().as_ref() {
                open_in("filmcraft", &r.path);
            }
        });
    }
    for (b, bin, _) in craft_btns {
        let selected = selected.clone();
        b.connect_clicked(move |_| {
            if let Some(r) = selected.borrow().as_ref() {
                open_in(bin, &r.path);
            }
        });
    }
    for (b, kind) in &export_btns {
        let (selected, win, note, all) = (selected.clone(), win.clone(), export_note.clone(), export_btns.clone());
        let kind = *kind;
        b.connect_clicked(move |_| {
            if let Some(r) = selected.borrow().clone() {
                export(&win, &r.path, kind, &note, &all);
            }
        });
    }
    root
}

/// Saves a recording's project file for `kind`'s editor: read off the GTK thread (what cannot be exported is said
/// before anything is asked), then a save dialog in the recording's folder with the file's name beside it, then written
/// off the GTK thread; what happened in `note`. The buttons wait while the recording is read.
fn export(win: &gtk::Window, recording: &Path, kind: Kind, note: &gtk::Label, buttons: &[(gtk::Button, Kind)]) {
    let say = |text: &str| {
        note.set_label(text);
        note.set_visible(true);
    };
    say(tr("Reading the recording…"));
    let buttons: Vec<gtk::Button> = buttons.iter().map(|(b, _)| b.clone()).collect();
    buttons.iter().for_each(|b| b.set_sensitive(false));
    let (tx, rx) = async_channel::bounded::<Result<(String, crate::otio_export::Made), String>>(1);
    let path = recording.to_path_buf();
    std::thread::spawn(move || {
        let _ = tx.send_blocking(kind.export_made(&path));
    });
    let (win, note, recording) = (win.clone(), note.clone(), recording.to_path_buf());
    glib::spawn_future_local(async move {
        let Ok(made) = rx.recv().await else { return };
        buttons.iter().for_each(|b| b.set_sensitive(true));
        // (the files made for it, the OTIO's sound tracks, go unless the project file is written: cancelled, they go
        // with the dialog)
        let (text, files) = match made {
            Ok(made) => made,
            Err(why) => {
                note.set_label(&why);
                return;
            }
        };
        note.set_visible(false);
        let stem = recording.file_stem().map(|n| n.to_string_lossy().to_string()).unwrap_or_default();
        let ask = crate::files::Ask {
            title: trf("Save the project file ({format})", &[("format", kind.label().to_string())]),
            pick: crate::files::Pick::Save(kind.file_name(&stem)),
            kind: None,
            folder: recording.parent().map(Path::to_path_buf),
        };
        crate::files::choose(Some(&win), ask, move |target| {
            let (tx, rx) = async_channel::bounded::<Result<(), String>>(1);
            let t2 = target.clone();
            std::thread::spawn(move || {
                let _ = tx.send_blocking(project_export::save(&t2, &text).map_err(|e| e.to_string()));
            });
            glib::spawn_future_local(async move {
                let Ok(done) = rx.recv().await else { return };
                note.set_label(&match done {
                    Ok(()) => {
                        files.keep();
                        trf("Saved {file}. {how}", &[("file", file_name(&target)), ("how", kind.how_to_open().to_string())])
                    }
                    Err(why) => {
                        drop(files);
                        trf("Could not save: {why}", &[("why", cast_core::text::humane(&why))])
                    }
                });
                note.set_visible(true);
            });
        });
    });
}

/// The page's rules (sizes and colours of the design).
pub const CSS: &str = r#"
.after-page { background: @k_bg; }
.after-head { min-height: 56px; padding: 0 16px; }
button.after-btn { min-height: 32px; padding: 0 12px; border-radius: 4px; background: @k_surface2; border: 1px solid @k_border; box-shadow: none; }
button.after-btn.primary { background: @k_accent; color: @k_accent_fg; border-color: @k_accent; }
button.after-btn:disabled { opacity: 0.55; }
.on-accent { color: @k_accent_fg; }
.caps { letter-spacing: 0.6px; }
.t14 { font-size: 14px; }
.after-left { padding: 17px 16px 16px 16px; }
.after-auto { padding: 10px 12px; border-radius: 6px; background: @k_surface2; border: 1px solid @k_border; }
.after-dot { border-radius: 3px; background: @k_teal; }
.after-mark { border-radius: 2px; background: @k_teal; }
.after-chapter { min-height: 26px; }
.after-player { border-radius: 6px; background: #000000; }
.after-row { min-height: 44px; padding: 0 12px 0 8px; }
.after-track { border-radius: 4px; background: alpha(@k_accent, 0.35); }
button.after-share { padding: 12px; border-radius: 6px; background: @k_surface2; border: 1px solid @k_border; box-shadow: none; }
button.after-share:disabled { opacity: 0.6; }
.after-right { padding: 16px 16px 16px 15px; background: @k_base; border-left: 1px solid @k_border; }
.after-right .after-chip { min-height: 26px; padding: 0 8px; }
.after-recode { min-height: 22px; padding: 0 8px; }
.after-auto-row { padding: 8px 13px 4px 11px; }
button.after-open { padding: 0 9px; border-radius: 6px; background: @k_surface2; border: 1px solid @k_border; box-shadow: none; }
button.after-open:disabled { opacity: 0.55; }
button.after-chip { min-height: 26px; padding: 0 8px; border-radius: 4px; background: @k_control; border: none; box-shadow: none; color: @k_text2; font-size: 11px; font-weight: 500; }
button.after-chip:hover { color: @k_text; }
button.after-chip:disabled { opacity: 0.55; }
button.after-kind { min-height: 22px; padding: 0 6px; }
button.after-kind:checked { background: alpha(@k_accent, 0.3); color: @k_text; }
"#;

#[cfg(test)]
mod tests {
    use super::*;

    /// Each file of the list is said for what it is (a highlight cut from a recording was "recording · MP4").
    #[test]
    fn each_file_of_the_list_says_what_it_is() {
        let d = Path::new("/v");
        let rec = |n: &str| Recording { path: d.join(n), bytes: 1, modified: 0 };
        let all =
            vec![rec("Cast 1.mp4"), rec("Cast 1 · destaque.mp4"), rec("Cast 1 · 9x16.mp4"), rec("Cast 1 · ISO microfone.mp4"), rec("Solta · x.mp4")];
        let kinds: Vec<&str> = all.iter().map(|r| row_kind(&r.path, &all)).collect();
        assert_eq!(
            kinds,
            [tr("recording · MP4"), tr("highlight in 9:16 · MP4"), tr("recording in 9:16 · MP4"), tr("ISO file · MP4"), tr("recording · MP4"),]
        );
        // T49: the sound tracks the automatic .otio copies beside its recording are said for what they are (they were
        // "highlight in 9:16"), whatever the recording's name; an ISO picture is no "sound track"
        let main = d.join("Como montar · um teclado.mp4");
        let sounds: Vec<Recording> = (1..=3)
            .map(|k| Recording {
                path: crate::otio_export::track_file(&main, k - 1, ["mistura", "Som do computador", "microfone"][k - 1]),
                bytes: 1,
                modified: 0,
            })
            .chain([
                rec("Cast 1 · ISO tela Virtual-1.mp4"),
                rec("Cast 1 · track 2 microphone.mp4"),
                Recording { path: main.clone(), bytes: 1, modified: 0 },
            ])
            .collect();
        let kinds: Vec<&str> = sounds.iter().map(|r| row_kind(&r.path, &sounds)).collect();
        let track = tr("sound track of the project (.otio) · MP4");
        assert_eq!(kinds, [track, track, track, tr("ISO file · MP4"), track, tr("recording · MP4")], "{sounds:?}");
        // a highlight whose title only starts like a track is still a highlight
        let titled = vec![rec("Cast 1.mp4"), rec(&format!("Cast 1 · {} da noite.mp4", tr("track")))];
        assert_eq!(row_kind(&titled[1].path, &titled), tr("highlight in 9:16 · MP4"));
    }

    /// A recording just made is the one shown once it ends (the page kept the one shown before); a highlight or a format's
    /// copy made since is not taken for one.
    #[test]
    fn the_recording_just_made_is_shown() {
        let d = Path::new("/v");
        let rec = |n: &str, at: i64| Recording { path: d.join(n), bytes: 1, modified: at };
        let before = vec![rec("Cast 2.mp4", 20), rec("Cast 1.mp4", 10)];
        assert_eq!(just_made(&[], &before), None, "the first listing shows the newest anyway");
        assert_eq!(just_made(&before, &before), None);
        let now = vec![rec("Cast 3 · 9x16.mp4", 30), rec("Cast 3.mp4", 30), rec("Cast 2.mp4", 20), rec("Cast 1.mp4", 10)];
        assert_eq!(just_made(&before, &now), Some(d.join("Cast 3.mp4")));
        let cut = vec![rec("Cast 1 · destaque.mp4", 40), rec("Cast 2.mp4", 20), rec("Cast 1.mp4", 10)];
        assert_eq!(just_made(&before, &cut), None, "a highlight is not a recording just made");
    }

    /// Saving says where it went, or why it did not (O08: in silence).
    #[test]
    fn saving_says_where_or_why_not() {
        let p = Path::new("/v/aula · capítulos.md");
        assert_eq!(saved_text(p, Ok(())), trf("Saved: {path}", &[("path", "/v/aula · capítulos.md".into())]));
        let no = saved_text(p, Err("disco cheio".into()));
        assert!(no.contains("disco cheio") && no.contains("/v/aula · capítulos.md"), "{no}");
    }

    #[test]
    fn only_mp4_files_are_listed_newest_first() {
        let d = cast_core::testing::path("cast-after");
        std::fs::create_dir_all(&d).unwrap();
        for (n, body) in [("a.mp4", "aa"), ("b.MP4", "bbbb"), ("notas.txt", "x")] {
            std::fs::write(d.join(n), body).unwrap();
        }
        std::fs::create_dir_all(d.join("pasta.mp4")).unwrap();
        let l = list(&d);
        let names: Vec<String> = l.iter().map(|r| r.path.file_name().unwrap().to_string_lossy().to_string()).collect();
        assert_eq!(names.len(), 2, "{names:?}");
        assert!(names.contains(&"a.mp4".to_string()) && names.contains(&"b.MP4".to_string()));
        assert!(l.windows(2).all(|w| w[0].modified >= w[1].modified));
        std::fs::remove_dir_all(&d).unwrap();
    }

    /// What can be pressed comes from what there is, every time: an empty folder greys the Craft cards, a recording that
    /// shows up afterwards turns the installed ones on again (they never stay grey once they were).
    #[test]
    fn the_craft_cards_follow_the_folder_and_what_is_installed() {
        let here = |bin: &str| bin != "soundcraft";
        let none = actions(false, here);
        assert_eq!(none, Actions { reveal: false, film: false, craft: [false; 3], final_file: false, export: false }, "nothing to act on: all off");
        let some = actions(true, here);
        assert_eq!(
            some,
            Actions { reveal: true, film: true, craft: [true, true, false], final_file: true, export: true },
            "after an empty folder too"
        );
        assert_eq!(actions(false, here), none, "and back when the folder empties");
        assert_eq!(craft_note(true, false), tr("Installed: no recording to open yet"));
        assert_eq!(craft_note(true, true), tr("Installed: opens the recording"));
        assert_eq!(craft_note(false, true), tr("Not installed"));
    }

    #[test]
    fn a_recordings_other_formats_come_right_after_it() {
        let d = std::env::temp_dir().join(format!("cast-after-formats-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        for n in ["Cast 1 · 1x1.mp4", "Cast 1 · 9x16.mp4", "Cast 1.mp4"] {
            std::fs::write(d.join(n), "x").unwrap();
        }
        // written in the same second: the recording itself first, then its formats
        let t = std::time::SystemTime::now();
        for e in std::fs::read_dir(&d).unwrap().flatten() {
            std::fs::File::options().write(true).open(e.path()).unwrap().set_modified(t).unwrap();
        }
        let names: Vec<String> = list(&d).iter().map(|r| r.path.file_name().unwrap().to_string_lossy().to_string()).collect();
        assert_eq!(names, ["Cast 1.mp4", "Cast 1 · 1x1.mp4", "Cast 1 · 9x16.mp4"]);
        std::fs::remove_dir_all(&d).unwrap();
    }

    #[test]
    fn sizes_read_like_the_design() {
        assert_eq!(human_size(26_200_000_000), "26 GB");
        assert_eq!(human_size(1_234_000_000), "1,2 GB");
        assert_eq!(human_size(830_000_000), "830 MB");
        assert_eq!(human_size(12_000), "12 kB");
    }
}
