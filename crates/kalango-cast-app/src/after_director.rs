//! The Director on the "After recording" page (page "34 · Kalango Cast", frame "Pós-gravação"): the chosen recording's
//! summary, its highlights as vertical clips, and the titles it suggests. What they are made of is [`crate::recap`]; the
//! clips are cut by [`crate::vertical`]. Everything asked is the person's press, runs off the GTK thread and can be
//! stopped; nothing is cut, renamed or copied before they say so.

use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

use cast_core::markers::Marker;
use cast_core::{tr, trf};
use gtk::glib;
use gtk::prelude::*;
use serde_json::json;

use crate::captions::Cue;
use crate::planned::wrap;
use crate::recap::{self, Moment, Renamed, Stopped};
use crate::ui::widgets::{hbox, icon, label, line_height, spacer, vbox};
use crate::vertical::{self, Clip, Fit};

/// What the page gives these panels: what to do with a recording.
pub struct Page {
    /// Lists the folder again, then shows this recording (None: the one shown).
    pub refresh: Box<dyn Fn(Option<PathBuf>)>,
    /// Plays the recording from here (s).
    pub play: Box<dyn Fn(f64)>,
    /// What can be saved of the recording changed (its summary came).
    pub changed: Box<dyn Fn()>,
    /// Whether there is anything to find highlights in (the card can be pressed).
    pub highlights: Box<dyn Fn(bool)>,
}

/// What was read of the recording shown.
struct Data {
    main: PathBuf,
    cues: Vec<Cue>,
    marks: Vec<Marker>,
    /// The recording notes where the captions burned into its picture are ([`cast_core::burned`]): a clip can cover them.
    burned_noted: bool,
    /// Whether the local model can be asked, or why not.
    model: Result<(), String>,
}

/// What runs for one panel: started, it stops the one before; only the latest one's results count.
#[derive(Default)]
struct Job(RefCell<Option<Arc<AtomicBool>>>);

impl Job {
    fn start(&self) -> Arc<AtomicBool> {
        self.stop();
        let me = Arc::new(AtomicBool::new(false));
        *self.0.borrow_mut() = Some(me.clone());
        me
    }

    fn stop(&self) {
        if let Some(c) = self.0.borrow_mut().take() {
            c.store(true, Ordering::Release);
        }
    }

    fn is(&self, me: &Arc<AtomicBool>) -> bool {
        self.0.borrow().as_ref().is_some_and(|c| Arc::ptr_eq(c, me))
    }

    /// It ended: whether its result counts.
    fn ended(&self, me: &Arc<AtomicBool>) -> bool {
        let mine = self.is(me);
        if mine {
            self.0.borrow_mut().take();
        }
        mine
    }
}

impl Drop for Job {
    fn drop(&mut self) {
        self.stop();
    }
}

enum Word<S, T> {
    Step(S),
    Done(T),
}

/// Runs `f` off the GTK thread; what it tells on the way goes to `step` and its result to `done`, on the GTK thread.
fn run<S: Send + 'static, T: Send + 'static>(
    f: impl FnOnce(&dyn Fn(S)) -> T + Send + 'static,
    step: impl Fn(S) + 'static,
    done: impl FnOnce(T) + 'static,
) {
    let (tx, rx) = async_channel::unbounded::<Word<S, T>>();
    let _ = std::thread::Builder::new().name("cast-recap".into()).spawn(move || {
        let out = f(&|s| {
            let _ = tx.send_blocking(Word::Step(s));
        });
        let _ = tx.send_blocking(Word::Done(out));
    });
    glib::spawn_future_local(async move {
        while let Ok(w) = rx.recv().await {
            match w {
                Word::Step(s) => step(s),
                Word::Done(t) => {
                    done(t);
                    return;
                }
            }
        }
    });
}

/// What is told of a recording renamed here (from, to).
type OnRenamed = Box<dyn Fn(&Path, &Path)>;

thread_local! {
    /// The summaries made while the app is open, by recording.
    static SUMMARIES: RefCell<HashMap<PathBuf, String>> = RefCell::new(HashMap::new());
    /// The recording whose summary was asked for from another page (the recovery's card).
    static WANTED: RefCell<Option<PathBuf>> = const { RefCell::new(None) };
    /// Who is told when a recording gets another name here (the window: its "Saved" banner names it as it is now).
    static ON_RENAMED: RefCell<Option<OnRenamed>> = const { RefCell::new(None) };
}

/// `f(from, to)` each time a recording is renamed here (or its rename undone), on the GTK thread.
pub fn on_renamed(f: impl Fn(&Path, &Path) + 'static) {
    ON_RENAMED.with(|o| *o.borrow_mut() = Some(Box::new(f)));
}

/// The summary of `recording` made here, if one was.
pub fn summary_of(recording: &Path) -> Option<String> {
    SUMMARIES.with(|s| s.borrow().get(&recap::main_of(recording)).cloned())
}

