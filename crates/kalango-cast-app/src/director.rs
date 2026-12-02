//! The "Diretor IA" page: while a recording runs with the captions on, the Director listens (through the captions) and
//! asks the local model (`kalango-agente diretor`, LFM3 on this computer) whether a new subject started; each one
//! becomes a chapter proposal at the moment it started. It marks chapters alone only in "Acts within limits" with
//! "Mark chapters" allowed, and what it did can be undone. A short summary of what happened is kept too.

use std::cell::{Cell, RefCell};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::rc::Rc;
use std::time::{Duration, Instant};

use cast_core::{tr, trf};
use gtk::glib;
use gtk::prelude::*;
use serde_json::{json, Value};

use crate::planned::{caps, empty_panel, header, off_switches, page_root, wrap};
use crate::ui::widgets::{hbox, label, line_height, vbox};

/// What came just before, for the comparison.
const BEFORE_S: f64 = 60.0;
/// No other chapter this soon after one (a subject announced in one line and started in the next is one chapter).
const COOLDOWN_S: f64 = 45.0;
/// A summary at most this often.
const SUMMARY_EVERY: Duration = Duration::from_secs(120);

/// Whether a new subject at `at` comes too soon after the last chapter (`last`): it is one chapter then.
pub fn in_cooldown(at: f64, last: f64) -> bool {
    at - last < COOLDOWN_S
}

/// The next line worth asking the model about (each once, in order): lines with nothing before them (the first words)
/// or just after a chapter (one subject is one chapter) are passed over. Moves `judged` past what it looked at.
pub fn next_judgement(lines: &[(f64, String)], judged: &mut f64, last_chapter: f64) -> Option<(Vec<Value>, Vec<Value>, f64)> {
    loop {
        let (before, now, at) = next_window(lines, *judged)?;
        *judged = at;
        if !before.is_empty() && !in_cooldown(at, last_chapter) {
            return Some((before, now, at));
        }
    }
}

/// Whether the engine took the marker back (the Director's undo says "undone" only then).
pub fn undone(v: &Value) -> bool {
    v["removed"] == json!(true)
}

/// How much the Director may do.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Autonomy {
    Manual,
    Watches,
    Proposes,
    Acts,
}

fn as_json(l: &[&(f64, String)]) -> Vec<Value> {
    l.iter().map(|(at, t)| json!({"at_s": at, "texto": t})).collect()
}

/// Lines judged together: caption pieces are 4 s, too short alone; with the real model, three (12 s) found the change of
/// subject exactly at its first line, and two missed it.
const WINDOW_LINES: usize = 3;

/// The next line to judge (each once, in order): (the minute before it, it and the lines after it, its moment). It waits
/// until those lines came.
pub fn next_window(lines: &[(f64, String)], judged: f64) -> Option<(Vec<Value>, Vec<Value>, f64)> {
    let i = lines.iter().position(|(at, _)| *at > judged)?;
    let now: Vec<&(f64, String)> = lines.get(i..i + WINDOW_LINES)?.iter().collect();
    let line = &lines[i];
    let before: Vec<&(f64, String)> = lines[..i].iter().filter(|(at, _)| *at >= line.0 - BEFORE_S).collect();
    Some((as_json(&before), as_json(&now), line.0))
}

/// "1:05", "1:02:03".
fn clock(s: f64) -> String {
    let s = s.max(0.0) as u64;
    if s >= 3600 {
        format!("{}:{:02}:{:02}", s / 3600, s / 60 % 60, s % 60)
    } else {
        format!("{}:{:02}", s / 60, s % 60)
    }
}

/// Runs `kalango-agente diretor` with `input`, at most 2 minutes (off the GTK thread).
fn ask(bin: &Path, input: &Value) -> Result<Value, String> {
    let dir = std::env::var_os("XDG_RUNTIME_DIR").filter(|d| !d.is_empty()).map(PathBuf::from).ok_or("XDG_RUNTIME_DIR")?.join("kalango-cast");
    ask_in(&dir, bin, input)
}

/// What the page says when the system's kalango-agente does not answer the Director: the `diretor` command comes with
/// KalangoOS's Kalango Cast integration; an older kalango-agente answers nothing the Director can read.
pub fn no_director() -> &'static str {
    tr("This kalango-agente does not answer the Director: it needs the `diretor` command, which comes with KalangoOS's Kalango Cast integration.")
}

