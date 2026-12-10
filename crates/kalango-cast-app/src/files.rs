//! Kalango Cast's own file chooser: a file to open, a name to save as, or a folder. The folders and the files of the kind
//! asked for, read on another thread (a folder of a disk that does not answer never freezes the window).

use std::cell::{Cell, RefCell};
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::time::SystemTime;

use cast_core::tr;
use gtk::prelude::*;
use gtk::{gio, glib};

use crate::dialogs;
use crate::ui::widgets::{hbox, icon, label, spacer, vbox};

/// What is chosen.
#[derive(Clone, Debug, PartialEq)]
pub enum Pick {
    Open,
    /// The name it starts with.
    Save(String),
    Folder,
}

/// A kind of files: its name (for people), the extensions of its files and the icon they show.
#[derive(Clone, Copy, Debug)]
pub struct Kind {
    pub name: &'static str,
    pub extensions: &'static [&'static str],
    pub icon: &'static str,
}

pub fn pictures() -> Kind {
    Kind { name: tr("Pictures"), extensions: &["png", "jpg", "jpeg", "webp", "gif", "bmp", "tif", "tiff", "svg"], icon: "image" }
}

pub fn video_and_sound() -> Kind {
    const ALL: &[&str] = &[
        "mp4", "m4v", "mkv", "webm", "mov", "avi", "mpg", "mpeg", "ts", "mts", "ogv", "flv", "wmv", "3gp", "mp3", "ogg", "oga", "opus", "flac",
        "wav", "m4a", "aac", "wma", "aiff",
    ];
    Kind { name: tr("Video and sound"), extensions: ALL, icon: "video" }
}

pub fn configurations() -> Kind {
    Kind { name: tr("Configurations"), extensions: &["toml"], icon: "doc" }
}

/// What to ask for.
pub struct Ask {
    pub title: String,
    pub pick: Pick,
    /// The files shown (none: every file).
    pub kind: Option<Kind>,
    /// Where it starts (none: where the last file was chosen, else the person's videos).
    pub folder: Option<PathBuf>,
}

/// A row of the list.
#[derive(Clone, Debug, PartialEq)]
struct Entry {
    path: PathBuf,
    name: String,
    folder: bool,
    size: u64,
    modified: Option<SystemTime>,
}

/// What was found at a place asked for.
#[derive(Debug, PartialEq)]
enum Found {
    Folder(PathBuf, Vec<Entry>),
    File(PathBuf),
}

fn of_kind(path: &Path, kind: Option<&[&str]>) -> bool {
    let ext = path.extension().and_then(|e| e.to_str()).unwrap_or_default().to_lowercase();
    kind.is_none_or(|k| k.contains(&ext.as_str()))
}

/// Reads what is at `path`: a folder's folders and its files of the `kind` (no files with `folders`), by name, folders
/// first, hidden ones left out; or the file it is. Waits for the disk: never called on GTK's thread.
fn look(path: &Path, kind: Option<&[&str]>, folders: bool) -> Result<Found, String> {
    let why = |e: std::io::Error| cast_core::text::humane(&e.to_string());
    // ("..", typed: where it leads, or the folder above it would be another)
    let up = path.components().any(|c| c == std::path::Component::ParentDir);
    let path = &if up { std::fs::canonicalize(path).map_err(why)? } else { path.to_path_buf() };
    if !std::fs::metadata(path).map_err(why)?.is_dir() {
        return Ok(Found::File(path.to_path_buf()));
    }
    let mut all: Vec<Entry> = std::fs::read_dir(path)
        .map_err(why)?
        .flatten()
        .filter(|e| !e.file_name().as_encoded_bytes().starts_with(b"."))
        .filter_map(|e| {
            let path = e.path();
            let m = std::fs::metadata(&path).ok()?;
            let folder = m.is_dir();
            (folder || (!folders && m.is_file() && of_kind(&path, kind))).then(|| Entry {
                name: e.file_name().to_string_lossy().into_owned(),
                path,
                folder,
                size: m.len(),
                modified: m.modified().ok(),
            })
        })
        .collect();
    all.sort_by_cached_key(|e| (!e.folder, e.name.to_lowercase()));
    Ok(Found::Folder(path.to_path_buf(), all))
}

/// The place typed: from the folder on the screen, `~` the person's own.
fn typed(text: &str, folder: &Path, home: &Path) -> PathBuf {
    match text.trim().strip_prefix('~') {
        Some(rest) if rest.is_empty() || rest.starts_with('/') => home.join(rest.trim_start_matches('/')),
        _ => folder.join(text.trim()),
    }
}

