//! "Search or ask the Director" (the toolbar's box, Ctrl+K): what is typed becomes one of the things this app already does,
//! from a closed list made anew each time (the pages, the scenes, the marker, the clip, the mute…). Words decide first,
//! always the same way; only what they do not settle goes, if the person presses Enter, to the local model, which can
//! answer one entry of that list or none, and what it picked waits for another press.
//!
//! Starting or stopping a recording or a live is not in the list: whoever asks is told where to do it. A switch of scene
//! or a mute while recording needs the Director's permission for it (its page) and the person's approval, bound to the
//! recording and the scene it was asked for, like the Director's own proposals.

use std::cell::{Cell, RefCell};
use std::rc::Rc;

use cast_core::{tr, trf};
use gtk::glib;
use gtk::prelude::*;
use serde_json::{json, Value};

use crate::director::{words, SceneAsk};
use crate::studio::Section;
use crate::ui::widgets::{hbox, icon, label, vbox};

/// One thing that can be asked.
#[derive(Clone, Debug, PartialEq)]
pub enum Act {
    Page(Section),
    /// Put this scene of the recording on the air.
    Scene(SceneAsk),
    /// Pick this scene for the next recording: its place and name.
    PickScene(usize, String),
    /// Mute or unmute the recording's microphone (or the computer's sound): in which recording.
    Mute {
        recording: u64,
        mic: bool,
        on: bool,
    },
    /// The microphone of the next recording.
    Mic(bool),
    Mark,
    Clip,
    Pause,
    /// Resume the paused recording.
    Resume,
    /// Every screen covered in what is recorded, or not any more.
    Hide(bool),
    Folder,
}

/// What the Director must be allowed to deal with, for an act that also asks for approval.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Permission {
    Scenes,
    Mutes,
}

impl Act {
    pub fn permission(&self) -> Option<Permission> {
        match self {
            Act::Scene(_) => Some(Permission::Scenes),
            Act::Mute { .. } => Some(Permission::Mutes),
            _ => None,
        }
    }

    /// Its name for the local model (the same whatever the person's language).
    fn id(&self) -> String {
        match self {
            Act::Page(s) => format!("pagina-{}", s.key()),
            Act::Scene(a) => format!("cena-{}", a.place),
            Act::PickScene(i, _) => format!("cena-{i}"),
            Act::Mute { mic: true, on: true, .. } | Act::Mic(false) => "mudo-mic".into(),
            Act::Mute { mic: true, on: false, .. } | Act::Mic(true) => "som-mic".into(),
            Act::Mute { mic: false, on: true, .. } => "mudo-computador".into(),
            Act::Mute { mic: false, on: false, .. } => "som-computador".into(),
            Act::Mark => "marcar".into(),
            Act::Clip => "clipe".into(),
            Act::Pause => "pausar".into(),
            Act::Resume => "retomar".into(),
            Act::Hide(true) => "esconder-telas".into(),
            Act::Hide(false) => "mostrar-telas".into(),
            Act::Folder => "pasta".into(),
        }
    }

    /// What it does, in words.
    pub fn title(&self) -> String {
        match self {
            Act::Page(s) => trf("Open {page}", &[("page", s.title().to_string())]),
            Act::Scene(a) => trf("Switch to “{scene}”", &[("scene", a.name.clone())]),
            Act::PickScene(_, n) => trf("Pick the scene “{scene}”", &[("scene", n.clone())]),
            Act::Mute { mic: true, on: true, .. } => tr("Mute the microphone").into(),
            Act::Mute { mic: true, on: false, .. } => tr("Unmute the microphone").into(),
            Act::Mute { mic: false, on: true, .. } => tr("Mute the computer's sound").into(),
            Act::Mute { mic: false, on: false, .. } => tr("Unmute the computer's sound").into(),
            Act::Mic(true) => tr("Record the microphone").into(),
            Act::Mic(false) => tr("Do not record the microphone").into(),
            Act::Mark => tr("Mark this moment").into(),
            Act::Clip => tr("Save the last minutes as a clip").into(),
            Act::Pause => tr("Pause the recording").into(),
            Act::Resume => tr("Resume the recording").into(),
            Act::Hide(true) => tr("Hide the screens in what is recorded").into(),
            Act::Hide(false) => tr("Show the screens again").into(),
            Act::Folder => tr("Open the recordings' folder").into(),
        }
    }

    fn icon(&self) -> &'static str {
        match self {
            Act::Page(_) => "window",
            Act::Scene(_) | Act::PickScene(..) => "layers",
            Act::Mute { mic: true, .. } | Act::Mic(_) => "mic",
            Act::Mute { mic: false, .. } => "volume",
            Act::Mark => "flag",
            Act::Clip => "lightning",
            Act::Pause => "pause",
            Act::Resume => "play",
            Act::Hide(true) => "eyeoff",
            Act::Hide(false) => "eye",
            Act::Folder => "folder",
        }
    }
}

/// Does an act: what to say of it, or why it was not done.
pub type RunAct = dyn Fn(&Act) -> Result<String, String>;
/// Why an act is not there now ([`Hooks::why_not`]).
pub type WhyNot = dyn Fn(&Act) -> Option<String>;

/// The app's way to what can be done (it sets it).
pub struct Hooks {
    /// What can be done now.
    pub acts: Box<dyn Fn() -> Vec<Act>>,
    /// Why an act that is not among [`Hooks::acts`] cannot be done now (None: nothing to say of it).
    pub why_not: Box<WhyNot>,
    /// Does it, if it still is what it was; what to say of it, or why not.
    pub run: Box<RunAct>,
}