/// [`ask`] with the question's private file in `dir`.
fn ask_in(dir: &Path, bin: &Path, input: &Value) -> Result<Value, String> {
    // the question goes in a private file (the answer is read as it comes: a model that writes on and on never holds it)
    {
        use std::os::unix::fs::DirBuilderExt;
        std::fs::DirBuilder::new().recursive(true).mode(0o700).create(dir).map_err(|e| e.to_string())?;
    }
    static ASKED: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let file = dir.join(format!("diretor-{}-{}.json", std::process::id(), ASKED.fetch_add(1, std::sync::atomic::Ordering::Relaxed)));
    {
        use std::os::unix::fs::OpenOptionsExt;
        let mut f = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW)
            .open(&file)
            .map_err(|e| e.to_string())?;
        f.write_all(input.to_string().as_bytes()).map_err(|e| e.to_string())?;
    }
    let stdin = std::fs::File::open(&file).map_err(|e| e.to_string());
    let _ = std::fs::remove_file(&file);
    let (_, stdout, _) = crate::captions::run_within(Command::new(bin).arg("diretor").stdin(Stdio::from(stdin?)), Duration::from_secs(120))
        .map_err(|_| tr("The local model took too long").to_string())?;
    // the real command always answers one JSON object (even when the model is missing); anything else (nothing, a
    // failure, text) is a kalango-agente without it
    serde_json::from_slice::<Value>(&stdout).ok().filter(Value::is_object).ok_or_else(|| no_director().to_string())
}

fn call_engine(method: &'static str, params: Value) -> Result<Value, String> {
    let socket = crate::client::default_socket().ok_or_else(|| tr("not connected to the service").to_string())?;
    crate::client::call(&socket, method, params, Duration::from_secs(5)).map_err(|e| e.message())
}

/// Runs `f` off the GTK thread and gives its result to `done` on it.
fn off_thread<T: Send + 'static>(f: impl FnOnce() -> T + Send + 'static, done: impl FnOnce(T) + 'static) {
    let (tx, rx) = async_channel::bounded(1);
    std::thread::spawn(move || {
        let _ = tx.send_blocking(f());
    });
    glib::spawn_future_local(async move {
        if let Ok(v) = rx.recv().await {
            done(v);
        }
    });
}

struct State {
    lines: Vec<(f64, String)>,
    judged: f64,
    /// The moment of the last chapter proposed or marked (the cooldown).
    last_chapter: f64,
    recording: Option<PathBuf>,
    /// Who the recording is (from the captions), and the recordings that ended (their late lines are dropped).
    recording_id: Option<String>,
    ended: Vec<String>,
    /// One recording's session: a new recording makes a new one, and an answer asked in an older one is dropped.
    session: u64,
    /// A question is out to the model (never two at once, also across sessions).
    busy: bool,
    last_summary: Option<Instant>,
    summary_lines: usize,
}

impl State {
    fn new() -> State {
        State {
            lines: Vec::new(),
            judged: -1.0,
            last_chapter: f64::NEG_INFINITY,
            recording: None,
            recording_id: None,
            ended: Vec::new(),
            session: 0,
            busy: false,
            last_summary: None,
            summary_lines: 0,
        }
    }

    /// The recording now (from a caption line or the engine's status): a different one starts a new session at once,
    /// even with a question still out to the model (its answer is dropped when it comes). True when it did.
    fn see(&mut self, recording: Option<PathBuf>) -> bool {
        if recording == self.recording {
            return false;
        }
        let mut ended = std::mem::take(&mut self.ended);
        ended.extend(self.recording_id.take());
        let skip = ended.len().saturating_sub(16);
        ended.drain(..skip);
        *self = State { recording, ended, session: self.session + 1, busy: self.busy, ..State::new() };
        true
    }

    /// The recording marks are meant for: its file, and its start when the captions said who it is.
    fn target(&self) -> Option<(PathBuf, Option<u64>)> {
        let origin = self.recording_id.as_deref().and_then(|i| i.rsplit_once('-')).and_then(|(_, o)| o.parse().ok());
        self.recording.clone().map(|p| (p, origin))
    }

    /// A caption line heard in recording `id` (its file `path`): a new recording starts a new session; a late line of
    /// one that ended is dropped (false), never a reason to start over.
    fn see_line(&mut self, id: &str, path: &Path) -> bool {
        if self.ended.iter().any(|e| e == id) {
            return false;
        }
        if self.recording_id.as_deref() != Some(id) {
            let fresh = self.recording.as_deref() == Some(path) && self.recording_id.is_none() && self.lines.is_empty();
            if !fresh {
                self.see(None);
            }
            self.recording = Some(path.to_path_buf());
            self.recording_id = Some(id.to_string());
        }
        true
    }

    /// The model answered a question asked in `session`: the next one may go; true when the answer still counts
    /// (asked about this recording).
    fn answered(&mut self, session: u64) -> bool {
        self.busy = false;
        session == self.session
    }
}

/// Empties a list of rows (shows its "none" line again).
fn clear(list: &gtk::Box, none: &impl IsA<gtk::Widget>) {
    while let Some(c) = list.first_child() {
        list.remove(&c);
    }
    none.set_visible(true);
}