/// The page, when next shown, shows `recording` and asks for its summary.
pub fn want_summary(recording: &Path) {
    WANTED.with(|w| *w.borrow_mut() = Some(recording.to_path_buf()));
}

/// The recording another page asked to be shown with its summary.
pub fn wanted() -> Option<PathBuf> {
    WANTED.with(|w| w.borrow().clone())
}

fn button(text: &str, ic: &'static str, primary: bool) -> gtk::Button {
    let r = hbox(6);
    r.append(&icon(ic, 14, &[if primary { "on-accent" } else { "text2" }]));
    r.append(&label(text, &["t12", "medium"]));
    let b = gtk::Button::builder().child(&r).css_classes(["after-btn"]).valign(gtk::Align::Center).build();
    if primary {
        b.add_css_class("primary");
    }
    b
}

/// A line that shows only when it says something.
fn note(classes: &[&str]) -> gtk::Label {
    let l = wrap("", classes);
    l.set_visible(false);
    l.connect_label_notify(|l| l.set_visible(!l.label().is_empty()));
    l
}

fn empty(b: &gtk::Box) {
    while let Some(c) = b.first_child() {
        b.remove(&c);
    }
}

/// "0:42 – 1:10".
fn span(m: &Moment) -> String {
    let clock = |s: f64| {
        let s = s.max(0.0) as u64;
        match s >= 3600 {
            true => format!("{}:{:02}:{:02}", s / 3600, s / 60 % 60, s % 60),
            false => format!("{}:{:02}", s / 60, s % 60),
        }
    };
    format!("{} – {}", clock(m.from), clock(m.to))
}

/// What a moment's row says under its title: how long it is, and why it is here.
fn why(m: &Moment) -> String {
    let secs = trf("{n} s", &[("n", format!("{:.0}", m.to - m.from))]);
    match (m.marked, m.grade) {
        (true, _) => format!("{secs} · {}", tr("you marked it")),
        (false, Some(g)) => format!("{secs} · {}", trf("the local model's grade: {n} of 10", &[("n", g.to_string())])),
        (false, None) => secs,
    }
}

/// Shows a recording (or none).
type Show = Rc<dyn Fn(Option<&Path>)>;

/// The panels, to be put where the page draws them.
#[derive(Clone)]
pub struct Panels {
    pub summary: gtk::Box,
    pub highlights: gtk::Box,
    pub titles: gtk::Box,
    show: Show,
    find: Rc<dyn Fn()>,
}

impl Panels {
    /// Shows `recording` (None: none) in the panels; the one shown already goes on as it is.
    pub fn show(&self, recording: Option<&Path>) {
        (self.show)(recording);
    }

    /// Looks for the highlights of the recording shown.
    pub fn find_highlights(&self) {
        (self.find)();
    }
}

/// The three panels, for `page`.
pub fn panels(page: Page) -> Panels {
    let page = Rc::new(page);
    let shown: Rc<RefCell<Option<PathBuf>>> = Rc::default();
    let data: Rc<RefCell<Option<Rc<Data>>>> = Rc::default();
    let summary = SummaryPanel::new(data.clone(), page.clone());
    let highlights = Highlights::new(data.clone(), page.clone());
    let titles = Titles::new(data.clone(), shown.clone(), page.clone());
    let show: Show = {
        let (shown, data, page) = (shown.clone(), data.clone(), page.clone());
        let (summary, highlights, titles) = (summary.clone(), highlights.clone(), titles.clone());
        Rc::new(move |recording: Option<&Path>| {
            if shown.borrow().as_deref() == recording && data.borrow().is_some() {
                return;
            }
            *shown.borrow_mut() = recording.map(Path::to_path_buf);
            *data.borrow_mut() = None;
            summary.reset();
            highlights.reset();
            titles.reset(recording);
            (page.highlights)(false);
            let Some(path) = recording.map(Path::to_path_buf) else { return };
            let (shown, data, page) = (shown.clone(), data.clone(), page.clone());
            let (summary, highlights, titles) = (summary.clone(), highlights.clone(), titles.clone());
            let p2 = path.clone();
            run(
                move |_: &dyn Fn(())| {
                    let main = recap::main_of(&path);
                    Data {
                        cues: crate::captions::cues_of(&main).unwrap_or_default(),
                        marks: cast_core::markers::read(&main),
                        burned_noted: cast_core::burned::read(&main).is_some(),
                        model: crate::director::tasks_there(),
                        main,
                    }
                },
                |()| {},
                move |d| {
                    if shown.borrow().as_ref() != Some(&p2) {
                        return;
                    }
                    let d = Rc::new(d);
                    *data.borrow_mut() = Some(d.clone());
                    (page.highlights)(!d.cues.is_empty() || !d.marks.is_empty());
                    summary.ready(&d);
                    highlights.ready(&d);
                    titles.ready(&d);
                    let asked = WANTED.with(|w| w.borrow_mut().take_if(|w| *w == p2 || *w == d.main).is_some());
                    if asked && summary_of(&d.main).is_none() {
                        summary.ask();
                    }
                },
            );
        })
    };
    let find = {
        let h = highlights.clone();
        Rc::new(move || h.find())
    };
    Panels { summary: summary.root.clone(), highlights: highlights.root.clone(), titles: titles.root.clone(), show, find }
}