thread_local! {
    static HOOKS: RefCell<Option<Rc<Hooks>>> = const { RefCell::new(None) };
}

pub fn set_hooks(h: Hooks) {
    HOOKS.with(|s| *s.borrow_mut() = Some(Rc::new(h)));
}

fn hooks() -> Option<Rc<Hooks>> {
    HOOKS.with(|s| s.borrow().clone())
}

/// What a request comes to.
#[derive(Clone, Debug, PartialEq)]
pub enum Found {
    /// These acts, the likeliest first (none: not understood).
    Acts(Vec<Act>),
    /// Starting or stopping a recording or a live: never done from here.
    Never,
    /// Something NOT to be done: nothing is.
    Not,
}

const MAX_ROWS: usize = 7;

const NOT: &[&str] = &["nao", "nunca", "never", "don", "dont", "not"];
/// (the verbs as they are said in an order, in Portuguese and English, with no accents)
const START_STOP: &[&str] = &[
    "comeca",
    "comecar",
    "comece",
    "inicia",
    "iniciar",
    "inicie",
    "start",
    "begin",
    "entra",
    "entrar",
    "entre",
    "vai",
    "vamos",
    "ir",
    "go",
    "liga",
    "ligar",
    "ligue",
    "coloca",
    "bota",
    "para",
    "parar",
    "pare",
    "stop",
    "encerra",
    "encerrar",
    "encerre",
    "termina",
    "terminar",
    "finaliza",
    "finalizar",
    "end",
    "finish",
    "desliga",
    "desligar",
    "continua",
    "retoma",
    "retomar",
    "resume",
];
const RECORD: &[&str] = &["grava", "gravar", "grave", "gravando", "gravacao", "record", "recording"];
const LIVE: &[&str] = &["live", "vivo", "transmissao", "transmitir", "transmite", "transmita", "stream", "streaming", "broadcast"];
const FIRST: &[&str] = &["grava", "gravar", "grave", "record", "transmite", "transmitir", "transmita", "stream"];
const CLIP: &[&str] = &["clipe", "clipes", "clip", "replay", "ultimos", "ultimas", "last"];
const SAVE: &[&str] = &["salva", "salvar", "salve", "save", "guarda", "guardar", "guarde", "faz", "grava", "gravar", "cria"];
const MARK: &[&str] = &["marca", "marcar", "marque", "mark", "anota"];
const PAUSE: &[&str] = &["pausa", "pausar", "pause"];
/// (going on with a paused recording: no start, so never taken for one)
const RESUME: &[&str] =
    &["continua", "continuar", "continue", "retoma", "retomar", "retome", "resume", "despausa", "despausar", "despause", "unpause"];
const HIDE: &[&str] = &["esconde", "esconder", "esconda", "oculta", "ocultar", "oculte", "hide", "cobre", "cobrir"];
const SHOW: &[&str] = &["mostra", "mostrar", "mostre", "show", "descobre", "descobrir"];
const SCREENS: &[&str] = &["tela", "telas", "janela", "janelas", "senha", "senhas", "tudo", "screen", "screens", "window", "windows", "passwords"];
const MUTE: &[&str] =
    &["muta", "mutar", "mute", "mudo", "silencia", "silenciar", "silencie", "cala", "calar", "desliga", "desligar", "desligue", "corta", "fecha"];
const UNMUTE: &[&str] = &[
    "desmuta", "desmutar", "desmute", "unmute", "reativa", "reativar", "religa", "religar", "liga", "ligar", "ligue", "ativa", "ativar", "abre",
    "abrir",
];
const MIC: &[&str] = &["microfone", "mic", "micro", "microphone", "voz"];
const SOUND: &[&str] = &["som", "sound", "audio", "computador", "computer", "sistema"];
/// What comes before a scene's name, and the words between.
const CUES: &[&str] = &[
    "corta", "cortar", "corte", "troca", "trocar", "troque", "muda", "mudar", "mude", "vai", "vamos", "mostra", "mostrar", "mostre", "switch", "cut",
    "go", "show", "coloca", "bota", "pra", "para", "pro", "to", "a", "o", "as", "os", "the", "cena", "scene", "na", "no", "da", "do", "de",
];