/// Whether a name can be a file's here.
fn good_name(name: &str) -> bool {
    !name.is_empty() && !name.contains('/') && !name.contains('\0') && name != "." && name != ".."
}

/// The disks plugged in, from the system's own list (`/proc`: asked of no disk).
fn disks(mounts: &str) -> Vec<PathBuf> {
    // (a space of the path is written \040)
    let place = |l: &str| l.split_whitespace().nth(1).map(|p| PathBuf::from(p.replace("\\040", " ")));
    mounts.lines().filter_map(place).filter(|p| ["/media/", "/run/media/", "/mnt/"].iter().any(|r| p.starts_with(r))).collect()
}

fn size_text(bytes: u64) -> String {
    glib::format_size(bytes).to_string()
}

fn date_text(t: SystemTime) -> Option<String> {
    let s = t.duration_since(SystemTime::UNIX_EPOCH).ok()?.as_secs();
    let d = glib::DateTime::from_unix_local(i64::try_from(s).ok()?).ok()?;
    d.format("%d/%m/%Y %H:%M").ok().map(|s| s.to_string())
}

thread_local! {
    /// Where the last file was chosen (read from its file once, then kept here).
    static LAST: RefCell<Option<PathBuf>> = const { RefCell::new(None) };
}

/// The file the last folder is kept in (W12: it was kept only while the app ran).
fn last_path() -> PathBuf {
    glib::user_config_dir().join("kalango").join("cast").join("ultima-pasta")
}

/// The folder where the last file was chosen, this run's or (the first time) the one kept on disk; one gone since is
/// none.
fn last_folder() -> Option<PathBuf> {
    if let Some(p) = LAST.with(|l| l.borrow().clone()) {
        return Some(p);
    }
    let kept = crate::kept::read(&last_path(), 4096).and_then(|b| String::from_utf8(b).ok())?;
    let p = PathBuf::from(kept.trim_end_matches('\n'));
    (p.is_absolute() && p.is_dir()).then(|| {
        LAST.with(|l| *l.borrow_mut() = Some(p.clone()));
        p
    })
}

/// Keeps `dir` as the last folder, here and on disk (off the GTK thread; one that cannot be written is only this run's).
fn keep_last_folder(dir: Option<PathBuf>) {
    LAST.with(|l| *l.borrow_mut() = dir.clone());
    let Some(dir) = dir else { return };
    let _ = std::thread::Builder::new().name("cast-last-folder".into()).spawn(move || {
        let path = last_path();
        if let Some(parent) = path.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        let _ = crate::kept::write(&path, dir.as_os_str().as_encoded_bytes());
    });
}

/// The end of a name to save that names its kind ("kalango-cast.kalcast.toml": ".kalcast.toml"): the words after its
/// last dots that start with a letter and are short (an extension, not a part of the name like "23.21").
fn kept_suffix(name: &str) -> String {
    let parts: Vec<&str> = name.split('.').collect();
    let mut from = parts.len();
    while from > 1 {
        let p = parts[from - 1];
        let ext = !p.is_empty() && p.len() <= 8 && p.chars().all(|c| c.is_ascii_alphanumeric()) && p.starts_with(|c: char| c.is_ascii_alphabetic());
        if !ext {
            break;
        }
        from -= 1;
    }
    if from == parts.len() || parts[..from].concat().is_empty() {
        return String::new();
    }
    parts[from..].iter().map(|p| format!(".{p}")).collect()
}

/// The name saved as: what was typed, with the end that names its kind when it was left out (W07: "exp-teste" over the
/// selected "kalango-cast.kalcast" became "exp-teste.toml", a file the import does not take as one of its own); only
/// its last part typed (".toml"), the whole end in its place.
fn with_suffix(typed: &str, suffix: &str) -> String {
    let low = typed.to_lowercase();
    if suffix.is_empty() || low.ends_with(&suffix.to_lowercase()) {
        return typed.to_string();
    }
    let base = suffix
        .match_indices('.')
        .map(|(i, _)| &suffix[i..])
        .find(|tail| low.ends_with(&tail.to_lowercase()))
        .map_or(typed, |tail| &typed[..typed.len() - tail.len()]);
    format!("{base}{suffix}")
}