/// "Summary": what was said in the recording, when it is asked.
struct SummaryPanel {
    root: gtk::Box,
    ask: gtk::Button,
    stop: gtk::Button,
    copy: gtk::Button,
    text: gtk::Label,
    said: gtk::Label,
    job: Job,
    data: Rc<RefCell<Option<Rc<Data>>>>,
    page: Rc<Page>,
}

impl SummaryPanel {
    fn new(data: Rc<RefCell<Option<Rc<Data>>>>, page: Rc<Page>) -> Rc<SummaryPanel> {
        let root = vbox(6);
        let head = hbox(8);
        let t = label(tr("Summary"), &["t13", "semibold"]);
        head.append(&t);
        head.append(&spacer());
        let copy = button(tr("Copy"), "doc", false);
        let stop = button(tr("Stop"), "close", false);
        let ask = button(tr("Ask the Director for a summary"), "spark", false);
        ask.set_widget_name("ask-summary");
        for b in [&copy, &stop, &ask] {
            b.set_visible(false);
            head.append(b);
        }
        root.append(&head);
        let text = note(&["t12", "text2"]);
        text.set_selectable(true);
        text.set_widget_name("summary-text");
        root.append(&text);
        let said = note(&["t11", "muted"]);
        root.append(&said);
        let me = Rc::new(SummaryPanel { root, ask, stop, copy, text, said, job: Job::default(), data, page });
        let weak = Rc::downgrade(&me);
        me.ask.connect_clicked(move |_| {
            if let Some(me) = weak.upgrade() {
                me.ask();
            }
        });
        let weak = Rc::downgrade(&me);
        me.stop.connect_clicked(move |_| {
            if let Some(me) = weak.upgrade() {
                me.job.stop();
                me.said.set_label("");
                me.idle();
            }
        });
        let weak = Rc::downgrade(&me);
        me.copy.connect_clicked(move |b| {
            if let Some(me) = weak.upgrade() {
                b.clipboard().set_text(&me.text.label());
                me.said.set_label(tr("Copied."));
            }
        });
        me
    }

    fn reset(&self) {
        self.job.stop();
        self.text.set_label("");
        self.said.set_label("");
        for b in [&self.ask, &self.stop, &self.copy] {
            b.set_visible(false);
        }
    }

    fn ready(&self, d: &Data) {
        self.text.set_label(&summary_of(&d.main).unwrap_or_default());
        self.idle();
        self.said.set_label(match &d.model {
            _ if d.cues.is_empty() => recap::no_captions(),
            Err(why) => why,
            Ok(()) => "",
        });
    }

    /// Nothing runs: what can be pressed.
    fn idle(&self) {
        let can = self.data.borrow().as_ref().is_some_and(|d| !d.cues.is_empty() && d.model.is_ok());
        let have = !self.text.label().is_empty();
        self.ask.set_visible(can && !have);
        self.copy.set_visible(have);
        self.stop.set_visible(false);
    }

    fn ask(self: &Rc<Self>) {
        let Some(d) = self.data.borrow().clone() else { return };
        if d.cues.is_empty() || d.model.is_err() {
            return;
        }
        let me = self.job.start();
        self.ask.set_visible(false);
        self.stop.set_visible(true);
        self.said.set_label(tr("The Director is reading the captions…"));
        let (cues, cancel) = (d.cues.clone(), me.clone());
        let (on_step, on_done, step_job) = (self.clone(), self.clone(), me.clone());
        run(
            move |tell: &dyn Fn((usize, usize))| recap::summary(&cues, &crate::director::ask_task, &cancel, &|k, n| tell((k, n))),
            move |(k, n)| {
                if on_step.job.is(&step_job) && n > 1 {
                    let what = [("k", k.to_string()), ("n", n.to_string())];
                    on_step.said.set_label(&trf("The Director is reading the captions… part {k} of {n}", &what));
                }
            },
            move |r| {
                if !on_done.job.ended(&me) {
                    return;
                }
                match r {
                    Ok(text) => {
                        SUMMARIES.with(|s| s.borrow_mut().insert(d.main.clone(), text.clone()));
                        on_done.text.set_label(&text);
                        on_done.said.set_label(tr("Made by the local model from the captions: read it before using it."));
                        (on_done.page.changed)();
                    }
                    Err(Stopped::Cancelled) => on_done.said.set_label(""),
                    Err(Stopped::Failed(why)) => on_done.said.set_label(&why),
                }
                on_done.idle();
            },
        );
    }
}