/// What `text` asks for, of the `acts` there are: the same words always the same way.
pub fn understand(text: &str, acts: &[Act]) -> Found {
    let w = words(text);
    let has = |list: &[&str]| w.iter().any(|x| list.contains(&x.as_str()));
    let first = |list: &[&str]| w.first().is_some_and(|x| list.contains(&x.as_str()));
    if w.is_empty() {
        return Found::Acts(Vec::new());
    }
    if has(NOT) && !acts.iter().any(|a| names_it(a, &w)) {
        return Found::Not;
    }
    let scenes: Vec<(&Act, &str)> = acts
        .iter()
        .filter_map(|a| match a {
            Act::Scene(s) => Some((a, s.name.as_str())),
            Act::PickScene(_, n) => Some((a, n.as_str())),
            _ => None,
        })
        .collect();
    let scene_names: Vec<String> = scenes.iter().map(|(_, n)| n.to_string()).collect();
    // a scene by its whole name, after a cue ("corta para ao vivo", with a scene called so)
    let scene = crate::director::scene_asked(text, &scene_names).map(|i| scenes[i].0);
    let names = has(RECORD) || has(LIVE);
    // "continuar a gravação" while it is paused: its resume, not a start
    let resume = has(RESUME) && !has(LIVE) && acts.contains(&Act::Resume);
    // (going on with the live is the live's too: never from here)
    if scene.is_none() && names && !has(CLIP) && !has(PAUSE) && !resume && (has(START_STOP) || first(FIRST) || (has(LIVE) && has(RESUME))) {
        return Found::Never;
    }
    let mut out: Vec<Act> = Vec::new();
    let mut add = |f: &dyn Fn(&Act) -> bool| {
        for a in acts.iter().filter(|a| f(a)) {
            if !out.contains(a) {
                out.push(a.clone());
            }
        }
    };
    // what is called just that, or a scene asked by name, before anything else
    add(&|a| words(&a.title()) == w || Some(a) == scene);
    if has(SAVE) && has(CLIP) || w == ["clipe"] || w == ["clip"] {
        add(&|a| *a == Act::Clip);
    }
    if first(MARK) {
        add(&|a| *a == Act::Mark);
    }
    if first(PAUSE) {
        add(&|a| *a == Act::Pause);
    }
    if resume {
        add(&|a| *a == Act::Resume);
    }
    if first(HIDE) && (has(SCREENS) || w.len() == 1) {
        add(&|a| *a == Act::Hide(true));
    }
    if first(SHOW) && has(SCREENS) {
        add(&|a| *a == Act::Hide(false));
    }
    // "muta o microfone", "muta", "desmuta o som"
    let quiet = |a: &Act| match a {
        Act::Mute { mic, on, .. } => Some((*mic, *on)),
        Act::Mic(on) => Some((true, !on)),
        _ => None,
    };
    let (mic, sound) = (has(MIC), has(SOUND));
    if has(UNMUTE) && (mic || sound || first(&["desmuta", "desmute", "unmute"])) {
        add(&|a| quiet(a).is_some_and(|(m, on)| !on && (m != sound || mic && m)));
    } else if has(MUTE) && (mic || sound || first(&["muta", "mutar", "mute", "mudo", "silencia"])) {
        add(&|a| quiet(a).is_some_and(|(m, on)| on && (m != sound || mic && m)));
    }
    // a scene by some of its words, after a cue
    if scene.is_none() && first(CUES) {
        let rest: Vec<&String> = w.iter().skip_while(|x| CUES.contains(&x.as_str())).collect();
        if !rest.is_empty() {
            add(&|a| scenes.iter().any(|(s, n)| *s == a && rest.iter().all(|r| words(n).contains(r))));
        }
    }
    // a search: every word typed starts a word of what it does
    add(&|a| names_it(a, &w));
    out.truncate(MAX_ROWS);
    Found::Acts(out)
}

/// The words that can ask for `a` (its title's, and how it is said): what the local model's pick is checked against.
fn vocabulary(a: &Act) -> Vec<String> {
    let mut v = words(&a.title());
    v.extend(a.id().split('-').map(str::to_string));
    let more: &[&[&str]] = match a {
        Act::Page(_) => &[&["abre", "abrir", "abra", "open", "pagina", "page", "ver", "vai", "ir", "go"]],
        Act::Scene(_) | Act::PickScene(..) => &[CUES, &["cena", "cenas", "scene", "scenes", "escolhe", "escolher", "pick"]],
        Act::Mute { .. } | Act::Mic(_) => &[MUTE, UNMUTE, MIC, SOUND, &["silencio", "quieto", "quiet", "barulho"]],
        Act::Mark => &[MARK, &["momento", "capitulo", "capitulos", "marcador", "marcadores", "chapter", "moment", "bandeira", "flag"]],
        Act::Clip => &[CLIP, SAVE, &["video", "momento", "moment", "minutos", "minutes", "lance", "jogada"]],
        Act::Pause => &[PAUSE, &["espera", "esperar", "segura", "hold", "wait"]],
        Act::Resume => &[RESUME, PAUSE],
        Act::Hide(_) => &[HIDE, SHOW, SCREENS, &["privacidade", "privacy", "privado", "private"]],
        Act::Folder => &[&["pasta", "pastas", "folder", "arquivo", "arquivos", "files", "gravacoes", "recordings", "abre", "abrir", "open"]],
    };
    v.extend(more.iter().flat_map(|l| l.iter().map(|x| x.to_string())));
    v
}

/// Whether one word typed is one of `a`'s (the same, or the same start of at least four letters: "silencia" and
/// "silenciar"). The local model picks one of the list for anything, letters at random too (T55): below this, what it
/// picked is not offered.
fn plausible(w: &[String], a: &Act) -> bool {
    // (the small words between, "pra", "de", "this"…, say nothing of what is asked)
    let counts = |x: &&String| x.chars().count() >= 3 && !FILLER.contains(&x.as_str());
    let v: Vec<String> = vocabulary(a).into_iter().filter(|y| counts(&y)).collect();
    let alike = |x: &str, y: &str| x == y || x.chars().zip(y.chars()).take_while(|(p, q)| p == q).count() >= 4;
    w.iter().filter(counts).any(|x| v.iter().any(|y| alike(x, y)))
}

/// Words that ask for nothing by themselves.
const FILLER: &[&str] = &[
    "pra", "para", "pro", "the", "uma", "um", "uns", "umas", "isso", "isto", "esse", "essa", "este", "esta", "aqui", "agora", "this", "that", "now",
    "and", "com", "por", "que", "nos", "nas", "dos", "das", "aos",
];

/// Whether `text` has a word of any of `acts` (none: not understood, and nothing goes to the model).
fn understood_at_all(text: &str, acts: &[Act]) -> bool {
    let w = words(text);
    acts.iter().any(|a| plausible(&w, a))
}