struct Chooser {
    window: glib::WeakRef<gtk::Window>,
    pick: Pick,
    kind: Option<Kind>,
    every: Cell<bool>,
    folder: RefCell<PathBuf>,
    /// Which look at a folder is the last one asked for (an answer to an older one is dropped).
    asked: Cell<u64>,
    store: gio::ListStore,
    chosen: gtk::SingleSelection,
    place: gtk::Entry,
    name: gtk::Entry,
    note: gtk::Label,
    act: gtk::Button,
    /// The file there already, which "Replace" was offered for.
    replacing: RefCell<Option<PathBuf>>,
    /// Whether what was chosen can be used (why not: said here, and the dialog stays).
    check: Option<Check>,
    done: RefCell<Option<Done>>,
    /// The end of the name that names its kind, kept whatever is typed before it (saving).
    suffix: String,
}

/// What is done with the path chosen.
type Done = Box<dyn FnOnce(PathBuf)>;
/// Whether a path chosen can be used, and why not.
type Check = Box<dyn Fn(&Path) -> Result<(), String>>;

impl Chooser {
    fn entry(&self) -> Option<Entry> {
        let o = self.chosen.selected_item().and_downcast::<glib::BoxedAnyObject>()?;
        let e = o.borrow::<Entry>().clone();
        Some(e)
    }

    /// Goes to `path` (a folder is shown; a file, chosen), read on another thread; `done` with nothing more to do.
    fn go(self: &Rc<Self>, path: PathBuf) {
        let n = self.asked.get() + 1;
        self.asked.set(n);
        let kind = self.kind.filter(|_| !self.every.get()).map(|k| k.extensions);
        let folders = self.pick == Pick::Folder;
        let (tx, rx) = async_channel::bounded(1);
        let p = path.clone();
        std::thread::spawn(move || {
            let _ = tx.send_blocking(look(&p, kind, folders));
        });
        let me = Rc::downgrade(self);
        glib::spawn_future_local(async move {
            let Ok(found) = rx.recv().await else { return };
            let Some(me) = me.upgrade().filter(|m| m.asked.get() == n) else { return };
            match found {
                Ok(Found::Folder(dir, all)) => me.show(dir, all),
                Ok(Found::File(f)) if me.pick == Pick::Open => me.finish(f),
                Ok(Found::File(_)) => me.note.set_label(tr("That is a file, not a folder.")),
                Err(why) => me.note.set_label(&why),
            }
        });
    }

    fn show(&self, dir: PathBuf, all: Vec<Entry>) {
        self.place.set_text(&dir.to_string_lossy());
        self.note.set_label(match (all.is_empty(), &self.pick) {
            (false, _) => "",
            (true, Pick::Folder) => tr("No folders in here."),
            (true, _) => tr("Nothing of this kind in here."),
        });
        *self.folder.borrow_mut() = dir;
        let items: Vec<glib::BoxedAnyObject> = all.into_iter().map(glib::BoxedAnyObject::new).collect();
        self.store.splice(0, self.store.n_items(), &items);
        self.chosen.set_selected(gtk::INVALID_LIST_POSITION);
        self.refresh();
    }

    /// What the button does now, and whether it can.
    fn refresh(&self) {
        let e = self.entry();
        let (text, on) = match &self.pick {
            Pick::Open if e.as_ref().is_some_and(|e| e.folder) => (tr("Open the folder"), true),
            Pick::Open => (tr("Choose"), e.is_some()),
            Pick::Folder => (tr("Choose this folder"), true),
            Pick::Save(_) => {
                let target = self.folder.borrow().join(self.save_name());
                let replace = self.replacing.borrow().as_ref() == Some(&target);
                (if replace { tr("Replace") } else { tr("Save") }, good_name(self.name.text().trim()))
            }
        };
        self.act.set_label(text);
        self.act.set_sensitive(on);
    }

    /// The button, Enter, or a second click on a row (`row`).
    fn act(self: &Rc<Self>, row: bool) {
        let e = self.entry();
        match (&self.pick, e) {
            (_, Some(e)) if e.folder && (row || self.pick == Pick::Open) => self.go(e.path),
            (Pick::Open, Some(e)) => self.finish(e.path),
            (Pick::Open, None) => {}
            (Pick::Folder, Some(e)) if e.folder => self.finish(e.path),
            (Pick::Folder, _) => {
                let dir = self.folder.borrow().clone();
                self.finish(dir);
            }
            (Pick::Save(_), _) => self.save(),
        }
    }