/// "Highlights in 9:16": found, approved by the person, then cut.
struct Highlights {
    root: gtk::Box,
    said: gtk::Label,
    bar: gtk::ProgressBar,
    rows: gtk::Box,
    options: gtk::Box,
    middle: gtk::ToggleButton,
    whole: gtk::ToggleButton,
    captions: gtk::CheckButton,
    /// Why the captions start off (a recording that does not say where its own are).
    unnoted: gtk::Label,
    cut: gtk::Button,
    cut_text: gtk::Label,
    stop: gtk::Button,
    close: gtk::Button,
    /// The moments proposed, each with its row's check.
    found: RefCell<Vec<(Moment, gtk::CheckButton)>>,
    job: Job,
    data: Rc<RefCell<Option<Rc<Data>>>>,
    page: Rc<Page>,
}

impl Highlights {
    fn new(data: Rc<RefCell<Option<Rc<Data>>>>, page: Rc<Page>) -> Rc<Highlights> {
        let root = vbox(8);
        root.set_widget_name("highlights");
        root.set_visible(false);
        root.set_margin_top(8);
        let head = hbox(8);
        let t = label(tr("Highlights in 9:16"), &["t13", "semibold"]);
        head.append(&t);
        head.append(&spacer());
        let close = button(tr("Close"), "close", false);
        head.append(&close);
        root.append(&head);
        let said = note(&["t11", "muted"]);
        root.append(&said);
        let bar = gtk::ProgressBar::new();
        bar.add_css_class("recap-bar");
        bar.set_visible(false);
        root.append(&bar);
        let rows = vbox(4);
        root.append(&rows);
        // how a landscape picture becomes a vertical one, and the captions
        let options = hbox(6);
        let middle = gtk::ToggleButton::builder()
            .label(tr("The middle of the picture"))
            .active(true)
            .css_classes(["first-chip", "after-chip", "after-kind"])
            .build();
        let whole = gtk::ToggleButton::builder().label(tr("All of it, between bars")).css_classes(["first-chip", "after-chip", "after-kind"]).build();
        whole.set_group(Some(&middle));
        options.append(&middle);
        options.append(&whole);
        let captions = gtk::CheckButton::builder().label(tr("Captions on the picture")).active(true).css_classes(["t12"]).build();
        options.append(&captions);
        options.append(&spacer());
        // (a recording that does not say where its own captions are: why its captions start off)
        let unnoted = note(&["t11", "muted"]);
        unnoted.set_label(tr(
            "This recording does not say where its own captions were drawn (it was made before the Cast noted it): captions drawn on the clips could be a second one over them. Turn them on only if it has none.",
        ));
        unnoted.set_visible(false);
        let stop = button(tr("Stop"), "close", false);
        options.append(&stop);
        let cut = button("", "phone", true);
        cut.set_widget_name("cut-clips");
        let cut_text = cut.child().and_then(|c| c.last_child()).and_downcast::<gtk::Label>().expect("the button's text");
        options.append(&cut);
        // (the options and, under them, why the captions start off)
        let row = options;
        let options = vbox(4);
        options.append(&row);
        options.append(&unnoted);
        root.append(&options);
        let me = Rc::new(Highlights {
            root,
            said,
            bar,
            rows,
            options,
            middle,
            whole,
            captions,
            unnoted,
            cut,
            cut_text,
            stop,
            close,
            found: RefCell::default(),
            job: Job::default(),
            data,
            page,
        });
        type Act = fn(&Rc<Highlights>);
        let acts: [(&gtk::Button, Act); 3] = [(&me.close, |h| h.reset()), (&me.stop, Highlights::stopped), (&me.cut, Highlights::cut)];
        for (b, act) in acts {
            let weak = Rc::downgrade(&me);
            b.connect_clicked(move |_| {
                if let Some(me) = weak.upgrade() {
                    act(&me);
                }
            });
        }
        me
    }

    fn reset(&self) {
        self.job.stop();
        empty(&self.rows);
        self.found.borrow_mut().clear();
        self.said.set_label("");
        self.bar.set_visible(false);
        self.options.set_visible(false);
        self.root.set_visible(false);
    }

    fn ready(&self, d: &Data) {
        let own = vertical::vertical_file(&d.main).is_some();
        for b in [&self.middle, &self.whole] {
            b.set_visible(!own);
        }
        self.captions.set_visible(!d.cues.is_empty());
        // one that does not say where its own are: off, and why
        self.captions.set_active(d.burned_noted);
        self.unnoted.set_visible(!d.cues.is_empty() && !d.burned_noted);
    }

    /// Something runs, or not any more.
    fn busy(&self, on: bool) {
        self.stop.set_visible(on);
        self.bar.set_visible(on);
        self.options.set_visible(on || !self.found.borrow().is_empty());
        self.cut.set_visible(!on);
        self.rows.set_sensitive(!on);
        for w in [self.middle.upcast_ref::<gtk::Widget>(), self.whole.upcast_ref(), self.captions.upcast_ref()] {
            w.set_sensitive(!on);
        }
        self.recount();
    }