/// The acts a request may name whatever the moment: they come and go with a recording, its pause and its replay buffer.
const MOMENTARY: [Act; 4] = [Act::Mark, Act::Clip, Act::Pause, Act::Resume];

/// One of [`MOMENTARY`] the words name that is not there now (B08: "salvar replay" with no buffer, or "marca isso" with
/// nothing recording, was "not understood"): its reason is said instead.
fn named_but_absent(text: &str, acts: &[Act]) -> Option<Act> {
    let w = words(text);
    MOMENTARY.into_iter().filter(|a| !acts.contains(a)).find(|a| plausible(&w, a))
}

/// What is said of something not understood: nothing is offered.
fn not_understood() -> &'static str {
    tr("Not understood: nothing is done. Try other words, such as “mark this moment” or a scene's name.")
}

/// Whether every word of `w` starts a word of what `a` does (its page's or scene's name counts).
fn names_it(a: &Act, w: &[String]) -> bool {
    let title = words(&a.title());
    w.iter().all(|x| title.iter().any(|t| t.starts_with(x.as_str())))
}

/// The question for the local model: what was typed, and the list it may pick from.
fn question(text: &str, acts: &[Act]) -> Value {
    let list: Vec<Value> = acts.iter().map(|a| json!({"id": a.id(), "descricao": a.title()})).collect();
    json!({"tarefa": "acao", "pedido": text.chars().take(200).collect::<String>(), "acoes": list})
}

/// The act the local model picked: one of `acts`, or none.
fn picked(answer: &Value, acts: &[Act]) -> Option<Act> {
    let id = answer["id"].as_str().filter(|i| !i.is_empty())?;
    acts.iter().find(|a| a.id() == id).cloned()
}

/// [`picked`], kept only when what was typed has a word of it (the model's pick alone is too little to go on).
fn picked_for(text: &str, answer: &Value, acts: &[Act]) -> Option<Act> {
    picked(answer, acts).filter(|a| plausible(&words(text), a))
}

/// What is said of a request never done from here.
fn never() -> &'static str {
    tr("Starting or stopping a recording or a live is always yours: the Record button (Ctrl+Shift+R) or the Streaming page (Ctrl+Shift+L).")
}

/// Whether the Director may deal with it now.
fn allowed(p: Permission) -> bool {
    let a = crate::director::allowed();
    match p {
        Permission::Scenes => a.scenes,
        Permission::Mutes => a.mutes,
    }
}

/// What a press of an act comes to.
#[derive(Debug, PartialEq)]
enum Step {
    /// Done at once.
    Run,
    /// The person approves it first.
    Approve,
    /// The Director may not: said, with the way to its page.
    Refuse(&'static str),
}

fn step(act: &Act, allowed: impl Fn(Permission) -> bool) -> Step {
    match act.permission() {
        None => Step::Run,
        Some(p) if allowed(p) => Step::Approve,
        Some(Permission::Scenes) => Step::Refuse(tr("The Director may not switch scenes: allow “Switch scene” on its page first.")),
        Some(Permission::Mutes) => Step::Refuse(tr("The Director may not mute: allow “Mute and unmute” on its page first.")),
    }
}

/// Of the acts found, those offered (the ones the Director may deal with now) and why the others are not (the first's).
fn offered(found: Vec<Act>, allowed: impl Fn(Permission) -> bool) -> (Vec<Act>, Option<&'static str>) {
    let mut why = None;
    let can = found
        .into_iter()
        .filter(|a| match step(a, &allowed) {
            Step::Refuse(w) => {
                why.get_or_insert(w);
                false
            }
            _ => true,
        })
        .collect();
    (can, why)
}

/// The box and what it shows under it.
struct Asking {
    entry: gtk::Entry,
    pop: gtk::Popover,
    list: gtk::Box,
    acts: RefCell<Vec<Act>>,
    rows: RefCell<Vec<(Act, gtk::Button)>>,
    at: Cell<usize>,
    /// Waiting for the person's approval of this one.
    approving: RefCell<Option<Act>>,
    /// The question out to the local model (only the latest one's answer counts).
    asked: Cell<u64>,
    go: Rc<dyn Fn(Section)>,
}

/// Puts the search to work in its box: `entry`, inside `place`; Ctrl+K in `window`; `go` opens a page.
pub fn attach(window: &gtk::ApplicationWindow, place: &gtk::Box, entry: &gtk::Entry, go: Rc<dyn Fn(Section)>) {
    let pop = gtk::Popover::builder().autohide(false).has_arrow(false).position(gtk::PositionType::Bottom).css_classes(["ask-pop"]).build();
    pop.set_parent(place);
    let list = vbox(2);
    list.set_size_request(420, -1);
    pop.set_child(Some(&list));
    {
        let pop = pop.clone();
        place.connect_destroy(move |_| pop.unparent());
    }
    entry.set_sensitive(true);
    entry.set_tooltip_text(None);
    entry.set_max_length(200);
    let me = Rc::new(Asking {
        entry: entry.clone(),
        pop,
        list,
        acts: RefCell::default(),
        rows: RefCell::default(),
        at: Cell::new(0),
        approving: RefCell::default(),
        asked: Cell::new(0),
        go,
    });
    let keys = gtk::ShortcutController::new();
    keys.set_scope(gtk::ShortcutScope::Global);
    let e = entry.clone();
    let action = gtk::CallbackAction::new(move |_, _| {
        e.grab_focus();
        glib::Propagation::Stop
    });
    if let Some(t) = gtk::ShortcutTrigger::parse_string("<Control>k") {
        keys.add_shortcut(gtk::Shortcut::new(Some(t), Some(action)));
    }
    window.add_controller(keys);
    let m = me.clone();
    entry.connect_changed(move |_| m.typed());
    let m = me.clone();
    entry.connect_activate(move |_| m.enter());
    let nav = gtk::EventControllerKey::builder().propagation_phase(gtk::PropagationPhase::Capture).build();
    let m = me.clone();
    nav.connect_key_pressed(move |_, k, _, _| match k {
        gtk::gdk::Key::Down => m.move_by(1),
        gtk::gdk::Key::Up => m.move_by(-1),
        gtk::gdk::Key::Escape => {
            m.close();
            glib::Propagation::Stop
        }
        _ => glib::Propagation::Proceed,
    });
    entry.add_controller(nav);
    // the approval's buttons take the focus out of the box: Escape closes it from there too
    let out = gtk::EventControllerKey::new();
    let m = me.clone();
    out.connect_key_pressed(move |_, k, _, _| match k {
        gtk::gdk::Key::Escape => {
            m.close();
            glib::Propagation::Stop
        }
        _ => glib::Propagation::Proceed,
    });
    me.pop.add_controller(out);
    // the focus elsewhere (a click on the page): closed
    let m = Rc::downgrade(&me);
    window.connect_focus_widget_notify(move |w| {
        let Some(m) = m.upgrade().filter(|m| m.pop.is_visible()) else { return };
        let here = gtk::prelude::GtkWindowExt::focus(w)
            .is_some_and(|f| f.is_ancestor(&m.entry) || f.is_ancestor(&m.pop) || f == *m.entry.upcast_ref::<gtk::Widget>());
        if !here && m.approving.borrow().is_none() {
            m.close();
        }
    });
}

impl Asking {
    fn clear(&self) {
        while let Some(c) = self.list.first_child() {
            self.list.remove(&c);
        }
        self.rows.borrow_mut().clear();
        self.at.set(0);
        *self.approving.borrow_mut() = None;
    }