    /// Saves as the name written; over a file that is there, only once the person said so.
    fn save(self: &Rc<Self>) {
        if !good_name(self.name.text().trim()) {
            return;
        }
        let name = self.save_name();
        let target = self.folder.borrow().join(&name);
        if self.replacing.borrow().as_ref() == Some(&target) {
            return self.finish(target);
        }
        let (tx, rx) = async_channel::bounded(1);
        let t = target.clone();
        std::thread::spawn(move || {
            let _ = tx.send_blocking(std::fs::symlink_metadata(&t).map(|m| m.is_dir()).ok());
        });
        self.act.set_sensitive(false);
        let me = Rc::downgrade(self);
        glib::spawn_future_local(async move {
            let Ok(there) = rx.recv().await else { return };
            let Some(me) = me.upgrade() else { return };
            match there {
                None => return me.finish(target),
                Some(true) => me.note.set_label(tr("There is a folder with this name.")),
                Some(false) => {
                    me.note.set_label(tr("There is a file with this name already. Press Replace to write over it."));
                    *me.replacing.borrow_mut() = Some(target);
                }
            }
            me.refresh();
        });
    }

    fn new_folder(self: &Rc<Self>, name: &str) {
        if !good_name(name) {
            return;
        }
        let dir = self.folder.borrow().join(name);
        let (tx, rx) = async_channel::bounded(1);
        let d = dir.clone();
        std::thread::spawn(move || {
            let _ = tx.send_blocking(std::fs::create_dir(&d).map_err(|e| cast_core::text::humane(&e.to_string())));
        });
        let me = Rc::downgrade(self);
        glib::spawn_future_local(async move {
            match (rx.recv().await, me.upgrade()) {
                (Ok(Ok(())), Some(me)) => me.go(dir),
                (Ok(Err(why)), Some(me)) => me.note.set_label(&why),
                _ => {}
            }
        });
    }

    /// The name typed, as it is saved (its kind's end kept).
    fn save_name(&self) -> String {
        with_suffix(self.name.text().trim(), &self.suffix)
    }

    fn finish(&self, path: PathBuf) {
        if let Some(Err(why)) = self.check.as_ref().map(|c| c(&path)) {
            self.note.set_label(&why);
            return;
        }
        let Some(done) = self.done.borrow_mut().take() else { return };
        keep_last_folder(if self.pick == Pick::Folder { Some(path.clone()) } else { path.parent().map(Path::to_path_buf) });
        if let Some(w) = self.window.upgrade() {
            dialogs::close(&w);
        }
        done(path);
    }
}

/// A row: its icon, name, date and size.
fn rows(file_icon: &'static str) -> gtk::SignalListItemFactory {
    let f = gtk::SignalListItemFactory::new();
    f.connect_setup(move |_, item| {
        let Some(item) = item.downcast_ref::<gtk::ListItem>() else { return };
        let r = hbox(10);
        r.add_css_class("files-row");
        r.append(&icon("folder", 16, &["accent-fg"]));
        r.append(&icon(file_icon, 16, &["muted-fg"]));
        let name = label("", &["t12", "medium"]);
        name.set_ellipsize(gtk::pango::EllipsizeMode::Middle);
        name.set_hexpand(true);
        name.set_max_width_chars(1);
        r.append(&name);
        r.append(&label("", &["t11", "muted"]));
        let size = label("", &["t11", "muted"]);
        size.set_width_chars(9);
        size.set_xalign(1.0);
        r.append(&size);
        item.set_child(Some(&r));
    });
    f.connect_bind(|_, item| {
        let Some(item) = item.downcast_ref::<gtk::ListItem>() else { return };
        let (Some(o), Some(r)) = (item.item().and_downcast::<glib::BoxedAnyObject>(), item.child()) else { return };
        let e = o.borrow::<Entry>();
        let cells: Vec<gtk::Widget> = std::iter::successors(r.first_child(), |w| w.next_sibling()).collect();
        let [folder, file, name, date, size] = cells.as_slice() else { return };
        folder.set_visible(e.folder);
        file.set_visible(!e.folder);
        let text = |w: &gtk::Widget, t: &str| {
            if let Some(l) = w.downcast_ref::<gtk::Label>() {
                l.set_label(t);
            }
        };
        // (as it is: a name is never markup, and what could hide in it is shown)
        text(name, &cast_core::text::escape_unsafe(&e.name));
        text(date, &e.modified.and_then(date_text).unwrap_or_default());
        text(size, &if e.folder { String::new() } else { size_text(e.size) });
    });
    f
}

/// Asks the person over `parent`; `done` gets what they chose (it is not called when they chose nothing).
pub fn choose(parent: Option<&gtk::Window>, ask: Ask, done: impl FnOnce(PathBuf) + 'static) {
    choose_with(parent, ask, None, done);
}

/// As [`choose`], only what `check` accepts: anything else is refused in the dialog, with why (it stays open).
pub fn choose_checked(
    parent: Option<&gtk::Window>,
    ask: Ask,
    check: impl Fn(&Path) -> Result<(), String> + 'static,
    done: impl FnOnce(PathBuf) + 'static,
) {
    choose_with(parent, ask, Some(Box::new(check)), done);
}