    /// The button says how many clips it cuts.
    fn recount(&self) {
        let n = self.found.borrow().iter().filter(|(_, c)| c.is_active()).count();
        self.cut_text.set_label(&match n {
            1 => tr("Cut 1 clip").to_string(),
            n => trf("Cut {n} clips", &[("n", n.to_string())]),
        });
        // nothing chosen: no "Cut 0 clips" (the line above says to choose)
        self.cut.set_visible(n > 0 && !self.stop.is_visible());
    }

    fn stopped(self: &Rc<Self>) {
        self.job.stop();
        self.said.set_label(tr("Stopped."));
        self.busy(false);
    }

    fn find(self: &Rc<Self>) {
        let Some(d) = self.data.borrow().clone() else { return };
        if self.job.0.borrow().is_some() {
            return;
        }
        self.reset();
        let me = self.job.start();
        self.root.set_visible(true);
        self.said.set_label(tr("The Director is looking for the best moments…"));
        self.bar.set_fraction(0.0);
        self.busy(true);
        self.in_view();
        let (main, cues, marks, model, cancel) = (d.main.clone(), d.cues.clone(), d.marks.clone(), d.model.is_ok(), me.clone());
        let (on_step, on_done, step_job) = (self.clone(), self.clone(), me.clone());
        run(
            move |tell: &dyn Fn((usize, usize))| {
                let length =
                    cast_mux::inspect::inspect_file(&main).map_err(|e| Stopped::Failed(cast_core::text::humane(&e.to_string())))?.duration_s();
                let all = recap::moments(&cues, &marks, length);
                let ask: recap::Ask = &crate::director::ask_task;
                recap::highlights(all, &cues, model.then_some(ask), &cancel, &|k, n| tell((k, n)))
            },
            move |(k, n)| {
                if on_step.job.is(&step_job) {
                    on_step.bar.set_fraction(k as f64 / n.max(1) as f64);
                }
            },
            move |r| {
                if !on_done.job.ended(&me) {
                    return;
                }
                match r {
                    Ok(found) => on_done.propose(found, &d),
                    Err(Stopped::Cancelled) => {}
                    Err(Stopped::Failed(why)) => {
                        on_done.said.set_label(&why);
                        on_done.busy(false);
                    }
                }
            },
        );
    }

    /// The moments found, for the person to choose from.
    fn propose(self: &Rc<Self>, found: Vec<Moment>, d: &Data) {
        self.said.set_label(&match (&d.model, found.is_empty()) {
            (_, true) if d.cues.is_empty() => {
                tr("No moment found: without captions, the highlights are around the markers (M while recording).").to_string()
            }
            (_, true) => tr("No moment stood out in this recording.").to_string(),
            (Err(why), false) => format!("{} {why}", tr("Only the moments you marked.")),
            (Ok(()), false) => tr("Choose the ones to cut: nothing is cut before you press it.").to_string(),
        });
        for m in found {
            let row = hbox(10);
            row.add_css_class("recap-row");
            let check = gtk::CheckButton::builder().active(true).valign(gtk::Align::Center).build();
            row.append(&check);
            let time = label(&span(&m), &["t11", "mono", "muted"]);
            time.set_hexpand(false);
            row.append(&time);
            let col = vbox(1);
            col.set_hexpand(true);
            col.set_valign(gtk::Align::Center);
            let title = if m.title.is_empty() { tr("highlight").to_string() } else { m.title.clone() };
            let t = label(&title, &["t12", "medium"]);
            t.set_ellipsize(gtk::pango::EllipsizeMode::End);
            t.set_max_width_chars(1);
            t.set_hexpand(true);
            line_height(&t, 15);
            col.append(&t);
            let w = label(&why(&m), &["t11", "muted"]);
            line_height(&w, 13);
            col.append(&w);
            row.append(&col);
            let see = button(tr("See"), "play", false);
            let (page, at) = (self.page.clone(), m.from);
            see.connect_clicked(move |_| (page.play)(at));
            row.append(&see);
            self.rows.append(&row);
            let weak = Rc::downgrade(self);
            check.connect_toggled(move |_| {
                if let Some(me) = weak.upgrade() {
                    me.recount();
                }
            });
            self.found.borrow_mut().push((m, check));
        }
        self.busy(false);
        self.in_view();
    }

    /// The page scrolls to the panel (it is under the cards), once it is laid out.
    fn in_view(&self) {
        let root = self.root.downgrade();
        glib::timeout_add_local_once(Duration::from_millis(80), move || {
            let Some(root) = root.upgrade() else { return };
            if let Some(v) = root.ancestor(gtk::Viewport::static_type()).and_downcast::<gtk::Viewport>() {
                v.scroll_to(&root, None);
            }
        });
    }