    fn close(&self) {
        self.asked.set(self.asked.get() + 1);
        self.clear();
        self.pop.popdown();
        if !self.entry.text().is_empty() {
            self.entry.set_text("");
        }
    }

    fn say(&self, text: &str) {
        let l = label(text, &["t12", "text2"]);
        l.set_wrap(true);
        l.set_max_width_chars(56);
        l.set_xalign(0.0);
        l.add_css_class("ask-say");
        self.list.append(&l);
    }

    fn open(&self) {
        if !self.pop.is_visible() {
            self.pop.popup();
        }
    }

    fn typed(self: &Rc<Self>) {
        self.asked.set(self.asked.get() + 1);
        self.clear();
        let text = self.entry.text();
        if text.trim().is_empty() {
            self.pop.popdown();
            return;
        }
        let acts = hooks().map(|h| (h.acts)()).unwrap_or_default();
        match understand(&text, &acts) {
            Found::Never => self.say(never()),
            Found::Not => self.say(tr("Nothing is done.")),
            Found::Acts(found) if found.is_empty() && !understood_at_all(&text, &acts) => {
                // named, but not there now: why (never a "not understood" for words that were)
                let why = named_but_absent(&text, &acts).and_then(|a| hooks().and_then(|h| (h.why_not)(&a)));
                self.say(why.as_deref().unwrap_or(not_understood()));
            }
            Found::Acts(found) if found.is_empty() => self.say(tr("Press Enter to ask the local model what this means.")),
            Found::Acts(found) => {
                // what the Director may not do now is not offered (T54: it was, and refused only once pressed): said,
                // with the way to its page
                let (can, why) = offered(found, allowed);
                can.into_iter().for_each(|a| self.row(a));
                if let Some(why) = why {
                    self.refused(why);
                }
            }
        }
        *self.acts.borrow_mut() = acts;
        self.light();
        self.open();
    }

    fn row(self: &Rc<Self>, act: Act) {
        let r = hbox(10);
        r.append(&icon(act.icon(), 14, &["text2"]));
        let t = label(&act.title(), &["t12"]);
        t.set_hexpand(true);
        t.set_xalign(0.0);
        t.set_ellipsize(gtk::pango::EllipsizeMode::End);
        r.append(&t);
        if act.permission().is_some() {
            r.append(&label(tr("asks for approval"), &["t11", "muted"]));
        }
        let b = gtk::Button::builder().child(&r).css_classes(["flat", "menuitem"]).build();
        b.set_widget_name(&format!("ask-{}", act.id()));
        let (m, a) = (Rc::downgrade(self), act.clone());
        b.connect_clicked(move |_| {
            if let Some(m) = m.upgrade() {
                m.press(&a, false);
            }
        });
        self.list.append(&b);
        self.rows.borrow_mut().push((act, b));
    }

    /// The row the keys are on, lit.
    fn light(&self) {
        for (i, (_, b)) in self.rows.borrow().iter().enumerate() {
            if i == self.at.get() {
                b.add_css_class("on");
            } else {
                b.remove_css_class("on");
            }
        }
    }

    fn move_by(&self, d: isize) -> glib::Propagation {
        let n = self.rows.borrow().len();
        if n == 0 {
            return glib::Propagation::Proceed;
        }
        self.at.set((self.at.get() as isize + d).rem_euclid(n as isize) as usize);
        self.light();
        glib::Propagation::Stop
    }

