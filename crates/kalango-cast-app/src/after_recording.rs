//! "Pós-gravação" (page "34 · Kalango Cast", frame "Pós-gravação"): what was recorded. The engine writes MP4 files to the
//! output folder: they are listed, played, shown in the folder and opened in the Craft apps installed here (FilmCraft,
//! EffectCraft, SoundCraft). Chapters, highlights, ISO tracks and the Director's suggested titles are not in the engine
//! yet and say so where the design draws them.

use std::cell::RefCell;
use std::path::{Path, PathBuf};
use std::rc::Rc;

use cast_core::{tr, trf};
use gtk::prelude::*;
use gtk::{gio, glib};

use crate::ui::widgets::{hbox, icon, label, line_height, spacer, vbox};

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

fn file_name(p: &Path) -> String {
    cast_core::text::escape_unsafe(&p.file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_default())
}

/// The Craft apps of the design's "Abrir em…", with what they get; only the ones installed here can be pressed.
const CRAFT: [(&str, &str, &str); 3] =
    [("FilmCraft", "filmcraft", "video"), ("EffectCraft", "effectcraft", "spark"), ("SoundCraft", "soundcraft", "music")];

fn installed(bin: &str) -> bool {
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
}

fn actions(have: bool, installed: impl Fn(&str) -> bool) -> Actions {
    Actions { reveal: have, film: have && installed("filmcraft"), craft: CRAFT.map(|(_, bin, _)| have && installed(bin)), final_file: have }
}