    /// Cuts the ones chosen, one after the other.
    fn cut(self: &Rc<Self>) {
        let Some(d) = self.data.borrow().clone() else { return };
        let fit = if self.whole.is_active() { Fit::Bars } else { Fit::Crop };
        let captions = if self.captions.is_active() { d.cues.clone() } else { Vec::new() };
        let clips: Vec<Clip> = self
            .found
            .borrow()
            .iter()
            .filter(|(_, c)| c.is_active())
            .map(|(m, _)| Clip { recording: d.main.clone(), from: m.from, to: m.to, title: m.title.clone(), fit, captions: captions.clone() })
            .collect();
        if clips.is_empty() || self.job.0.borrow().is_some() {
            return;
        }
        let total = clips.len();
        let me = self.job.start();
        self.bar.set_fraction(0.0);
        self.busy(true);
        self.said.set_label(tr("Cutting the clips…"));
        let cancel = me.clone();
        let (on_step, on_done, step_job) = (self.clone(), self.clone(), me.clone());
        run(
            move |tell: &dyn Fn((usize, f64))| cut_all(&clips, &cancel, recording_now, &|k, p| tell((k, p))),
            move |(k, p)| {
                if on_step.job.is(&step_job) {
                    on_step.bar.set_fraction((k as f64 + p) / total as f64);
                    let what = [("k", (k + 1).to_string()), ("n", total.to_string()), ("p", format!("{:.0}", p * 100.0))];
                    on_step.said.set_label(&trf("Cutting clip {k} of {n}: {p} %", &what));
                }
            },
            move |(saved, why)| {
                let counts = on_done.job.ended(&me);
                if !saved.is_empty() {
                    // (what was saved is listed, whatever the panel shows by now)
                    (on_done.page.refresh)(None);
                }
                if !counts {
                    return;
                }
                let done = match saved.len() {
                    0 => String::new(),
                    1 => tr("1 clip saved next to the recording.").to_string(),
                    n => trf("{n} clips saved next to the recording.", &[("n", n.to_string())]),
                };
                on_done.said.set_label(&match why {
                    Some(Stopped::Failed(why)) if saved.is_empty() => trf("The clip could not be cut: {why}", &[("why", why)]),
                    Some(Stopped::Failed(why)) => format!("{done} {}", trf("The next one could not be cut: {why}", &[("why", why)])),
                    Some(Stopped::Cancelled) | None => done,
                });
                // the ones saved are done: pressed again, only what is left is cut
                let chosen: Vec<gtk::CheckButton> = on_done.found.borrow().iter().map(|(_, c)| c.clone()).filter(|c| c.is_active()).collect();
                for c in chosen.iter().take(saved.len()) {
                    c.set_active(false);
                }
                on_done.busy(false);
            },
        );
    }
}

/// Cuts `clips` one after the other until one fails, it is stopped or a recording runs (`recording`: the machine is the
/// recording's then): the files saved, and why it ended early if it did.
fn cut_all(clips: &[Clip], cancel: &AtomicBool, recording: impl Fn() -> bool, tell: &dyn Fn(usize, f64)) -> (Vec<PathBuf>, Option<Stopped>) {
    let mut saved = Vec::new();
    for (k, c) in clips.iter().enumerate() {
        if recording() {
            return (saved, Some(Stopped::Failed(tr("a recording is running: cut them when it ends").to_string())));
        }
        tell(k, 0.0);
        match vertical::cut(c, cancel, &|p| tell(k, p)) {
            Ok(p) => saved.push(p),
            Err(cast_capture::clip::Stopped::Cancelled) => return (saved, Some(Stopped::Cancelled)),
            Err(cast_capture::clip::Stopped::Failed(why)) => return (saved, Some(Stopped::Failed(why))),
        }
    }
    (saved, None)
}

/// Whether the service records now (it is not there: nothing does).
fn recording_now() -> bool {
    crate::client::default_socket()
        .and_then(|s| crate::client::call(&s, "record.status", json!({}), Duration::from_secs(3)).ok())
        .is_some_and(|v| v["recording"] == json!(true) || v["starting"] == json!(true))
}

/// "Suggested titles": copied with a click, or given to the recording.
struct Titles {
    root: gtk::Box,
    ask: gtk::Button,
    rows: gtk::Box,
    said: gtk::Label,
    undo: gtk::Button,
    /// The last renaming, while its recording is the one shown.
    renamed: RefCell<Option<Renamed>>,
    renaming: Cell<bool>,
    job: Job,
    data: Rc<RefCell<Option<Rc<Data>>>>,
    shown: Rc<RefCell<Option<PathBuf>>>,
    page: Rc<Page>,
}