    fn enter(self: &Rc<Self>) {
        let it = self.rows.borrow().get(self.at.get()).map(|(a, _)| a.clone());
        if let Some(a) = it {
            self.press(&a, true);
            return;
        }
        let text = self.entry.text().to_string();
        let acts = self.acts.borrow().clone();
        if text.trim().is_empty() || understand(&text, &acts) != Found::Acts(Vec::new()) || !understood_at_all(&text, &acts) {
            return;
        }
        // the words did not settle it: the local model picks one of the list, or none
        let me = self.asked.get() + 1;
        self.asked.set(me);
        self.clear();
        self.say(tr("Asking the local model…"));
        self.open();
        let (tx, rx) = async_channel::bounded::<Result<Value, String>>(1);
        let q = question(&text, &acts);
        let _ = std::thread::Builder::new().name("cast-ask".into()).spawn(move || {
            let _ = tx.send_blocking(crate::director::ask_task(&q));
        });
        let m = self.clone();
        glib::spawn_future_local(async move {
            let Ok(r) = rx.recv().await else { return };
            // (something else was typed meanwhile, or it was closed)
            if m.asked.get() != me {
                return;
            }
            m.clear();
            match r.map(|v| picked_for(&text, &v, &acts)) {
                // (what the Director may not do is not offered, whoever picked it)
                Ok(Some(a)) if matches!(step(&a, allowed), Step::Refuse(_)) => {
                    if let Step::Refuse(why) = step(&a, allowed) {
                        m.refused(why);
                    }
                }
                Ok(Some(a)) => {
                    m.say(tr("The local model understood it as this; press it if that is it:"));
                    m.row(a);
                    m.light();
                }
                Ok(None) => m.say(not_understood()),
                Err(why) => m.say(&why),
            }
        });
    }

    /// An act's row is pressed (`key`: with Enter, which may still be down).
    fn press(self: &Rc<Self>, act: &Act, key: bool) {
        match step(act, allowed) {
            Step::Run => self.run(act, false),
            Step::Approve => self.approve(act, key),
            Step::Refuse(why) => {
                self.clear();
                self.refused(why);
            }
        }
    }

    /// Why the Director may not, and the way to its page.
    fn refused(self: &Rc<Self>, why: &str) {
        self.say(why);
        let b = gtk::Button::builder().label(tr("Open AI Director")).css_classes(["after-btn"]).halign(gtk::Align::End).build();
        let m = Rc::downgrade(self);
        b.connect_clicked(move |_| {
            if let Some(m) = m.upgrade() {
                m.close();
                (m.go)(Section::Director);
            }
        });
        self.list.append(&b);
    }

    /// The person approves it, or not: with a press of its own (the Enter that asked, held down, repeats: until it is let
    /// go, it approves nothing).
    fn approve(self: &Rc<Self>, act: &Act, key: bool) {
        self.clear();
        *self.approving.borrow_mut() = Some(act.clone());
        self.say(&trf("{what}?", &[("what", act.title())]));
        let buttons = hbox(8);
        buttons.set_halign(gtk::Align::End);
        let no = gtk::Button::builder().label(tr("Not now")).css_classes(["after-btn"]).build();
        let yes = gtk::Button::builder().label(tr("Approve")).css_classes(["after-btn", "primary"]).build();
        yes.set_widget_name("ask-approve");
        buttons.append(&no);
        buttons.append(&yes);
        self.list.append(&buttons);
        let (m, a) = (Rc::downgrade(self), act.clone());
        no.connect_clicked(move |_| {
            if let Some(m) = m.upgrade() {
                crate::director::add_to_history(trf("Not now: {what}", &[("what", a.title())]));
                m.close();
            }
        });
        let (m, a) = (Rc::downgrade(self), act.clone());
        yes.connect_clicked(move |_| {
            if let Some(m) = m.upgrade() {
                // (once: a second press finds nothing to approve)
                if m.approving.borrow_mut().take().as_ref() == Some(&a) {
                    m.run(&a, true);
                }
            }
        });
        let held = Rc::new(Cell::new(key));
        let keys = gtk::EventControllerKey::builder().propagation_phase(gtk::PropagationPhase::Capture).build();
        let h = held.clone();
        keys.connect_key_pressed(move |_, k, _, _| {
            let presses = matches!(k, gtk::gdk::Key::Return | gtk::gdk::Key::KP_Enter | gtk::gdk::Key::space);
            if h.get() && presses {
                glib::Propagation::Stop
            } else {
                glib::Propagation::Proceed
            }
        });
        keys.connect_key_released(move |_, _, _, _| held.set(false));
        yes.add_controller(keys);
        yes.grab_focus();
    }

    fn run(self: &Rc<Self>, act: &Act, approved: bool) {
        let done = match act {
            Act::Page(s) => {
                (self.go)(*s);
                Ok(String::new())
            }
            _ => hooks().map_or_else(|| Err(tr("The Studio is not there.").to_string()), |h| (h.run)(act)),
        };
        if approved {
            crate::director::add_to_history(match &done {
                Ok(_) => trf("{what} (asked and approved by you)", &[("what", act.title())]),
                Err(why) => trf("Not done: {what}: {why}", &[("what", act.title()), ("why", why.clone())]),
            });
        }
        match done {
            Ok(said) if said.is_empty() => self.close(),
            Ok(said) | Err(said) => {
                self.clear();
                self.say(&said);
                self.entry.grab_focus();
            }
        }
    }
}

pub const CSS: &str = r#"
popover.ask-pop .ask-say { padding: 8px 10px; }
popover.ask-pop button.menuitem.on { background: @k_select; }
"#;

#[cfg(test)]
mod tests {
    use super::*;