/// The parameters of a mark (or unmark) for the recording it was meant for: the engine refuses it if that recording
/// is over, so a chapter of one recording never lands in another.
fn for_recording(mut params: Value, recording: &Option<(PathBuf, Option<u64>)>) -> Value {
    if let Some((p, origin)) = recording {
        params["path"] = json!(p.display().to_string());
        // and its start, when known: a new recording at the same name is another one
        if let Some(o) = origin {
            params["origin_ns"] = json!(o);
        }
    }
    params
}

pub fn page() -> gtk::Box {
    let autonomy = Rc::new(Cell::new(Autonomy::Proposes));
    // the header as drawn: "Modo manual" with its switch, then how far the Director goes (three choices)
    let chosen = Rc::new(Cell::new(Autonomy::Proposes));
    let manual_box = hbox(8);
    manual_box.add_css_class("dir-manual");
    let manual_l = label(tr("Manual mode"), &["t12", "medium", "text2"]);
    manual_box.append(&manual_l);
    let manual = gtk::Switch::builder().valign(gtk::Align::Center).css_classes(["toggle30"]).build();
    manual.set_tooltip_text(Some(tr("Manual: the Director only listens, and proposes nothing")));
    manual_box.append(&manual);
    let seg = hbox(2);
    seg.add_css_class("approve-seg");
    seg.add_css_class("seg32");
    let mut opts: Vec<gtk::Button> = Vec::new();
    for (a, t) in [(Autonomy::Watches, tr("Only watches")), (Autonomy::Proposes, tr("Proposes")), (Autonomy::Acts, tr("Acts within limits"))] {
        let b = gtk::Button::builder().label(t).css_classes(["approve-opt"]).build();
        if a == Autonomy::Proposes {
            b.add_css_class("on");
        }
        b.set_widget_name(&format!("{}", a as u8));
        seg.append(&b);
        opts.push(b);
    }
    for b in &opts {
        let (all, autonomy, chosen, manual) = (opts.clone(), autonomy.clone(), chosen.clone(), manual.clone());
        b.connect_clicked(move |me| {
            for x in &all {
                x.remove_css_class("on");
            }
            me.add_css_class("on");
            chosen.set(match me.widget_name().as_str() {
                "1" => Autonomy::Watches,
                "3" => Autonomy::Acts,
                _ => Autonomy::Proposes,
            });
            if !manual.is_active() {
                autonomy.set(chosen.get());
            }
        });
    }
    {
        let (autonomy, chosen, seg) = (autonomy.clone(), chosen.clone(), seg.clone());
        manual.connect_active_notify(move |m| {
            autonomy.set(if m.is_active() { Autonomy::Manual } else { chosen.get() });
            seg.set_sensitive(!m.is_active());
        });
    }
    let mode = hbox(8);
    mode.append(&manual_box);
    mode.append(&seg);
    let root = page_root(header(
        tr("AI Director"),
        tr("Watches and proposes. It acts alone only where you allow, and everything can be undone."),
        &[mode.upcast()],
    ));
    // the design's three columns: proposals and history (560), what happens (720), and the Director's permissions
    // (400, the whole height at the right)
    let main = hbox(0);
    main.set_vexpand(true);
    let body = hbox(16);
    body.add_css_class("perf-body");
    body.set_hexpand(true);
    let left = vbox(0);
    left.set_size_request(560, -1);
    left.set_hexpand(false);
    // a message from the model (it is not installed, it did not answer): shown only when there is one
    let note = wrap("", &["t11", "muted"]);
    note.set_visible(false);
    note.connect_label_notify(|l| l.set_visible(!l.label().is_empty()));
    let section = |text: &str, top: i32| {
        let c = caps(text);
        line_height(&c, 12);
        c.set_margin_top(top);
        c
    };
    left.append(&note);
    left.append(&section(tr("Proposals now"), 3));
    let prop_area = vbox(0);
    prop_area.set_margin_top(8);
    let proposals = vbox(6);
    let no_proposal = empty_panel(tr("Nothing proposed"), tr("With the captions on and a recording running, each new subject the Director hears becomes a chapter proposal here, at the moment it started."));
    no_proposal.set_size_request(-1, 196);
    // its empty state fills it, without growing the column (the history takes the rest)
    no_proposal.set_vexpand(false);
    prop_area.set_vexpand(false);
    prop_area.append(&no_proposal);
    prop_area.append(&proposals);
    left.append(&prop_area);
    left.append(&section(tr("Done alone (allowed) · with undo"), 12));
    let done_area = vbox(0);
    done_area.set_margin_top(8);
    let done = vbox(8);
    let no_done = wrap(tr("Nothing done alone"), &["t11", "muted"]);
    done_area.append(&no_done);
    done_area.append(&done);
    left.append(&done_area);
    left.append(&section(tr("Session history"), 16));
    let hist_panel = vbox(0);
    hist_panel.add_css_class("perf-panel");
    hist_panel.set_margin_top(8);
    hist_panel.set_vexpand(true);
    let history = vbox(4);
    let no_history = wrap(tr("Each proposal and what you decided will be listed here, with the time."), &["t11", "muted"]);
    hist_panel.append(&no_history);
    hist_panel.append(&history);
    left.append(&hist_panel);
    body.append(&left);

    let middle = vbox(0);
    middle.set_hexpand(true);
    let boxed = |height: i32| {
        let p = vbox(6);
        p.add_css_class("perf-panel");
        p.set_size_request(-1, height);
        p.set_margin_top(8);
        p
    };
    middle.append(&section(tr("Who is speaking"), 3));
    let who = boxed(150);
    who.append(&wrap(tr("Telling the voices apart is not in the local model yet."), &["t11", "muted"]));
    middle.append(&who);
    middle.append(&section(tr("Summary of what happened"), 16));
    let summary_panel = boxed(260);
    let summary = wrap(tr("No summary yet: it comes after a few minutes of speech."), &["t12", "text2"]);
    summary_panel.append(&summary);
    middle.append(&summary_panel);
    middle.append(&section(tr("Captions and translation"), 16));
    let cap_panel = boxed(90);
    let cap_state = wrap(tr("Captions are off: the Director listens through them. Turn them on on the Captions page."), &["t11", "muted"]);
    cap_panel.append(&cap_state);
    middle.append(&cap_panel);
    body.append(&middle);
    main.append(&body);

    let right = vbox(0);
    right.add_css_class("dir-side");
    right.set_size_request(400, -1);
    right.set_hexpand(false);
    let rt = label(tr("What it may do alone"), &["t14", "semibold"]);
    line_height(&rt, 17);
    right.append(&rt);
    let rs = wrap(tr("The rest becomes a proposal. Change whenever you like."), &["t11", "muted"]);
    line_height(&rs, 13);
    rs.set_margin_top(3);
    right.append(&rs);
    let allow_marks = gtk::Switch::builder().active(true).valign(gtk::Align::Center).css_classes(["toggle30"]).build();
    let first = crate::planned::permission_row(tr("Mark chapters and highlights"), tr("in \"Acts within limits\""), Some(&allow_marks));
    first.set_margin_top(23);
    right.append(&first);
    let why = tr("Not in the engine yet.");
    let more = off_switches(
        &[
            (tr("Hide private windows and passwords"), ""),
            (tr("Save clips (last 30 s)"), ""),
            (tr("Switch scene"), tr("asks for approval")),
            (tr("Change volume and mute"), tr("asks for approval")),
        ],
        why,
    );
    more.set_margin_top(4);
    right.append(&more);
    let live = crate::planned::permission_row(tr("Start or stop the live"), tr("never alone"), None);
    live.set_margin_top(4);
    right.append(&live);
    let div = hbox(0);
    div.add_css_class("hline");
    div.set_margin_top(8);
    right.append(&div);
    let models = crate::planned::models_panel();
    models.set_margin_top(13);
    right.append(&models);
    let local = crate::planned::local_card();
    local.set_margin_top(16);
    right.append(&local);
    main.append(&right);
    // narrow windows: the permissions go under, then the middle under the proposals
    crate::ui::widgets::reflow(&main, 1300, vec![(right.clone().upcast(), 400)]);
    crate::ui::widgets::reflow(&body, 1000, vec![(left.clone().upcast(), 560)]);
    root.append(&main);

    let state = Rc::new(RefCell::new(State::new()));
    let add_history = {
        let (history, no_history) = (history.clone(), no_history.clone());
        Rc::new(move |text: String| {
            no_history.set_visible(false);
            let t = glib::DateTime::now_local().ok().and_then(|d| d.format("%H:%M").ok()).map(|s| s.to_string()).unwrap_or_default();
            let row = wrap(&format!("{t} · {text}"), &["t11", "text2"]);
            history.prepend(&row);
        })
    };
    // a chapter the Director did alone: with its undo
    let done_row = {
        let (done, no_done, add_history) = (done.clone(), no_done.clone(), add_history.clone());
        Rc::new(move |at: f64, title: String, recording: Option<(PathBuf, Option<u64>)>| {
            no_done.set_visible(false);
            let row = hbox(8);
            row.add_css_class("perf-panel");
            let l = wrap(&trf("Chapter at {time}: {title}", &[("time", clock(at)), ("title", title.clone())]), &["t12", "text2"]);
            row.append(&l);
            let undo = gtk::Button::builder().label(tr("Undo")).css_classes(["after-btn"]).valign(gtk::Align::Center).build();
            row.append(&undo);
            done.prepend(&row);
            let (row, add_history) = (row.clone(), add_history.clone());
            undo.connect_clicked(move |b| {
                b.set_sensitive(false);
                let (row, add_history, title2, recording) = (row.clone(), add_history.clone(), title.clone(), recording.clone());
                off_thread(
                    move || call_engine("record.unmark", for_recording(json!({"at_s": at, "label": title2}), &recording)),
                    move |r| match r {
                        Ok(v) if undone(&v) => {
                            row.set_sensitive(false);
                            add_history(trf("Undone: chapter at {time}", &[("time", clock(at))]));
                        }
                        Ok(_) => add_history(trf("Nothing to undo at {time}: the chapter is not there any more", &[("time", clock(at))])),
                        Err(e) => add_history(e),
                    },
                );
            });
        })
    };
    // a proposal waiting for the person
    let proposal_row = {
        let (proposals, no_proposal, add_history) = (proposals.clone(), no_proposal.clone(), add_history.clone());
        Rc::new(move |at: f64, title: String, recording: Option<(PathBuf, Option<u64>)>| {
            no_proposal.set_visible(false);
            let row = hbox(8);
            row.add_css_class("perf-panel");
            let l = wrap(&trf("New subject at {time}: {title}", &[("time", clock(at)), ("title", title.clone())]), &["t12", "text2"]);
            row.append(&l);
            let yes = gtk::Button::builder().label(tr("Mark chapter")).css_classes(["after-btn", "primary"]).valign(gtk::Align::Center).build();
            let no = gtk::Button::builder().label(tr("Ignore")).css_classes(["after-btn"]).valign(gtk::Align::Center).build();
            row.append(&yes);
            row.append(&no);
            proposals.prepend(&row);
            {
                let (row, proposals, add_history, title) = (row.clone(), proposals.clone(), add_history.clone(), title.clone());
                no.connect_clicked(move |_| {
                    proposals.remove(&row);
                    add_history(trf("Ignored: {title}", &[("title", title.clone())]));
                });
            }
            let (row, proposals, add_history) = (row.clone(), proposals.clone(), add_history.clone());
            yes.connect_clicked(move |b| {
                b.set_sensitive(false);
                let (row, proposals, add_history, t2, title) = (row.clone(), proposals.clone(), add_history.clone(), title.clone(), title.clone());
                let recording = recording.clone();
                off_thread(
                    move || call_engine("record.mark", for_recording(json!({"label": t2, "at_s": at}), &recording)),
                    move |r| match r {
                        Ok(_) => {
                            proposals.remove(&row);
                            add_history(trf("Chapter marked at {time}: {title}", &[("time", clock(at)), ("title", title)]));
                        }
                        Err(e) => add_history(e),
                    },
                );
            });
        })
    };
    // the judging: one line at a time, in order, never two at once; after each answer the next line (the summary
    // now and then in between)
    type Pump = Rc<RefCell<Option<Rc<dyn Fn()>>>>;
    let pump: Pump = Rc::new(RefCell::new(None));
    let again = {
        let pump = pump.clone();
        move || {
            let p = pump.borrow().clone();
            if let Some(p) = p {
                p();
            }
        }
    };
    {
        let (state, autonomy, allow_marks, note, summary) = (state.clone(), autonomy.clone(), allow_marks.clone(), note.clone(), summary.clone());
        let (proposal_row, done_row, add_history) = (proposal_row.clone(), done_row.clone(), add_history.clone());
        let again = Rc::new(again);
        let f: Rc<dyn Fn()> = Rc::new(move || {
            let level = autonomy.get();
            if level == Autonomy::Manual {
                return;
            }
            let Some(bin) = crate::captions::transcriber() else {
                note.set_label(tr("The local model (kalango-agente) is not installed here: the Director needs it."));
                return;
            };
            let mut st = state.borrow_mut();
            if st.busy {
                return;
            }
            // a summary now and then (also when it only watches)
            if st.lines.len() > st.summary_lines + 3 && st.last_summary.is_none_or(|t| t.elapsed() >= SUMMARY_EVERY) {
                st.busy = true;
                st.last_summary = Some(Instant::now());
                st.summary_lines = st.lines.len();
                let input = json!({"falas": st.lines.iter().map(|(at, t)| json!({"at_s": at, "texto": t})).collect::<Vec<_>>()});
                let session = st.session;
                drop(st);
                let (state, summary, again, note) = (state.clone(), summary.clone(), again.clone(), note.clone());
                off_thread(
                    move || ask(&bin, &input),
                    move |r| {
                        if !state.borrow_mut().answered(session) {
                            // asked about a recording that is over
                            again();
                            return;
                        }
                        if r.as_ref().is_err_and(|e| e == no_director()) {
                            note.set_label(no_director());
                        }
                        if let Some(s) = r.ok().and_then(|v| v["resumo"].as_str().map(str::to_string)).filter(|s| !s.is_empty()) {
                            summary.set_label(&s);
                        }
                        again();
                    },
                );
                return;
            }
            if level < Autonomy::Proposes {
                return;
            }
            let s2 = &mut *st;
            let Some((before, now, _at)) = next_judgement(&s2.lines, &mut s2.judged, s2.last_chapter) else { return };
            st.busy = true;
            let (session, recording) = (st.session, st.target());
            drop(st);
            let (state, allow_marks, note, autonomy, again) = (state.clone(), allow_marks.clone(), note.clone(), autonomy.clone(), again.clone());
            let (proposal_row, done_row, add_history) = (proposal_row.clone(), done_row.clone(), add_history.clone());
            off_thread(
                move || ask(&bin, &json!({"antes": before, "agora": now})),
                move |r| {
                    if !state.borrow_mut().answered(session) {
                        // asked about a recording that is over: its answer is not this one's
                        again();
                        return;
                    }
                    let v = match r {
                        Ok(v) => v,
                        Err(e) if e == no_director() => {
                            note.set_label(&e);
                            return;
                        }
                        Err(e) => {
                            note.set_label(&trf("The local model did not answer: {why}", &[("why", e)]));
                            return;
                        }
                    };
                    note.set_label("");
                    let (Some(true), Some(at), Some(title)) = (v["novo"].as_bool(), v["at_s"].as_f64(), v["titulo"].as_str().map(str::to_string))
                    else {
                        again();
                        return;
                    };
                    state.borrow_mut().last_chapter = at;
                    if autonomy.get() == Autonomy::Acts && allow_marks.is_active() {
                        let (done_row, add_history, t2, title) = (done_row.clone(), add_history.clone(), title.clone(), title.clone());
                        let (r1, r2) = (recording.clone(), recording);
                        off_thread(
                            move || call_engine("record.mark", for_recording(json!({"label": t2, "at_s": at}), &r1)),
                            move |r| match r {
                                Ok(_) => {
                                    done_row(at, title.clone(), r2);
                                    add_history(trf("Marked alone at {time}: {title}", &[("time", clock(at)), ("title", title)]));
                                }
                                Err(e) => add_history(e),
                            },
                        );
                    } else {
                        add_history(trf("Proposed: {title} ({time})", &[("title", title.clone()), ("time", clock(at))]));
                        proposal_row(at, title, recording);
                    }
                    again();
                },
            );
        });
        *pump.borrow_mut() = Some(f);
    }
    // what the captions hear during a recording
    {
        let (state, pump, proposals, no_proposal) = (state.clone(), pump.clone(), proposals.clone(), no_proposal.clone());
        let (done, no_done) = (done.clone(), no_done.clone());
        crate::captions::on_line(move |id, recording, at, text| {
            {
                let mut st = state.borrow_mut();
                // a new recording starts a new session (the line says which one it was heard in); a late line of one
                // that ended goes nowhere
                let session = st.session;
                if !st.see_line(id, recording) {
                    return;
                }
                if st.session != session {
                    // a new recording: the old one's proposals and chapters go (the engine would refuse them anyway)
                    clear(&proposals, &no_proposal);
                    clear(&done, &no_done);
                }
                st.lines.push((at, text.to_string()));
            }
            let p = pump.borrow().clone();
            if let Some(p) = p {
                p();
            }
        });
    }
    // the captions' state, as it changes
    {
        let (state, proposals, no_proposal) = (state.clone(), proposals.clone(), no_proposal.clone());
        let (done, no_done) = (done.clone(), no_done.clone());
        let reading = Rc::new(Cell::new(false));
        glib::timeout_add_seconds_local(2, move || {
            // only while the captions listen or proposals wait (otherwise there is nothing to keep up to date)
            if !crate::captions::listening() && proposals.first_child().is_none() {
                return glib::ControlFlow::Continue;
            }
            if reading.replace(true) {
                return glib::ControlFlow::Continue;
            }
            let (state, proposals, no_proposal, reading) = (state.clone(), proposals.clone(), no_proposal.clone(), reading.clone());
            let (done, no_done) = (done.clone(), no_done.clone());
            off_thread(
                || {
                    call_engine("record.status", json!({}))
                        .ok()
                        .map(|v| (v["recording"] == json!(true)).then(|| PathBuf::from(v["path"].as_str().unwrap_or_default())))
                },
                move |r| {
                    reading.set(false);
                    let Some(now) = r else { return };
                    let mut st = state.borrow_mut();
                    if now.is_some() && st.see(now) {
                        // a new recording: the old one's proposals and chapters go (the engine would refuse them anyway)
                        clear(&proposals, &no_proposal);
                        clear(&done, &no_done);
                    }
                },
            );
            glib::ControlFlow::Continue
        });
    }
    {
        let cap_state = cap_state.clone();
        glib::timeout_add_seconds_local(1, move || {
            let on = crate::captions::listening();
            cap_state.set_label(if on {
                tr("Captions are on: the Director hears what is said (on this computer).")
            } else {
                tr("Captions are off: the Director listens through them. Turn them on on the Captions page.")
            });
            glib::ControlFlow::Continue
        });
    }
    root
}