impl Titles {
    fn new(data: Rc<RefCell<Option<Rc<Data>>>>, shown: Rc<RefCell<Option<PathBuf>>>, page: Rc<Page>) -> Rc<Titles> {
        let root = vbox(6);
        let rows = vbox(6);
        root.append(&rows);
        let ask = button(tr("Suggest titles"), "spark", false);
        ask.set_widget_name("ask-titles");
        ask.set_halign(gtk::Align::Start);
        ask.set_visible(false);
        root.append(&ask);
        let foot = hbox(8);
        let said = note(&["t11", "muted"]);
        foot.append(&said);
        let undo = gtk::Button::builder().label(tr("Undo")).css_classes(["after-btn"]).valign(gtk::Align::Center).visible(false).build();
        foot.append(&undo);
        root.append(&foot);
        let me = Rc::new(Titles {
            root,
            ask,
            rows,
            said,
            undo,
            renamed: RefCell::default(),
            renaming: Cell::new(false),
            job: Job::default(),
            data,
            shown,
            page,
        });
        let weak = Rc::downgrade(&me);
        me.ask.connect_clicked(move |_| {
            if let Some(me) = weak.upgrade() {
                me.ask();
            }
        });
        let weak = Rc::downgrade(&me);
        me.undo.connect_clicked(move |_| {
            if let Some(me) = weak.upgrade() {
                me.undo();
            }
        });
        me
    }

    /// Another recording is shown: what was suggested goes, unless it is the same one under the name just given to it.
    fn reset(&self, recording: Option<&Path>) {
        self.job.stop();
        self.ask.set_visible(false);
        let same = self.renamed.borrow().as_ref().is_some_and(|r| recording.is_some_and(|p| recap::main_of(p) == r.recording));
        if same {
            return;
        }
        *self.renamed.borrow_mut() = None;
        self.undo.set_visible(false);
        self.said.set_label("");
        empty(&self.rows);
    }

    fn ready(&self, d: &Data) {
        let can = d.model.is_ok() && (!d.cues.is_empty() || !d.marks.is_empty());
        let have = self.rows.first_child().is_some();
        self.ask.set_visible(can && !have);
        if !can {
            self.said.set_label(match &d.model {
                Err(why) => why,
                Ok(()) => recap::no_captions(),
            });
        }
    }

    fn ask(self: &Rc<Self>) {
        let Some(d) = self.data.borrow().clone() else { return };
        let me = self.job.start();
        self.ask.set_sensitive(false);
        self.said.set_label(tr("The Director is thinking of titles…"));
        let (cues, marks, summary) = (d.cues.clone(), d.marks.clone(), summary_of(&d.main));
        let on_done = self.clone();
        run(
            move |_: &dyn Fn(())| recap::titles(&cues, &marks, summary.as_deref(), &crate::director::ask_task),
            |()| {},
            move |r| {
                on_done.ask.set_sensitive(true);
                if !on_done.job.ended(&me) {
                    return;
                }
                match r {
                    Ok(titles) => {
                        on_done.ask.set_visible(false);
                        on_done.said.set_label(tr("Suggestions of the local model: click one to copy it, or give it to the recording."));
                        for t in titles {
                            on_done.add(&t);
                        }
                    }
                    Err(why) => on_done.said.set_label(&why),
                }
            },
        );
    }

    /// A title's row, as drawn (388 × 44): a click copies it; its button gives it to the recording.
    fn add(self: &Rc<Self>, title: &str) {
        let row = hbox(0);
        row.add_css_class("recap-title");
        let l = label(title, &["t12", "medium"]);
        l.set_ellipsize(gtk::pango::EllipsizeMode::End);
        l.set_max_width_chars(1);
        l.set_hexpand(true);
        l.set_xalign(0.0);
        let copy = gtk::Button::builder().child(&l).css_classes(["flat", "recap-title-copy"]).hexpand(true).build();
        copy.set_tooltip_text(Some(&format!("{title}\n{}", tr("Click to copy"))));
        row.append(&copy);
        let give = gtk::Button::builder().label(tr("Rename")).css_classes(["after-btn", "recap-give"]).valign(gtk::Align::Center).build();
        give.set_tooltip_text(Some(tr("Gives this name to the recording and its files (with Undo)")));
        row.append(&give);
        self.rows.append(&row);
        let (weak, text) = (Rc::downgrade(self), title.to_string());
        copy.connect_clicked(move |b| {
            b.clipboard().set_text(&text);
            if let Some(me) = weak.upgrade() {
                me.said.set_label(&trf("Copied: {title}", &[("title", text.clone())]));
            }
        });
        let (weak, text) = (Rc::downgrade(self), title.to_string());
        give.connect_clicked(move |_| {
            if let Some(me) = weak.upgrade() {
                me.rename(&text);
            }
        });
    }