    fn scene(place: usize, name: &str) -> Act {
        Act::Scene(SceneAsk { recording: 3, place, name: name.into() })
    }

    /// What there is while recording three scenes.
    /// Words of an act that is not there now are not "not understood": the act is named, for its reason to be said.
    #[test]
    fn an_act_named_but_not_there_now_is_known() {
        let mut no_clip = recording();
        no_clip.retain(|a| *a != Act::Clip);
        assert_eq!(named_but_absent("salvar replay", &no_clip), Some(Act::Clip));
        assert_eq!(named_but_absent("salva os últimos 2 minutos", &no_clip), Some(Act::Clip));
        assert_eq!(named_but_absent("salvar replay", &recording()), None, "there: offered as usual");
        assert_eq!(named_but_absent("marca isso", &[Act::Folder]), Some(Act::Mark));
        assert_eq!(named_but_absent("pausa", &[Act::Folder]), Some(Act::Pause));
        assert_eq!(named_but_absent("asdf qwer", &[Act::Folder]), None);
        assert!(!understood_at_all("salvar replay", &no_clip), "what made it «not understood» before");
    }

    fn recording() -> Vec<Act> {
        let mut v: Vec<Act> = Section::RAIL.into_iter().chain([Section::Settings]).map(Act::Page).collect();
        v.extend([scene(0, "Só tela"), scene(1, "Câmera + tela"), scene(2, "Intervalo")]);
        v.extend([Act::Mute { recording: 3, mic: true, on: true }, Act::Mute { recording: 3, mic: false, on: true }]);
        v.extend([Act::Mark, Act::Clip, Act::Pause, Act::Hide(true), Act::Folder]);
        v
    }

    fn first(text: &str, acts: &[Act]) -> Option<Act> {
        match understand(text, acts) {
            Found::Acts(a) => a.first().cloned(),
            _ => None,
        }
    }

    #[test]
    fn the_same_words_always_ask_the_same_thing() {
        let acts = recording();
        let (mic, sound) = (Act::Mute { recording: 3, mic: true, on: true }, Act::Mute { recording: 3, mic: false, on: true });
        for (text, want) in [
            ("marca isso", Act::Mark),
            ("Marca esse momento aí", Act::Mark),
            ("mark this", Act::Mark),
            ("salva o último clipe", Act::Clip),
            ("salva os últimos 2 minutos", Act::Clip),
            ("save the last minutes", Act::Clip),
            ("grava um clipe", Act::Clip),
            ("clipe", Act::Clip),
            ("muta o microfone", mic.clone()),
            ("Silencia meu microfone, por favor", mic.clone()),
            ("desliga o mic", mic.clone()),
            ("muta", mic.clone()),
            ("mute the microphone", mic.clone()),
            ("muta o som", sound.clone()),
            ("silencia o som do computador", sound),
            ("pausa a gravação", Act::Pause),
            ("esconde as janelas privadas", Act::Hide(true)),
            ("esconde", Act::Hide(true)),
            ("corta pra intervalo", scene(2, "Intervalo")),
            ("troca para só tela", scene(0, "Só tela")),
            ("vamos para a câmera mais tela", scene(1, "Câmera + tela")),
            ("corta pra câmera", scene(1, "Câmera + tela")),
            ("interv", scene(2, "Intervalo")),
            ("abrir legendas", Act::Page(Section::Captions)),
        ] {
            // (what it does is written in the person's language: the page's name is Portuguese only there)
            if text == "abrir legendas" && Section::Captions.title() != "Legendas" {
                continue;
            }
            assert_eq!(first(text, &acts), Some(want), "{text}");
        }
        // "the screen" is in two scenes: both offered, none chosen
        let both = understand("corta pra tela", &acts);
        assert!(matches!(&both, Found::Acts(a) if a[..2] == [scene(0, "Só tela"), scene(1, "Câmera + tela")]), "{both:?}");
        // scenes with odd names: asked by them, nothing else
        let odd = [scene(0, "Ao vivo"), scene(1, "Som ambiente"), scene(2, "Tela sem câmera"), Act::Mute { recording: 3, mic: false, on: true }];
        assert_eq!(first("corta para ao vivo", &odd), Some(odd[0].clone()));
        assert_eq!(first("corta para som ambiente", &odd), Some(odd[1].clone()));
        assert_eq!(first("troca pra tela sem câmera", &odd), Some(odd[2].clone()));
        assert_eq!(understand("vai ao vivo", &odd), Found::Never);
        // a page by what it is called
        let p = Section::Performance;
        assert_eq!(first(&p.title().to_lowercase(), &acts), Some(Act::Page(p)));
    }

    /// Starting or stopping a recording or a live is in no list, and is told so whatever the words.
    #[test]
    fn a_recording_or_a_live_is_never_started_or_stopped_from_here() {
        let acts = recording();
        for text in [
            "começa a gravar",
            "comece a gravação",
            "inicia a transmissão",
            "grava",
            "gravar agora",
            "entra ao vivo",
            "vai ao vivo",
            "start recording",
            "go live",
            "start the stream",
            "para de gravar",
            "para a gravação",
            "encerra a live",
            "stop recording",
            "liga a transmissão",
            "começa a gravar e marca isso",
            "retoma a gravação",
        ] {
            assert_eq!(understand(text, &acts), Found::Never, "{text}");
        }
        for a in &acts {
            let d = format!("{a:?}").to_lowercase();
            assert!(!["start", "stop", "live", "resume"].iter().any(|w| d.contains(w)), "{d}");
        }
    }