fn choose_with(parent: Option<&gtk::Window>, ask: Ask, check: Option<Check>, done: impl FnOnce(PathBuf) + 'static) {
    let w = dialogs::window(parent, &ask.title, 820, 560);
    let root = vbox(0);
    root.append(&dialogs::header(&ask.title, Some(&dialogs::close_button(&w))));
    root.append(&dialogs::line());

    // where: up, the place (it can be typed), a new folder
    let bar = hbox(8);
    bar.add_css_class("files-bar");
    let up = gtk::Button::builder().css_classes(["toolbtn"]).tooltip_text(tr("The folder above")).valign(gtk::Align::Center).build();
    up.set_child(Some(&icon("chevdown", 24, &["text2", "files-up"])));
    bar.append(&up);
    let place = gtk::Entry::builder().css_classes(["files-field"]).hexpand(true).build();
    place.set_widget_name("files-place");
    place.set_tooltip_text(Some(tr("The folder on the screen: another can be typed")));
    bar.append(&place);
    let fresh = gtk::MenuButton::builder().css_classes(["files-new"]).tooltip_text(tr("New folder")).valign(gtk::Align::Center).build();
    {
        let r = hbox(6);
        r.append(&icon("plus", 14, &["text2"]));
        r.append(&label(tr("New folder"), &["t12"]));
        fresh.set_child(Some(&r));
    }
    fresh.set_visible(ask.pick != Pick::Open);
    bar.append(&fresh);
    root.append(&bar);

    // the person's own places and the disks, and what is in the folder
    let body = hbox(0);
    body.set_vexpand(true);
    let places = vbox(2);
    places.add_css_class("files-places");
    places.set_size_request(190, -1);
    let list = vbox(0);
    list.set_hexpand(true);
    let store = gio::ListStore::new::<glib::BoxedAnyObject>();
    let chosen = gtk::SingleSelection::builder().model(&store).autoselect(false).can_unselect(true).build();
    let file_icon = ask.kind.map_or("doc", |k| k.icon);
    let view = gtk::ListView::builder().model(&chosen).factory(&rows(file_icon)).css_classes(["files-list"]).build();
    let scroll = gtk::ScrolledWindow::builder().hscrollbar_policy(gtk::PolicyType::Never).vexpand(true).child(&view).build();
    list.append(&scroll);
    let note = label("", &["t11", "gold-fg", "files-note"]);
    note.set_widget_name("files-note");
    note.set_wrap(true);
    list.append(&note);
    body.append(&places);
    let side = hbox(0);
    side.add_css_class("files-side");
    body.append(&side);
    body.append(&list);
    root.append(&body);
    root.append(&dialogs::line());

    let foot = hbox(8);
    foot.add_css_class("approve-foot");
    let name = gtk::Entry::builder().css_classes(["files-field"]).hexpand(true).build();
    name.set_widget_name("files-name");
    if let Pick::Save(n) = &ask.pick {
        name.set_text(n);
        foot.append(&label(tr("Name"), &["t12", "muted"]));
        foot.append(&name);
    } else {
        let every = gtk::CheckButton::builder().label(tr("Show every file")).css_classes(["add-check"]).build();
        if let Some(k) = ask.kind.filter(|_| ask.pick == Pick::Open) {
            foot.append(&label(k.name, &["t12", "muted"]));
            foot.append(&every);
        }
        foot.append(&spacer());
        every.set_widget_name("files-every");
    }
    let cancel = gtk::Button::builder().label(tr("Cancel")).css_classes(["add-cancel"]).build();
    let act = gtk::Button::builder().css_classes(["first-primary"]).build();
    act.set_widget_name("files-act");
    foot.append(&cancel);
    foot.append(&act);
    root.append(&foot);

    let start = ask.folder.or_else(last_folder).or_else(|| glib::user_special_dir(glib::UserDirectory::Videos)).unwrap_or_else(glib::home_dir);
    let suffix = match &ask.pick {
        Pick::Save(n) => kept_suffix(n),
        _ => String::new(),
    };
    let c = Rc::new(Chooser {
        window: w.downgrade(),
        suffix,
        pick: ask.pick,
        kind: ask.kind,
        every: Cell::new(false),
        folder: RefCell::new(start.clone()),
        asked: Cell::new(0),
        store,
        chosen: chosen.clone(),
        place: place.clone(),
        name: name.clone(),
        note,
        act: act.clone(),
        replacing: RefCell::default(),
        check,
        done: RefCell::new(Some(Box::new(done))),
    });
    use glib::UserDirectory as Dir;
    let special = [
        (Dir::Videos, tr("Videos"), "video"),
        (Dir::Pictures, tr("Pictures"), "image"),
        (Dir::Music, tr("Music"), "music"),
        (Dir::Documents, tr("Documents"), "doc"),
        (Dir::Downloads, tr("Downloads"), "download"),
        (Dir::Desktop, tr("Desktop folder"), "display"),
    ];
    let mut all: Vec<(PathBuf, String, &'static str)> = vec![(glib::home_dir(), tr("Personal folder").to_string(), "user")];
    all.extend(special.into_iter().filter_map(|(d, n, i)| Some((glib::user_special_dir(d)?, n.to_string(), i))));
    all.extend(disks(&std::fs::read_to_string("/proc/self/mounts").unwrap_or_default()).into_iter().map(|p| {
        let n = p.file_name().map_or_else(|| p.to_string_lossy(), |n| n.to_string_lossy()).into_owned();
        (p, cast_core::text::escape_unsafe(&n), "disk")
    }));
    for (i, (path, text, ic)) in all.iter().enumerate() {
        // (a person without a Music folder has the personal one in its place: once)
        if all[..i].iter().any(|(p, _, _)| p == path) {
            continue;
        }
        let r = hbox(8);
        r.append(&icon(ic, 14, &["text2"]));
        let l = label(text, &["t12"]);
        l.set_ellipsize(gtk::pango::EllipsizeMode::End);
        r.append(&l);
        let b = gtk::Button::builder().child(&r).css_classes(["files-place"]).build();
        let (c, path) = (Rc::downgrade(&c), path.clone());
        b.connect_clicked(move |_| {
            if let Some(c) = c.upgrade() {
                c.go(path.clone());
            }
        });
        places.append(&b);
    }
    // the window keeps it: gone with it
    let on = |f: fn(&Rc<Chooser>)| {
        let c = Rc::downgrade(&c);
        move || {
            if let Some(c) = c.upgrade() {
                f(&c);
            }
        }
    };
    {
        let f = on(|c| {
            let above = c.folder.borrow().parent().map(Path::to_path_buf);
            if let Some(p) = above {
                c.go(p);
            }
        });
        up.connect_clicked(move |_| f());
    }
    {
        let f = on(|c| {
            let p = typed(&c.place.text(), &c.folder.borrow(), &glib::home_dir());
            c.go(p);
        });
        place.connect_activate(move |_| f());
    }
    {
        let e = gtk::Entry::builder().css_classes(["files-field"]).placeholder_text(tr("Name of the folder")).width_chars(22).build();
        let pop = gtk::Popover::builder().child(&e).build();
        fresh.set_popover(Some(&pop));
        let c = Rc::downgrade(&c);
        e.connect_activate(move |e| {
            pop.popdown();
            if let Some(c) = c.upgrade() {
                c.new_folder(e.text().trim());
            }
            e.set_text("");
        });
    }
    {
        let f = on(|c| {
            if let (Pick::Save(_), Some(e)) = (&c.pick, c.entry()) {
                if !e.folder {
                    c.name.set_text(&e.name);
                }
            }
            c.refresh();
        });
        chosen.connect_selected_notify(move |_| f());
    }
    {
        let f = on(|c| c.act(true));
        view.connect_activate(move |_, _| f());
    }
    {
        let f = on(|c| {
            c.note.set_label("");
            *c.replacing.borrow_mut() = None;
            c.refresh();
        });
        name.connect_changed(move |_| f());
    }
    {
        let f = on(|c| c.act(false));
        let g = on(|c| c.act(false));
        act.connect_clicked(move |_| f());
        name.connect_activate(move |_| g());
    }
    if let Some(every) = find_check(&foot) {
        let c = Rc::downgrade(&c);
        every.connect_toggled(move |b| {
            if let Some(c) = c.upgrade() {
                c.every.set(b.is_active());
                let dir = c.folder.borrow().clone();
                c.go(dir);
            }
        });
    }
    {
        let w = w.downgrade();
        cancel.connect_clicked(move |_| {
            if let Some(w) = w.upgrade() {
                w.close();
            }
        });
    }
    c.refresh();
    c.go(start);
    let keep = RefCell::new(Some(c));
    w.connect_close_request(move |w| {
        // (nothing chosen: nothing is done)
        if keep.borrow_mut().take().is_some_and(|c| c.done.borrow_mut().take().is_some()) {
            dialogs::close(w);
        }
        glib::Propagation::Stop
    });
    dialogs::show(&w, &root);
    if name.parent().is_some() {
        name.grab_focus();
        // (the name without the end that names its kind is what a person changes)
        let t = name.text();
        let stem = t.chars().count() - kept_suffix(t.as_str()).chars().count();
        name.select_region(0, stem as i32);
    } else {
        view.grab_focus();
    }
}

fn find_check(foot: &gtk::Box) -> Option<gtk::CheckButton> {
    std::iter::successors(foot.first_child(), |w| w.next_sibling()).find_map(|w| w.downcast::<gtk::CheckButton>().ok())
}

/// The chooser's rules.
pub const CSS: &str = r#"
.files-bar { padding: 12px 16px; background: @k_surface; }
.files-up { transform: rotate(180deg); }
entry.files-field { min-height: 32px; padding: 0 10px; border-radius: 4px; background: @k_field; border: 1px solid @k_border; box-shadow: none; font-size: 12px; color: @k_text; }
entry.files-field:focus-within { border-color: @k_accent; outline: none; }
entry.files-field selection { background: alpha(@k_accent, 0.45); color: @k_text; }
.files-new > button { min-height: 32px; padding: 0 12px; border-radius: 4px; background: @k_surface2; border: 1px solid @k_border; box-shadow: none; }
.files-new > button:focus-visible, button.files-place:focus-visible { outline: 2px solid @k_accent_text; outline-offset: 1px; }
.files-places { padding: 10px 8px; }
.files-side { min-width: 1px; background: @k_border; }
button.files-place { min-height: 30px; padding: 0 10px; border-radius: 4px; background: transparent; border: none; box-shadow: none; color: @k_text; }
button.files-place:hover { background: @k_control; }
listview.files-list { background: transparent; padding: 8px; }
listview.files-list > row { padding: 0 10px; border-radius: 6px; background: transparent; }
listview.files-list > row:hover { background: @k_control; }
listview.files-list > row:selected { background: @k_raised; box-shadow: inset 0 0 0 1px @k_accent; color: @k_text; }
.files-row { min-height: 36px; }
.files-note { margin: 0 16px 8px 16px; }
"#;

#[cfg(test)]
mod tests {
    use super::*;

    /// A name to save keeps the end that names its kind whatever is typed before it (W07: "exp-teste" over the selected
    /// "kalango-cast.kalcast" saved "exp-teste.toml"); the part selected at first is the name without that end.
    #[test]
    fn a_saved_name_keeps_its_kinds_end() {
        assert_eq!(kept_suffix("kalango-cast.kalcast.toml"), ".kalcast.toml");
        assert_eq!(kept_suffix("Cast 2026-12-09 23.21.12.mp4"), ".mp4", "a time in the name is no extension");
        assert_eq!(kept_suffix("sem-extensao"), "");
        assert_eq!(kept_suffix(".toml"), "", "a hidden name is all name");
        let s = ".kalcast.toml";
        assert_eq!(with_suffix("exp-teste", s), "exp-teste.kalcast.toml");
        assert_eq!(with_suffix("exp-teste.toml", s), "exp-teste.kalcast.toml");
        assert_eq!(with_suffix("exp-teste.kalcast.toml", s), "exp-teste.kalcast.toml");
        assert_eq!(with_suffix("Exp.KALCAST.TOML", s), "Exp.KALCAST.TOML");
        assert_eq!(with_suffix("notas.txt", s), "notas.txt.kalcast.toml");
        assert_eq!(with_suffix("qualquer", ""), "qualquer");
    }

    /// [`a_folder_refused_is_said_in_the_dialog_now`] on every run of the tests, on a private display.
    #[test]
    fn a_folder_refused_is_said_in_the_dialog() {
        crate::on_private_display("files::tests::a_folder_refused_is_said_in_the_dialog_now");
    }

    /// A folder the check refuses ("/": not the person's) is refused in the dialog, with why, and the dialog stays; one
    /// it takes is chosen.
    #[test]
    #[ignore = "needs a display (headless: xvfb-run -a)"]
    fn a_folder_refused_is_said_in_the_dialog_now() {
        crate::on_gtk(|| {
            let settle = || {
                let ctx = glib::MainContext::default();
                let end = std::time::Instant::now() + std::time::Duration::from_millis(300);
                while std::time::Instant::now() < end {
                    ctx.iteration(false);
                }
            };
            let all = |w: &gtk::Widget| {
                let mut out = vec![w.clone()];
                let mut i = 0;
                while i < out.len() {
                    let mut c = out[i].first_child();
                    while let Some(x) = c {
                        c = x.next_sibling();
                        out.push(x);
                    }
                    i += 1;
                }
                out
            };
            for (start, good) in [(PathBuf::from("/"), false), (scratch("checked"), true)] {
                let got: Rc<RefCell<Option<PathBuf>>> = Rc::default();
                let g = got.clone();
                let ask = Ask { title: "t".into(), pick: Pick::Folder, kind: None, folder: Some(start.clone()) };
                choose_checked(None, ask, crate::app::check_folder, move |p| *g.borrow_mut() = Some(p));
                settle();
                let w = gtk::Window::list_toplevels()
                    .into_iter()
                    .filter_map(|w| w.downcast::<gtk::Window>().ok())
                    .find(|w| w.is_visible())
                    .expect("the dialog");
                let widgets = all(w.upcast_ref());
                let act = widgets.iter().find_map(|x| x.clone().downcast::<gtk::Button>().ok().filter(|b| b.has_css_class("first-primary")));
                act.expect("its button").emit_clicked();
                settle();
                if good {
                    assert_eq!(got.borrow().as_deref(), Some(start.as_path()));
                    assert!(!w.is_visible(), "chosen: the dialog closes");
                } else {
                    assert!(got.borrow().is_none(), "\"/\" is not taken");
                    let note = widgets.iter().find(|x| x.widget_name() == "files-note").cloned().and_downcast::<gtk::Label>().unwrap().label();
                    assert_eq!(Err(note.to_string()), crate::app::check_folder(&start), "why, in the dialog");
                    assert!(w.is_visible(), "refused: the dialog stays");
                    w.destroy();
                }
            }
        });
    }

    fn scratch(name: &str) -> PathBuf {
        let d = cast_core::testing::path(&format!("cast-files-{name}"));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    /// A folder's folders first, then its files of the kind, by name; hidden ones, other kinds and a link to nothing left
    /// out; only the folders when a folder is chosen; a file is itself; what is not there says why.
    #[test]
    fn a_folder_shows_what_can_be_chosen() {
        let d = scratch("look");
        std::fs::create_dir(d.join("zebra")).unwrap();
        std::fs::create_dir(d.join(".hidden")).unwrap();
        for f in ["b.PNG", "A.jpg", "c.txt", ".x.png"] {
            std::fs::write(d.join(f), "x").unwrap();
        }
        std::os::unix::fs::symlink(d.join("nothing"), d.join("gone.png")).unwrap();
        let names = |f: Result<Found, String>| match f {
            Ok(Found::Folder(_, all)) => all.into_iter().map(|e| e.name).collect::<Vec<_>>(),
            o => panic!("{o:?}"),
        };
        assert_eq!(names(look(&d, Some(&["png", "jpg"]), false)), ["zebra", "A.jpg", "b.PNG"]);
        assert_eq!(names(look(&d, None, false)), ["zebra", "A.jpg", "b.PNG", "c.txt"]);
        assert_eq!(names(look(&d, None, true)), ["zebra"]);
        assert_eq!(look(&d.join("c.txt"), None, false), Ok(Found::File(d.join("c.txt"))));
        assert!(look(&d.join("nothing"), None, false).is_err());
        let real = std::fs::canonicalize(&d).unwrap();
        assert!(matches!(look(&d.join("zebra/.."), None, true), Ok(Found::Folder(p, _)) if p == real), "where it leads");
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn a_place_and_a_name_are_typed() {
        let (dir, home) = (Path::new("/v/a"), Path::new("/home/p"));
        for (t, want) in [("~", "/home/p"), ("~/x", "/home/p/x"), ("/tmp", "/tmp"), ("b", "/v/a/b"), ("~x", "/v/a/~x"), (" /tmp ", "/tmp")] {
            assert_eq!(typed(t, dir, home), Path::new(want), "{t}");
        }
        for (n, good) in [("a.md", true), ("", false), ("a/b", false), ("..", false), (".", false), ("ç ã.toml", true)] {
            assert_eq!(good_name(n), good, "{n}");
        }
    }

    #[test]
    fn the_disks_are_the_systems_list() {
        let m = "proc /proc proc rw 0 0\n/dev/sdb1 /media/p/Meu\\040Disco ext4 rw 0 0\n/dev/sdc1 /mnt/x ntfs3 rw 0 0\n/dev/nvme0n1p2 / ext4 rw 0 0\n";
        assert_eq!(disks(m), [PathBuf::from("/media/p/Meu Disco"), PathBuf::from("/mnt/x")]);
    }
}