    fn rename(self: &Rc<Self>, title: &str) {
        let Some(path) = self.shown.borrow().clone() else { return };
        if self.renaming.replace(true) {
            return;
        }
        let (on_done, title) = (self.clone(), title.to_string());
        run(
            move |_: &dyn Fn(())| {
                let old = recap::main_of(&path);
                recap::rename(&path, &title).map(|r| (old, r))
            },
            |()| {},
            move |r| {
                on_done.renaming.set(false);
                match r {
                    Ok((old, r)) => {
                        on_done.moved(&old, &r.recording);
                        on_done.said.set_label(tr("The recording has this name now."));
                        on_done.undo.set_visible(true);
                        let at = r.recording.clone();
                        *on_done.renamed.borrow_mut() = Some(r);
                        (on_done.page.refresh)(Some(at));
                    }
                    Err(why) => on_done.said.set_label(&trf("Not renamed: {why}", &[("why", why)])),
                }
            },
        );
    }

    fn undo(self: &Rc<Self>) {
        let Some(r) = self.renamed.borrow().clone() else { return };
        if self.renaming.replace(true) {
            return;
        }
        let on_done = self.clone();
        run(
            move |_: &dyn Fn(())| (r.undo(), r),
            |()| {},
            move |(done, r)| {
                on_done.renaming.set(false);
                match done {
                    Ok(()) => {
                        let old = r.old();
                        on_done.moved(&r.recording, &old);
                        on_done.said.set_label("");
                        on_done.undo.set_visible(false);
                        (on_done.page.refresh)(Some(old));
                    }
                    Err(why) => on_done.said.set_label(&trf("Not renamed: {why}", &[("why", why)])),
                }
            },
        );
    }

    /// A recording has another name: its summary goes with it, and the window is told (9: "Saved in …" kept the old
    /// name).
    fn moved(&self, from: &Path, to: &Path) {
        SUMMARIES.with(|s| {
            let mut s = s.borrow_mut();
            if let Some(t) = s.remove(from) {
                s.insert(to.to_path_buf(), t);
            }
        });
        ON_RENAMED.with(|o| {
            if let Some(f) = o.borrow().as_ref() {
                f(from, to);
            }
        });
    }
}

pub const CSS: &str = r#"
.recap-row { min-height: 44px; padding: 0 10px; border-radius: 6px; background: @k_surface2; border: 1px solid @k_border; }
.recap-title { min-height: 44px; border-radius: 6px; background: @k_surface2; border: 1px solid @k_border; }
button.recap-title-copy { min-height: 42px; padding: 0 12px; background: transparent; border: none; box-shadow: none; }
button.recap-title-copy:hover { background: @k_control; }
button.after-btn.recap-give { min-height: 26px; padding: 0 8px; margin-right: 8px; font-size: 11px; }
progressbar.recap-bar trough, progressbar.recap-bar progress { min-height: 4px; border-radius: 2px; }
progressbar.recap-bar trough { background: @k_control; border: none; }
progressbar.recap-bar progress { background: @k_accent; border: none; }
"#;

#[cfg(test)]
mod tests {
    use super::*;

    fn moment(from: f64, to: f64, marked: bool, grade: Option<u64>) -> Moment {
        Moment { from, to, title: String::new(), marked, grade }
    }

    #[test]
    fn a_moments_row_says_when_and_why() {
        assert_eq!(span(&moment(42.4, 3670.0, false, None)), "0:42 – 1:01:10");
        assert!(why(&moment(0.0, 28.0, true, Some(9))).contains(tr("you marked it")));
        assert!(why(&moment(0.0, 28.0, false, Some(7))).contains('7'));
    }

    #[test]
    fn only_the_latest_job_counts_and_the_one_before_is_stopped() {
        let j = Job::default();
        let a = j.start();
        assert!(j.is(&a));
        let b = j.start();
        assert!(a.load(Ordering::Acquire) && !b.load(Ordering::Acquire));
        assert!(!j.ended(&a) && j.is(&b), "the old one's end changes nothing");
        assert!(j.ended(&b) && !j.ended(&b));
        let c = j.start();
        drop(j);
        assert!(c.load(Ordering::Acquire), "gone with its page");
    }

    /// Nothing is cut while a recording runs; stopped, what was saved is said.
    #[test]
    fn clips_wait_for_the_recording_to_end() {
        let clip = Clip { recording: "/nowhere/a.mp4".into(), from: 0.0, to: 10.0, title: String::new(), fit: Fit::Crop, captions: Vec::new() };
        let told = Cell::new(0);
        let (saved, why) = cut_all(std::slice::from_ref(&clip), &AtomicBool::new(false), || true, &|_, _| told.set(told.get() + 1));
        assert!(saved.is_empty() && matches!(why, Some(Stopped::Failed(_))) && told.get() == 0);
        let (saved, why) = cut_all(&[clip], &AtomicBool::new(false), || false, &|_, _| {});
        assert!(saved.is_empty() && matches!(why, Some(Stopped::Failed(_))), "no such recording");
        assert_eq!(cut_all(&[], &AtomicBool::new(false), || false, &|_, _| {}), (Vec::new(), None));
    }
}