    /// What is asked NOT to be done is not, nor taken to the model.
    #[test]
    fn what_is_not_to_be_done_is_not() {
        for text in ["não muta o microfone", "nao marca isso", "don't mute the mic", "nunca pausa"] {
            assert_eq!(understand(text, &recording()), Found::Not, "{text}");
        }
        assert_eq!(understand("", &recording()), Found::Acts(vec![]));
        assert_eq!(understand("qual a capital da França", &recording()), Found::Acts(vec![]), "for the model");
        // what cannot be done now is not offered
        assert_eq!(understand("marca isso", &[Act::Folder]), Found::Acts(vec![]));
    }

    /// A scene or a mute while recording takes the Director's permission, and then the person's approval; the rest is done.
    #[test]
    fn scenes_and_mutes_need_permission_and_approval() {
        for a in recording() {
            let gated = matches!(a, Act::Scene(_) | Act::Mute { .. });
            assert_eq!(step(&a, |_| true), if gated { Step::Approve } else { Step::Run }, "{a:?}");
            assert_eq!(matches!(step(&a, |_| false), Step::Refuse(_)), gated, "{a:?}");
        }
        assert!(matches!(step(&scene(0, "x"), |p| p == Permission::Mutes), Step::Refuse(_)), "one permission is not the other");
        assert_eq!(step(&Act::PickScene(0, "x".into()), |_| false), Step::Run, "picking for the next recording switches nothing");
    }

    /// The model can only answer something of the list it was given.
    #[test]
    fn the_model_picks_from_the_list_or_nothing() {
        let acts = recording();
        let q = question(&"x".repeat(999), &acts);
        assert_eq!(q["acoes"].as_array().unwrap().len(), acts.len());
        assert_eq!(q["pedido"].as_str().unwrap().len(), 200);
        let mut ids: Vec<&str> = q["acoes"].as_array().unwrap().iter().map(|a| a["id"].as_str().unwrap()).collect();
        assert!(ids.iter().all(|i| i.len() <= 40 && i.chars().all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')), "{ids:?}");
        ids.sort_unstable();
        ids.dedup();
        assert_eq!(ids.len(), acts.len(), "each its own");
        assert_eq!(picked(&json!({"id": "cena-1"}), &acts), Some(scene(1, "Câmera + tela")));
        for bad in [json!({"id": ""}), json!({"id": "gravar"}), json!({"id": "rm -rf"}), json!({"id": 3}), json!({})] {
            assert_eq!(picked(&bad, &acts), None, "{bad}");
        }
    }

    /// Paused, going on is offered (B09: "continuar" and "retomar" left only the local model, and "retomar a gravação"
    /// was taken for a start); not paused, the same words are still no start from here.
    #[test]
    fn a_paused_recording_is_resumed_from_here() {
        let mut paused: Vec<Act> = recording().into_iter().filter(|a| *a != Act::Pause).collect();
        paused.push(Act::Resume);
        for t in ["continuar", "retomar", "retomar a gravação", "continuar a gravação", "despausar", "resume recording"] {
            assert_eq!(first(t, &paused), Some(Act::Resume), "{t}");
        }
        assert_eq!(understand("retomar a gravação", &recording()), Found::Never, "not paused: no resume, and no start either");
        assert_eq!(understand("continuar a live", &paused), Found::Never, "the live is never from here");
        assert_eq!(Act::Resume.title(), tr("Resume the recording"));
    }

    /// What the Director may not do is not offered and then refused (B13): left out, with why said once.
    #[test]
    fn what_may_not_be_done_is_not_offered() {
        let found = vec![scene(2, "Intervalo"), Act::Mark, Act::Mute { recording: 3, mic: true, on: true }];
        let (can, why) = offered(found.clone(), |_| false);
        assert_eq!(can, vec![Act::Mark]);
        assert_eq!(why, Some(tr("The Director may not switch scenes: allow “Switch scene” on its page first.")));
        let (can, why) = offered(found.clone(), |p| p == Permission::Scenes);
        assert_eq!((can.len(), why), (2, Some(tr("The Director may not mute: allow “Mute and unmute” on its page first."))));
        assert_eq!(offered(found.clone(), |_| true), (found, None));
    }

    /// Letters at random are not understood (T55): nothing goes to the local model, and a pick of it that shares no word
    /// with what was typed is not offered.
    #[test]
    fn what_has_no_word_of_any_act_is_not_understood() {
        let acts = recording();
        for t in ["xkqzv", "asdkj qwpoe", "zzzz", "j", "o que é isso", "deixa de ser"] {
            assert!(!understood_at_all(t, &acts), "{t}");
        }
        for t in ["silencia aí", "salva esse momento em vídeo", "anota isso", "bora pro intervalo", "abre a pasta", "esconde"] {
            assert!(understood_at_all(t, &acts), "{t}");
        }
        let answer = |id: &str| json!({"gerado": true, "id": id});
        assert_eq!(picked_for("asdkj qwpoe", &answer("marcar"), &acts), None);
        assert_eq!(picked_for("anota isso aí", &answer("marcar"), &acts), Some(Act::Mark));
        assert_eq!(picked_for("silencia aí", &answer("mudo-mic"), &acts), Some(Act::Mute { recording: 3, mic: true, on: true }));
        assert_eq!(picked_for("salva esse lance", &answer("clipe"), &acts), Some(Act::Clip));
        // a pick of another act than the words name is not offered either
        assert_eq!(picked_for("abre a pasta", &answer("marcar"), &acts), None);
    }
}