#[cfg(test)]
mod tests {
    use super::*;

    fn lines(at: &[f64]) -> Vec<(f64, String)> {
        at.iter().map(|t| (*t, format!("fala {t}"))).collect()
    }

    /// A kalango-agente without the `diretor` command (KalangoOS's main one, an older one) answers nothing the Director
    /// can read: the page says what it needs, never a parser's error ("EOF while parsing…"). One that answers like the
    /// command is read.
    #[test]
    fn a_kalango_agente_without_the_director_is_said_plainly() {
        use std::os::unix::fs::PermissionsExt;
        let dir = std::env::temp_dir().join(format!("kalango-cast-director-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let stand_in = |name: &str, body: &str| {
            let p = dir.join(name);
            std::fs::write(&p, format!("#!/bin/sh\ncat > /dev/null\n{body}\n")).unwrap();
            std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o700)).unwrap();
            p
        };
        let q = json!({"antes": [], "agora": [{"at_s": 1.0, "texto": "oi"}]});
        let questions = dir.join("perguntas");
        for bin in
            [PathBuf::from("/bin/true"), PathBuf::from("/bin/false"), stand_in("texto", "echo Olá, sou um agente"), stand_in("lista", "echo '[1]'")]
        {
            assert_eq!(ask_in(&questions, &bin, &q), Err(no_director().to_string()), "{}", bin.display());
        }
        let real = stand_in("diretor", "echo '{\"novo\": false}'");
        assert_eq!(ask_in(&questions, &real, &q), Ok(json!({"novo": false})));
        assert_eq!(std::fs::read_dir(&questions).unwrap().count(), 0, "no question left behind");
        assert!(!no_director().contains("EOF"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn each_line_is_judged_once_with_the_next_and_the_minute_before() {
        let l = lines(&[0.0, 4.0]);
        assert!(next_window(&l, -1.0).is_none(), "the lines after it have not come yet");
        let l = lines(&(0..30).map(|i| i as f64 * 4.0).collect::<Vec<_>>());
        let (before, now, at) = next_window(&l, -1.0).unwrap();
        assert!(before.is_empty(), "the first line has nothing before it");
        assert_eq!((now.len(), at), (3, 0.0));
        let (before, now, at) = next_window(&l, 64.0).unwrap();
        assert_eq!(at, 68.0, "the next line after the one judged");
        assert_eq!((now[0]["at_s"].clone(), now[2]["at_s"].clone()), (json!(68.0), json!(76.0)));
        assert_eq!(before.first().unwrap()["at_s"], 8.0, "the minute before");
        assert_eq!(before.last().unwrap()["at_s"], 64.0);
        assert!(next_window(&l, 108.0).is_none(), "the last lines wait for two after them");
    }

    fn texts(w: &gtk::Widget, out: &mut Vec<String>) {
        if let Some(l) = w.downcast_ref::<gtk::Label>() {
            out.push(l.text().to_string());
        }
        let mut c = w.first_child();
        while let Some(x) = c {
            texts(&x, out);
            c = x.next_sibling();
        }
    }

    /// The whole page with the real local model: speech about a garden, then about bread, comes as the captions would
    /// send it (4 s pieces); the Director proposes one chapter, where the bread starts, and nothing during the garden.
    #[test]
    #[ignore = "needs a display and the real local model: DISPLAY, KALANGO_AGENTE and KALANGO_LLAMA_SERVER"]
    fn the_page_proposes_a_chapter_where_the_subject_changes() {
        gtk::init().expect("a display");
        let page = page();
        let falas = [
            "Oi pessoal, bem-vindos a mais um vídeo",
            "hoje eu vou mostrar como montar uma horta",
            "pequena na varanda de casa",
            "primeiro escolha vasos com furos no fundo",
            "para a água escorrer bem",
            "a terra precisa ser leve",
            "misture com um pouco de areia",
            "manjericão e cebolinha são os mais fáceis",
            "regue de manhã cedo, nunca no sol forte",
            "agora mudando de assunto, vamos falar",
            "da receita de pão caseiro",
            "você vai precisar de farinha, fermento, água e sal",
            "misture tudo e sove a massa por dez minutos",
            "deixe a massa descansar por uma hora",
        ];
        for (i, f) in falas.iter().enumerate() {
            crate::captions::tell("1-1", Path::new("/v/aula.mp4"), i as f64 * 4.0, f);
        }
        let prefix = tr("New subject at {time}: {title}").split("{time}").next().unwrap().to_string();
        let ctx = glib::MainContext::default();
        let t0 = Instant::now();
        let mut found: Vec<String> = Vec::new();
        while t0.elapsed() < Duration::from_secs(120) {
            ctx.iteration(false);
            std::thread::sleep(Duration::from_millis(5));
            let mut all = Vec::new();
            texts(page.upcast_ref(), &mut all);
            found = all.into_iter().filter(|t| t.starts_with(&prefix)).collect();
            if !found.is_empty() && t0.elapsed() > Duration::from_secs(20) {
                break;
            }
        }
        eprintln!("proposals: {found:?}");
        let mut all = Vec::new();
        texts(page.upcast_ref(), &mut all);
        eprintln!("page: {:?}", all.iter().filter(|t| t.contains("modelo") || t.contains("model") || t.contains(':')).collect::<Vec<_>>());
        assert_eq!(found.len(), 1, "one chapter: {found:?}");
        assert!(found[0].contains("0:36"), "where the bread starts: {found:?}");
        assert!(found[0].to_lowercase().contains("pão") || found[0].to_lowercase().contains("receita"), "{found:?}");
    }

    /// A new recording while the model is still thinking about the old one: the session changes at once, the old
    /// answer is dropped when it comes (no chapter of A in B), and no second question goes out meanwhile.
    #[test]
    fn a_new_recording_while_the_model_thinks_drops_the_old_answer() {
        let mut st = State::new();
        assert!(st.see(Some(PathBuf::from("/v/a.mp4"))));
        st.lines = lines(&[0.0, 4.0, 8.0]);
        st.busy = true;
        let asked = st.session;
        assert!(st.see(Some(PathBuf::from("/v/b.mp4"))), "a new recording is seen while the model is busy");
        assert!(st.lines.is_empty() && st.last_chapter == f64::NEG_INFINITY, "the old session's lines and cooldown go");
        assert!(st.busy, "the question to the model is still out: no second one meanwhile");
        assert!(!st.answered(asked), "the answer about A does not count for B");
        assert!(!st.busy, "the next question may go");
        let now = st.session;
        st.busy = true;
        assert!(st.answered(now), "an answer about this recording counts");
        assert!(!st.see(Some(PathBuf::from("/v/b.mp4"))), "the same recording is the same session");
    }

    /// A late caption line of a recording that ended is dropped, never a new session; a line of a new one starts its own.
    #[test]
    fn a_late_line_of_an_ended_recording_is_dropped() {
        let mut st = State::new();
        assert!(st.see_line("a", Path::new("/v/a.mp4")));
        st.lines = lines(&[0.0]);
        assert!(st.see_line("b", Path::new("/v/b.mp4")), "a new recording");
        let session = st.session;
        st.lines = lines(&[0.0, 4.0]);
        assert!(!st.see_line("a", Path::new("/v/a.mp4")), "a late line of A");
        assert_eq!((st.session, st.lines.len()), (session, 2), "B's session goes on");
        // the same file name, a new recording (another identity): its own session
        assert!(st.see_line("a2", Path::new("/v/a.mp4")));
        assert_ne!(st.session, session);
    }

    /// A mark carries the recording it is meant for (the engine refuses it if that one is over).
    #[test]
    fn a_mark_names_its_recording() {
        let v = for_recording(json!({"label": "pão", "at_s": 36.0}), &Some((PathBuf::from("/v/a.mp4"), Some(77))));
        assert_eq!(v["origin_ns"], 77, "and its start");
        let mut st = State::new();
        assert!(st.see_line("5-900", Path::new("/v/a.mp4")));
        assert_eq!(st.target(), Some((PathBuf::from("/v/a.mp4"), Some(900))), "the start comes from the captions' identity");
        assert_eq!(v["path"], "/v/a.mp4");
        assert!(for_recording(json!({"at_s": 1.0}), &None).get("path").is_none());
    }

    #[test]
    fn the_model_is_asked_only_about_lines_worth_it() {
        let l: Vec<(f64, String)> = (0..30).map(|i| (i as f64 * 4.0, format!("fala {i}"))).collect();
        let mut judged = -1.0;
        // the first line has nothing before it: the next one is the first asked about
        let (_, _, at) = next_judgement(&l, &mut judged, f64::NEG_INFINITY).unwrap();
        assert_eq!(at, 4.0);
        // a chapter at 36 s: nothing is asked about until 45 s after it
        let mut judged = 36.0;
        let (_, _, at) = next_judgement(&l, &mut judged, 36.0).unwrap();
        assert_eq!(at, 84.0, "the first line 45 s after the chapter");
        assert!(undone(&json!({"removed": true})));
        assert!(!undone(&json!({"removed": false})));
    }

    #[test]
    fn one_subject_is_one_chapter() {
        assert!(in_cooldown(60.0, 36.0), "24 s after a chapter: the same one");
        assert!(!in_cooldown(90.0, 36.0));
        assert!(!in_cooldown(0.0, f64::NEG_INFINITY), "the first chapter");
    }

    #[test]
    fn autonomy_is_ordered() {
        assert!(Autonomy::Manual < Autonomy::Watches && Autonomy::Watches < Autonomy::Proposes && Autonomy::Proposes < Autonomy::Acts);
    }
}