/// What a Craft app's card says: whether it is here, and whether there is a recording for it.
fn craft_note(installed: bool, have: bool) -> &'static str {
    match (installed, have) {
        (false, _) => tr("Not installed"),
        (true, true) => tr("Installed: opens the recording"),
        (true, false) => tr("Installed: no recording to open yet"),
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
    let launcher = gtk::FileLauncher::new(Some(&gio::File::for_path(file)));
    launcher.open_containing_folder(Some(window), gio::Cancellable::NONE, |_| {});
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
    let rows = gtk::ListBox::builder().selection_mode(gtk::SelectionMode::Single).css_classes(["sources"]).build();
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
        tr("The markers as chapters, in Markdown with the times: for the class or the meeting's notes."),
        "doc",
        true,
    );
    let s2 = share_card(tr("Highlights in 9:16"), tr("Not in the engine yet: the AI Director finds them."), "phone", false);
    let s3 = share_card(tr("Final file"), tr("The MP4 as recorded, with no re-encoding: show it in its folder."), "folder", true);
    // on only with a recording to show (set when the page is filled)
    s3.set_sensitive(false);
    s3.set_tooltip_text(Some(tr("No recording in this folder yet: press Record in the Studio.")));
    share.append(&s1);
    share.append(&s2);
    share.append(&s3);
    tlb.append(&share);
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
        let b = gtk::Button::builder().child(&r).css_classes(["after-open"]).sensitive(false).build();
        b.set_size_request(388, 52);
        b.set_margin_top(if i == 0 { 13 } else { 6 });
        right.append(&b);
        craft_btns.push((b, bin, note));
    }
    let others = label(tr("Other editors (project file)"), &["t11", "medium", "muted"]);
    line_height(&others, 13);
    others.set_margin_top(10);
    right.append(&others);
    let chips = hbox(6);
    chips.set_margin_top(7);
    for n in ["DaVinci Resolve", "Premiere Pro", "Final Cut Pro", ".otio"] {
        let c = label(n, &["first-chip", "after-chip"]);
        c.set_tooltip_text(Some(tr("Project files are not in the engine yet.")));
        chips.append(&c);
    }
    right.append(&chips);
    // "Automático ao terminar": the Director sends the highlights when the recording ends (not in the engine yet)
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
    ac.append(&later_note(tr("The AI Director sends the highlights to FilmCraft when the recording ends: not in the engine yet.")));
    auto.append(&ac);
    let auto_sw = gtk::Switch::builder().valign(gtk::Align::Start).sensitive(false).css_classes(["toggle30"]).build();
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
    right.append(&later_note(tr("The AI Director (titles and thumbnails, which you approve before use) is not in the engine yet.")));
    body.append(&right);
    root.append(&body);
    // narrow windows: the right column goes under, then the player over the list, then the sharing cards stack
    crate::ui::widgets::reflow(&body, 1400, vec![(right.clone().upcast(), 420)]);
    crate::ui::widgets::reflow(&top, 1100, vec![]);
    crate::ui::widgets::reflow(&share, 1100, vec![]);

    // the chosen recording: title, player, chapters (its markers file)
    let current: Rc<RefCell<Vec<Recording>>> = Rc::new(RefCell::new(Vec::new()));
    let pick: Pick = {
        let (title, video, selected, chapters, chapters_note, s1) =
            (title.clone(), video.clone(), selected.clone(), chapters.clone(), chapters_note.clone(), s1.clone());
        Rc::new(move |r: Option<&Recording>| {
            while let Some(c) = chapters.first_child() {
                chapters.remove(&c);
            }
            let Some(r) = r else {
                title.set_label(tr("After recording"));
                video.set_file(None::<&gio::File>);
                *selected.borrow_mut() = None;
                chapters_note.set_label("");
                s1.set_sensitive(false);
                return;
            };
            title.set_label(&trf("After recording · {name}", &[("name", file_name(&r.path))]));
            video.set_filename(Some(&r.path));
            *selected.borrow_mut() = Some(r.clone());
            let marks = cast_core::markers::read(&r.path);
            for m in &marks {
                let row = hbox(12);
                row.add_css_class("after-chapter");
                row.append(&label(&cast_core::markers::clock(m.at_s), &["t11", "mono", "muted"]));
                row.append(&label(&m.label, &["t12", "medium"]));
                chapters.append(&row);
            }
            chapters_note.set_label(if marks.is_empty() {
                tr("No markers in this recording: while recording, M or the flag marks a moment. Highlights and ISO tracks come later.")
            } else {
                ""
            });
            s1.set_sensitive(!marks.is_empty());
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
    // filling: the folder's recordings, read off the GTK thread
    let fill = {
        let (rows, empty, summary, film, reveal, chip_l, current, pick, s3) =
            (rows.clone(), empty.clone(), summary.clone(), film.clone(), reveal.clone(), chip_l.clone(), current.clone(), pick.clone(), s3.clone());
        let craft = craft_btns.iter().map(|(b, bin, note)| (b.clone(), *bin, note.clone())).collect::<Vec<_>>();
        let folder = folder.clone();
        move || {
            let dir = folder.borrow().clone();
            let (tx, rx) = async_channel::bounded::<Vec<Recording>>(1);
            let d2 = dir.clone();
            std::thread::spawn(move || {
                let _ = tx.send_blocking(list(&d2));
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
            glib::spawn_future_local(async move {
                let Ok(recs) = rx.recv().await else { return };
                while let Some(r) = rows.row_at_index(0) {
                    rows.remove(&r);
                }
                let total: u64 = recs.iter().map(|r| r.bytes).sum();
                summary.set_label(&trf(
                    "{n} recordings · {size} · {dir}",
                    &[
                        ("n", recs.len().to_string()),
                        ("size", human_size(total)),
                        ("dir", cast_core::text::escape_unsafe(&dir.display().to_string())),
                    ],
                ));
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
                    col.append(&label(tr("recording · MP4"), &["t11", "muted"]));
                    b.append(&col);
                    b.append(&label(&human_size(r.bytes), &["t11", "semibold", "text2"]));
                    rows.append(&gtk::ListBoxRow::builder().child(&b).build());
                }
                let have = !recs.is_empty();
                let can = actions(have, installed);
                film.set_sensitive(can.film);
                reveal.set_sensitive(can.reveal);
                s3.set_sensitive(can.final_file);
                s3.set_tooltip_text(if can.final_file { None } else { Some(tr("No recording in this folder yet: press Record in the Studio.")) });
                for ((b, bin, note), on) in craft.iter().zip(can.craft) {
                    b.set_sensitive(on);
                    note.set_label(craft_note(installed(bin), have));
                }
                *current.borrow_mut() = recs.clone();
                pick(recs.first());
                if let Some(row) = rows.row_at_index(0) {
                    rows.select_row(Some(&row));
                }
            });
        }
    };
    let fill = Rc::new(fill);
    {
        let fill = fill.clone();
        root.connect_map(move |_| fill());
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
        let (selected, win) = (selected.clone(), win.clone());
        s1.connect_clicked(move |_| {
            let Some(r) = selected.borrow().clone() else { return };
            let marks = cast_core::markers::read(&r.path);
            let name = r.path.file_stem().map(|n| n.to_string_lossy().to_string()).unwrap_or_default();
            let text = cast_core::markers::chapters_markdown(&name, &marks);
            let dialog =
                gtk::FileDialog::builder().title(tr("Save the chapters")).initial_name(format!("{name} · {}.md", tr("chapters"))).modal(true).build();
            if let Some(dir) = r.path.parent() {
                dialog.set_initial_folder(Some(&gio::File::for_path(dir)));
            }
            dialog.save(Some(&win), gio::Cancellable::NONE, move |res| {
                if let Some(path) = res.ok().and_then(|f| f.path()) {
                    let _ = std::fs::write(path, &text);
                }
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
    root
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
"#;

#[cfg(test)]
mod tests {
    use super::*;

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
        assert_eq!(none, Actions { reveal: false, film: false, craft: [false; 3], final_file: false }, "nothing to act on: all off");
        let some = actions(true, here);
        assert_eq!(some, Actions { reveal: true, film: true, craft: [true, true, false], final_file: true }, "after an empty folder too");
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
