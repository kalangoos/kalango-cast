//! The "Diretor IA" page: while a recording runs with the captions on, the Director listens (through the captions) and
//! asks the local model (`kalango-agente diretor`, LFM3 on this computer) whether a new subject started; each one
//! becomes a chapter proposal at the moment it started. It marks chapters alone only in "Acts within limits" with
//! "Mark chapters" allowed, and then, with "Save clips" allowed, saves the replay buffer as a clip (the replay card's
//! own path); what it did can be undone (the chapter taken back, the clip put in the trash). With "Switch scene"
//! allowed, a scene of the recording named aloud after a cue ("troca para Só tela") becomes a proposal, and only the
//! person's approval switches it (through the Studio's own switch). A short summary of what happened is kept too; the
//! Studio's strip shows its level and the proposals waiting ([`on_state`]).
//!
//! It is off (Manual) until the person picks another level, and it never runs a kalango-agente that has not shown it
//! has the `diretor` command: one without it takes an unknown word as a request to the system's general agent (with
//! its tools), so the command is looked for in the program's file, never by running it ([`answers_director`]).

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

use crate::planned::{caps, empty_panel, header, page_root, wrap};
use crate::ui::widgets::{hbox, label, line_height, vbox};

/// What came just before, for the comparison: the sentences of the 45 s before (with the real model, 30 s were too
/// little to know the subject by, and a minute held the subject before it too).
const BEFORE_S: f64 = 45.0;
/// Less than this said before a sentence (the first words): nothing to compare it with yet.
const LEAST_BEFORE_S: f64 = 10.0;
/// No other chapter this soon after one (a subject announced in one line and started in the next is one chapter).
const COOLDOWN_S: f64 = 45.0;
/// A summary at most this often.
const SUMMARY_EVERY: Duration = Duration::from_secs(120);

/// Whether a new subject at `at` comes too soon after the last chapter (`last`): it is one chapter then.
pub fn in_cooldown(at: f64, last: f64) -> bool {
    at - last < COOLDOWN_S
}

/// The next sentence worth asking the model about (each once, in order): sentences with too little said before them
/// (the first words) or just after a chapter (one subject is one chapter) are passed over. Moves `judged` past what it
/// looked at.
pub fn next_judgement(lines: &[(f64, String)], judged: &mut f64, last_chapter: f64) -> Option<Window> {
    loop {
        let w = next_window(lines, *judged)?;
        *judged = w.at;
        let said_before = w.before.first().and_then(|b| b["at_s"].as_f64()).map_or(0.0, |first| w.at - first);
        if said_before >= LEAST_BEFORE_S && !in_cooldown(w.at, last_chapter) {
            return Some(w);
        }
    }
}

/// The moment of a chapter the model gave (`at`), as one of the lines it was asked about (`times`, their at_s): the
/// nearest of them when `at` falls among them (from the first to a piece after the last), None otherwise. A number
/// from the model is never trusted as a time by itself: 1e12 used to become the cooldown's start and silence the
/// Director for the rest of the recording, and a mark far from anything said is no chapter.
pub fn chapter_at(at: f64, times: &[f64]) -> Option<f64> {
    let (first, last) = (times.iter().copied().fold(f64::INFINITY, f64::min), times.iter().copied().fold(f64::NEG_INFINITY, f64::max));
    // (a hair before the first is it: a moment read back from the model's JSON may come one bit short, 101.33333333333331
    // for 101.33333333333333, and the sentences' moments are seldom whole seconds)
    if !at.is_finite() || times.is_empty() || at < first - 0.01 || at > last + PIECE_S {
        return None;
    }
    times.iter().copied().min_by(|a, b| (a - at).abs().total_cmp(&(b - at).abs()))
}

/// The chapter in the model's answer (`novo`, `at_s`, `titulo`) to the lines at `times`: its moment ([`chapter_at`])
/// and title; None when it says no new subject, or gives a moment outside those lines, or no title.
pub fn chapter_of(answer: &Value, times: &[f64]) -> Option<(f64, String)> {
    let (Some(true), Some(at), Some(title)) = (answer["novo"].as_bool(), answer["at_s"].as_f64(), answer["titulo"].as_str()) else { return None };
    Some((chapter_at(at, times)?, title.to_string()))
}

/// The length of one caption line's piece of speech, in seconds (the captions' pieces).
const PIECE_S: f64 = 4.0;

/// The level the Director starts at: Manual (off), until the person picks another.
pub fn starting_level() -> Autonomy {
    Autonomy::Manual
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

/// A level's word in Ajustes (Manual has none: it is the Director off).
pub fn level_key(a: Autonomy) -> &'static str {
    match a {
        Autonomy::Manual | Autonomy::Proposes => "proposes",
        Autonomy::Watches => "watches",
        Autonomy::Acts => "acts",
    }
}

/// The level a word of Ajustes names (Manual is none).
pub fn level_of(key: &str) -> Option<Autonomy> {
    [Autonomy::Watches, Autonomy::Proposes, Autonomy::Acts].into_iter().find(|a| level_key(*a) == key)
}

fn as_json(l: &[&(f64, String)]) -> Vec<Value> {
    l.iter().map(|(at, t)| json!({"at_s": at, "texto": t})).collect()
}

/// The longest a sentence is let grow when nothing ends it (captions with no full stop): it is judged then.
const LONGEST_SENTENCE_S: f64 = 16.0;

/// Whether a caption word ends a sentence. "..." and "…" do not: the captions end a piece cut mid-sentence with them.
fn ends_sentence(word: &str) -> bool {
    word.ends_with(['.', '!', '?']) && !word.ends_with("..")
}

/// What was said, as whole sentences: (its moment, its text), in order. A sentence's moment is the line it starts in,
/// moved on by how far into the line's piece its first word is (a subject often starts mid-piece: "…puta. Mudando
/// completamente de assunto,"). The last one only once it ended: a full stop, a silence after it, or too long.
pub fn sentences(lines: &[(f64, String)]) -> Vec<(f64, String)> {
    let mut out = Vec::new();
    let (mut start, mut words): (f64, Vec<&str>) = (0.0, Vec::new());
    for (n, (at, text)) in lines.iter().enumerate() {
        let all: Vec<&str> = text.split_whitespace().collect();
        for (k, w) in all.iter().enumerate() {
            let moment = at + PIECE_S * k as f64 / all.len() as f64;
            if words.is_empty() {
                start = moment;
            }
            words.push(w);
            if ends_sentence(w) || moment - start >= LONGEST_SENTENCE_S {
                out.push((start, words.join(" ")));
                words.clear();
            }
        }
        // a silence after it ends it too (no line came for a while)
        let silence = lines.get(n + 1).is_some_and(|(next, _)| next - at > PIECE_S + 2.0);
        if silence && !words.is_empty() {
            out.push((start, words.join(" ")));
            words.clear();
        }
    }
    out
}

/// What is said after the sentence judged, for the chapter's title (as the highlights name a moment of whole sentences):
/// its sentences that start this soon after it. One sentence alone was too little ("Let's switch to history now." was
/// titled "História do Brasil").
const AFTER_S: f64 = 12.0;
/// The judgement waits until something is said this long after the sentence's start (its title then has the sentences
/// after it).
const WAIT_AFTER_S: f64 = 8.0;

/// One question to the Director: is `now` a new subject after `before`?
#[derive(Debug)]
pub struct Window {
    /// The sentences of the [`BEFORE_S`] before it.
    pub before: Vec<Value>,
    /// The sentence judged.
    pub now: Vec<Value>,
    /// The sentences right after it ([`AFTER_S`]), for the title.
    pub after: Vec<Value>,
    /// Its moment.
    pub at: f64,
}

impl Window {
    /// The question as kalango-agente's `diretor` reads it.
    pub fn question(&self) -> Value {
        json!({"antes": self.before, "agora": self.now, "depois": self.after})
    }
}

/// The next sentence to judge (each once, in order), with what was said before and right after it. One whole sentence,
/// like the highlights' moments: B made of caption pieces (three, 12 s) began mid-sentence, mixed the end of a subject
/// with the next one's start, and the model said "the same subject" to everything. It waits until the sentence ended and
/// something was said [`WAIT_AFTER_S`] after its start.
pub fn next_window(lines: &[(f64, String)], judged: f64) -> Option<Window> {
    let all = sentences(lines);
    let i = all.iter().position(|(at, _)| *at > judged)?;
    let at = all[i].0;
    if !all[i + 1..].iter().any(|(t, _)| *t >= at + WAIT_AFTER_S) {
        return None;
    }
    let before: Vec<&(f64, String)> = all[..i].iter().filter(|(t, _)| *t >= at - BEFORE_S).collect();
    let after: Vec<&(f64, String)> = all[i + 1..].iter().filter(|(t, _)| *t < at + AFTER_S).collect();
    Some(Window { before: as_json(&before), now: as_json(&[&all[i]]), after: as_json(&after), at })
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
    let dir =
        crate::client::runtime_dir().ok_or_else(|| tr("The session's runtime folder (XDG_RUNTIME_DIR) is not set").to_string())?.join("kalango-cast");
    ask_at(&dir, bin, input)
}

/// [`ask`] with the question's private file in `dir`: only the very file found to have the command is run (the one
/// at `bin` now, looked at again if it is another or changed); one whose answer is not the command's is never run
/// again this session.
fn ask_at(dir: &Path, bin: &Path, input: &Value) -> Result<Value, String> {
    // one question at a time in the whole program (two pages, a page and a test): never two model servers at once
    static ASKING: std::sync::Mutex<()> = std::sync::Mutex::new(());
    let _one = ASKING.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    // (a question with a `tarefa` is the other command's: about a recording, or what was typed in the search box)
    if input.get("tarefa").is_some() {
        let Some(program) = looked_program(bin, true) else { return Err(no_tasks().to_string()) };
        return ask_command_in(dir, bin, &program, "diretor-gravacao", input)
            .map_err(|e| if e == no_director() { no_tasks().to_string() } else { e });
    }
    let Some(program) = director_program(bin) else { return Err(no_director().to_string()) };
    let r = ask_in(dir, bin, &program, input);
    // (only an answer that is not the command's says it has none: a failure this time does not)
    if r.as_ref().is_err_and(|e| e == no_director()) {
        forget_director(bin);
    }
    r
}

/// The command that runs `program` (an open file) shown as `bin`, with `args`: the app's kalango-agente (its model
/// servers are the app's, and it dies with the app).
fn program_command(program: &std::fs::File, bin: &Path, args: &[&str]) -> Command {
    let mut cmd = Command::new(format!("/proc/self/fd/{}", std::os::fd::AsRawFd::as_raw_fd(program)));
    std::os::unix::process::CommandExt::arg0(&mut cmd, bin).args(args);
    // (first: the steps below run after it, and the script's descriptor is kept)
    crate::captions::closing_inherited(&mut cmd);
    crate::model_servers::for_agent(&mut cmd);
    // (last: it takes the command's environment as it is now)
    by_descriptor(cmd, program, bin, args)
}

/// The environment `cmd`'s program gets: this process's, with the command's own changes.
fn child_environment(cmd: &Command) -> Vec<std::ffi::CString> {
    use std::os::unix::ffi::{OsStrExt as _, OsStringExt as _};
    let mut all: std::collections::BTreeMap<std::ffi::OsString, std::ffi::OsString> = std::env::vars_os().collect();
    for (k, v) in cmd.get_envs() {
        match v {
            Some(v) => all.insert(k.to_owned(), v.to_owned()),
            None => all.remove(k),
        };
    }
    all.into_iter()
        .filter_map(|(k, v)| {
            let mut kv = k.into_vec();
            kv.push(b'=');
            kv.extend_from_slice(v.as_bytes());
            std::ffi::CString::new(kv).ok()
        })
        .collect()
}

/// `cmd` made to run `program` (an open file) by its descriptor. A program (ELF) runs by `fexecve` on its close-on-exec
/// descriptor: nothing it starts (the model's server) gets a copy of it. A script cannot (its interpreter opens it by
/// name, `/proc/self/fd/N`): its descriptor stays open for it, and so for what it starts.
fn by_descriptor(mut cmd: Command, program: &std::fs::File, bin: &Path, args: &[&str]) -> Command {
    use std::os::fd::AsRawFd as _;
    use std::os::unix::ffi::OsStrExt as _;
    use std::os::unix::fs::FileExt as _;
    use std::os::unix::process::CommandExt as _;
    let fd = program.as_raw_fd();
    let mut head = [0u8; 4];
    let elf = program.read_at(&mut head, 0).is_ok_and(|n| n == 4) && head == *b"\x7fELF";
    if elf {
        // everything fexecve needs, made before the fork (nothing is allocated between fork and exec)
        let argv: Vec<std::ffi::CString> = std::iter::once(bin.as_os_str().as_bytes())
            .chain(args.iter().map(|a| a.as_bytes()))
            .filter_map(|a| std::ffi::CString::new(a).ok())
            .collect();
        let ptrs = std::sync::Arc::new(argv);
        // the environment too: std puts the command's changes in place only after the steps before exec have run, so
        // `environ` there is still the app's own (F19: the Director's kalango-agente never got the app's model sockets,
        // started its llama-server at the person's, and it outlived the app)
        let env = std::sync::Arc::new(child_environment(&cmd));
        let envp: Vec<usize> = env.iter().map(|e| e.as_ptr() as usize).chain([0]).collect();
        // SAFETY: between fork and exec only fexecve runs (async-signal-safe); the strings and both pointer arrays
        // live in the closure (moved into the child with it); `envp` holds the addresses of `env`'s strings, ending
        // in a null one
        unsafe {
            cmd.pre_exec(move || {
                let _strings = &env;
                let mut av: [*const libc::c_char; 8] = [std::ptr::null(); 8];
                for (slot, a) in av.iter_mut().zip(ptrs.iter().take(7)) {
                    *slot = a.as_ptr();
                }
                libc::fexecve(fd, av.as_ptr(), envp.as_ptr().cast::<*const libc::c_char>());
                Err(std::io::Error::last_os_error())
            });
        }
    } else {
        // SAFETY: between fork and exec only fcntl runs (async-signal-safe): the script's interpreter needs the
        // descriptor by name, so it stays open
        unsafe {
            cmd.pre_exec(move || if libc::fcntl(fd, libc::F_SETFD, 0) == 0 { Ok(()) } else { Err(std::io::Error::last_os_error()) });
        }
    }
    cmd
}

/// What the page says when the Director's local model failed this time (it was killed, crashed, answered nothing):
/// it is tried again with the next lines.
pub fn director_failed() -> &'static str {
    tr("The Director's local model failed this time; it is asked again with the next lines.")
}

/// What shows that a kalango-agente has the `diretor` command, in its own file: the mark KalangoOS is asked to put in
/// the program, or the question its Director asks the model (KalangoOS's Kalango Cast integration, `cast-integracao`
/// c4268ab, has no mark). A wrapper script can carry the mark in a comment.
const DIRECTOR_MARKS: [&[u8]; 2] = [b"kalango-agente:comando:diretor", b"Does B start a NEW main subject"];
/// What shows that it has the `diretor-gravacao` command too (a recording's summary, titles and highlights, and what is
/// asked in the search box).
const TASKS_MARK: &[u8] = b"kalango-agente:comando:diretor-gravacao";
/// The biggest program taken (a kalango-agente is tens of MB): it is copied, 1 MB at a time, into memory.
const PROBE_MAX: u64 = 256 << 20;

/// A program's file as it was looked at: device, inode, size, change and modification times. Another file at the path,
/// or this one changed, is looked at again.
type Stamp = (u64, u64, u64, i64, i64, i64, i64);

fn stamp(m: &std::fs::Metadata) -> Stamp {
    use std::os::unix::fs::MetadataExt;
    (m.dev(), m.ino(), m.size(), m.mtime(), m.mtime_nsec(), m.ctime(), m.ctime_nsec())
}

/// A program looked at: a sealed copy in memory of the bytes that were checked (what runs is this copy, whatever happens
/// to the file afterwards), the file's stamp then, and whether it has the command.
struct Looked {
    path: PathBuf,
    file: std::sync::Arc<std::fs::File>,
    stamp: Stamp,
    yes: bool,
    /// It has the `diretor-gravacao` command too.
    tasks: bool,
}

/// Reads the program at `bin` (at most [`PROBE_MAX`]: a bigger one is not taken) into a sealed in-memory copy, 1 MB at a
/// time, looking for the marks in what is copied (never running it): what will run is that copy, exactly the bytes
/// looked at.
fn look(bin: &Path) -> Option<Looked> {
    use std::io::Read as _;
    use std::os::unix::fs::OpenOptionsExt as _;
    // never blocks on opening (a FIFO with nobody writing, a device), and only a regular file is read
    let mut file = std::fs::OpenOptions::new().read(true).custom_flags(libc::O_NONBLOCK | libc::O_NOCTTY).open(bin).ok()?;
    let meta = file.metadata().ok()?;
    let stamp = stamp(&meta);
    if !meta.is_file() || stamp.2 > PROBE_MAX {
        return None;
    }
    let longest = DIRECTOR_MARKS.iter().map(|m| m.len()).max().unwrap_or(0).max(TASKS_MARK.len());
    let mut copy = memfd()?;
    let (mut chunk, mut carry, mut total, mut yes, mut tasks) = (vec![0u8; 1 << 20], Vec::<u8>::new(), 0u64, false, false);
    loop {
        let n = match file.read(&mut chunk) {
            Ok(0) => break,
            Ok(n) => n,
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(_) => return None,
        };
        total += n as u64;
        if total > PROBE_MAX {
            return None;
        }
        copy.write_all(&chunk[..n]).ok()?;
        // a mark across two chunks: the end of the one before, then this one
        carry.extend_from_slice(&chunk[..n]);
        yes = yes || DIRECTOR_MARKS.iter().any(|m| contains(&carry, m));
        tasks = tasks || contains(&carry, TASKS_MARK);
        let keep = carry.len().saturating_sub(longest);
        carry.drain(..keep);
    }
    let file = if yes { seal(copy).ok()? } else { file };
    Some(Looked { path: bin.to_path_buf(), file: std::sync::Arc::new(file), stamp, yes, tasks })
}

/// An anonymous in-memory file that can be sealed (close-on-exec).
fn memfd() -> Option<std::fs::File> {
    use std::os::fd::{FromRawFd as _, OwnedFd};
    // SAFETY: memfd_create with a static NUL-terminated name.
    let fd = unsafe { libc::memfd_create(c"kalango-agente".as_ptr(), libc::MFD_CLOEXEC | libc::MFD_ALLOW_SEALING) };
    // SAFETY: fd is a fresh valid descriptor that nothing else owns.
    (fd >= 0).then(|| std::fs::File::from(unsafe { OwnedFd::from_raw_fd(fd) }))
}

/// Seals `f` against any change (write, shrink, grow, new seals): run through it, it is exactly these bytes.
fn seal(f: std::fs::File) -> std::io::Result<std::fs::File> {
    use std::os::fd::AsRawFd as _;
    let seals = libc::F_SEAL_WRITE | libc::F_SEAL_SHRINK | libc::F_SEAL_GROW | libc::F_SEAL_SEAL;
    // SAFETY: fcntl on our own valid descriptor with an integer argument.
    if unsafe { libc::fcntl(f.as_raw_fd(), libc::F_ADD_SEALS, seals) } != 0 {
        return Err(std::io::Error::last_os_error());
    }
    Ok(f)
}

/// `bytes` in a sealed in-memory file.
#[cfg(test)]
fn sealed_copy(bytes: &[u8]) -> std::io::Result<std::fs::File> {
    let mut f = memfd().ok_or_else(std::io::Error::last_os_error)?;
    f.write_all(bytes)?;
    seal(f)
}

/// Whether the kalango-agente at `bin` has the `diretor` command, from its file alone: it is never run to find out (an
/// unknown command would be a request to the general agent). Not shown (no mark, not readable): it has not.
#[cfg(test)]
pub fn answers_director(bin: &Path) -> bool {
    look(bin).is_some_and(|l| l.yes)
}

/// Whether `needle` is in `hay`.
fn contains(hay: &[u8], needle: &[u8]) -> bool {
    let Some((&first, rest)) = needle.split_first() else { return true };
    let mut at = 0;
    while let Some(i) = hay[at..].iter().position(|&b| b == first) {
        let start = at + i;
        if hay.get(start + 1..start + needle.len()).is_some_and(|h| h == rest) {
            return true;
        }
        at = start + 1;
    }
    false
}

/// What was found about each program this session.
static FOUND: std::sync::Mutex<Vec<Looked>> = std::sync::Mutex::new(Vec::new());

/// The program at `bin` to run for the Director: the file looked at, when the path still names it and it did not
/// change (otherwise it is looked at again, once), and it has the command. None: it has not (or cannot be read).
fn director_program(bin: &Path) -> Option<std::sync::Arc<std::fs::File>> {
    looked_program(bin, false)
}

/// [`director_program`]; with `tasks`, only one that has the `diretor-gravacao` command too.
fn looked_program(bin: &Path, tasks: bool) -> Option<std::sync::Arc<std::fs::File>> {
    let found = || FOUND.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    let now = std::fs::metadata(bin).ok().map(|m| stamp(&m));
    if let Some(l) = found().iter().find(|l| l.path == bin).filter(|l| now == Some(l.stamp)) {
        return (l.yes && (l.tasks || !tasks)).then(|| l.file.clone());
    }
    // looked at (read, copied) without the lock held: nothing waits on a slow disk
    let l = look(bin);
    let mut found = found();
    found.retain(|l| l.path != bin);
    let l = l?;
    let program = (l.yes && (l.tasks || !tasks)).then(|| l.file.clone());
    found.push(l);
    program
}

/// [`director_program`] found: whether the program at `bin` has the command (looked at once per file and change).
fn director_support(bin: &Path) -> bool {
    director_program(bin).is_some()
}

/// What is known about `bin` this session (None: not looked at yet).
#[cfg(test)]
fn director_known(bin: &Path) -> Option<bool> {
    FOUND.lock().unwrap_or_else(std::sync::PoisonError::into_inner).iter().find(|l| l.path == bin).map(|l| l.yes)
}

/// The program turned out not to answer the Director after all (its answer was not the command's): never run again
/// this session, unless its file changes.
fn forget_director(bin: &Path) {
    for l in FOUND.lock().unwrap_or_else(std::sync::PoisonError::into_inner).iter_mut().filter(|l| l.path == bin) {
        l.yes = false;
    }
}

/// What the page says when the system's kalango-agente does not answer the Director: the `diretor` command comes with
/// KalangoOS's Kalango Cast integration; an older kalango-agente answers nothing the Director can read.
pub fn no_director() -> &'static str {
    tr("This kalango-agente does not answer the Director: it needs the “diretor” command, which comes with KalangoOS's Kalango Cast integration.")
}

/// What is said when the system's kalango-agente has no `diretor-gravacao` command.
pub fn no_tasks() -> &'static str {
    tr("This kalango-agente does not do that yet: it needs the “diretor-gravacao” command, which comes with KalangoOS's Kalango Cast integration.")
}

/// Asks the local model one thing of a recording, or what was typed in the search box means (`tarefa`: see kalango-agente's
/// `diretor-gravacao`). Waits for the answer (2 minutes at most): never on the GTK thread. What comes back is data.
pub fn ask_task(input: &Value) -> Result<Value, String> {
    let bin = crate::captions::transcriber()
        .ok_or_else(|| tr("The local model (kalango-agente) is not installed here: the Director needs it.").to_string())?;
    let v = ask(&bin, input)?;
    if v["gerado"] == json!(true) {
        Ok(v)
    } else {
        Err(tr("The local model did not answer: it is not there, or it failed this time.").to_string())
    }
}

/// Whether [`ask_task`] can be asked here, or why not (reads the program: never on the GTK thread).
pub fn tasks_there() -> Result<(), String> {
    let bin = crate::captions::transcriber()
        .ok_or_else(|| tr("The local model (kalango-agente) is not installed here: the Director needs it.").to_string())?;
    looked_program(&bin, true).map(|_| ()).ok_or_else(|| no_tasks().to_string())
}

/// Runs `program` (an open file: the very one looked at; shown to it as `bin`) as `diretor` with `input`, the question's
/// private file in `dir`.
fn ask_in(dir: &Path, bin: &Path, program: &std::fs::File, input: &Value) -> Result<Value, String> {
    ask_command_in(dir, bin, program, "diretor", input)
}

/// [`ask_in`] of the command `command`.
fn ask_command_in(dir: &Path, bin: &Path, program: &std::fs::File, command: &str, input: &Value) -> Result<Value, String> {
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
    // run through its descriptor: replaced or changed after it was looked at, the path would name another program
    let mut cmd = program_command(program, bin, &[command]);
    cmd.stdin(Stdio::from(stdin?));
    let (t0, within) = (Instant::now(), Duration::from_secs(120));
    let (ok, stdout, _) = crate::captions::run_within(&mut cmd, within).map_err(|e| {
        if t0.elapsed() >= within {
            tr("The local model took too long").to_string()
        } else {
            // it could not even start (a busy or not executable file, a folder mounted noexec…): the real cause
            trf("The local model could not be started: {why}", &[("why", e)])
        }
    })?;
    // the real command always answers one JSON object (even when the model is missing); one that ended well with
    // something else (text, a list) is a kalango-agente without it; one that failed (killed, crashed) failed this time
    match serde_json::from_slice::<Value>(&stdout).ok().filter(Value::is_object) {
        Some(v) => Ok(v),
        None if ok => Err(no_director().to_string()),
        None => Err(director_failed().to_string()),
    }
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

/// The scenes of the recording that runs.
#[derive(Clone, Debug, PartialEq)]
pub struct SceneList {
    /// Which recording (one number each, in this window's life).
    pub recording: u64,
    /// Each scene it started with: its name, and whether it can go on the air.
    pub scenes: Vec<(String, bool)>,
    /// The one on the air.
    pub on_air: Option<usize>,
}

/// Each scene a recording started with (`started`, their names; `index`: its place in the recording, or why it was left
/// out) and whether it can go on the air: in the recording, and still the one at its place in the collection (`now`): a
/// place whose scene is another now is nobody's approval.
pub fn recorded_scenes(started: &[String], now: &[String], index: &[Result<usize, String>]) -> Vec<(String, bool)> {
    started.iter().enumerate().map(|(i, name)| (name.clone(), matches!(index.get(i), Some(Ok(_))) && now.get(i) == Some(name))).collect()
}

/// The scene a proposal is for: which recording it was proposed in, its place there and its name. Approving it is
/// approving that scene, never whatever took its place.
#[derive(Clone, Debug, PartialEq)]
pub struct SceneAsk {
    pub recording: u64,
    pub place: usize,
    pub name: String,
}

impl SceneAsk {
    /// Its place among the scenes of what records `now`; Err: it is not that recording, or not that scene, any more.
    pub fn place_in(&self, now: Option<&SceneList>) -> Result<usize, String> {
        let Some(list) = now.filter(|l| l.recording == self.recording) else {
            return Err(tr("the recording it was proposed in is over").to_string());
        };
        match list.scenes.get(self.place) {
            Some((name, true)) if *name == self.name => Ok(self.place),
            _ => Err(trf("the scenes changed: “{scene}” is not where it was", &[("scene", self.name.clone())])),
        }
    }
}

/// The Studio's scenes, as the Director proposes switching them (the app sets it).
pub struct SceneHooks {
    /// The scenes of the recording that runs (None: none of scenes does, and no scene is proposed).
    pub scenes: Box<dyn Fn() -> Option<SceneList>>,
    /// Puts the scene approved on the air, with the collection's transition (as the Studio's "Switch" does), when it is
    /// still that one of that recording ([`SceneAsk::place_in`]); Err: why not.
    pub switch: Box<SwitchScene>,
}

/// Puts a scene on the air, or says why not.
pub type SwitchScene = dyn Fn(&SceneAsk) -> Result<(), String>;
/// What the service answered to a clip asked.
pub type ClipAnswer = Result<crate::iso::Clip, (Option<u64>, String)>;

/// The app's clips (the replay card's): whether one is being saved now, and the answer to a clip the Director saved,
/// shown by the card and the banner as the card's own.
pub struct ClipHooks {
    pub busy: Box<dyn Fn() -> bool>,
    pub answered: Box<dyn Fn(ClipAnswer)>,
}

/// What the person lets the Director deal with, always asking (its page's switches).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Allowed {
    pub scenes: bool,
    pub mutes: bool,
}

/// What the Director may deal with now.
pub fn allowed() -> Allowed {
    ALLOWED.with(Cell::get)
}

/// Something done alone that has no undo of its own (a screen hidden while a private window is open on it: shown
/// again when the window closes), in "Done alone" and the history (D07: only the history said it).
pub fn done_alone(text: String) {
    let f = DONE_ALONE.with(|h| h.borrow().clone());
    match f {
        Some(f) => f(text),
        None => add_to_history(text),
    }
}

/// A line in the Director's session history (what was asked of it in the search box).
pub fn add_to_history(text: String) {
    let f = HISTORY.with(|h| h.borrow().clone());
    if let Some(f) = f {
        f(text);
    }
}

type History = Rc<dyn Fn(String)>;

/// Who wants to know the Director's state (the Studio's strip): its level and how many proposals wait.
type StateWatcher = Rc<dyn Fn(Autonomy, usize)>;

thread_local! {
    static SCENE_HOOKS: RefCell<Option<Rc<SceneHooks>>> = const { RefCell::new(None) };
    static CLIP_HOOKS: RefCell<Option<Rc<ClipHooks>>> = const { RefCell::new(None) };
    static STATE: Cell<(Autonomy, usize)> = const { Cell::new((Autonomy::Manual, 0)) };
    static WATCHERS: RefCell<Vec<StateWatcher>> = const { RefCell::new(Vec::new()) };
    static ALLOWED: Cell<Allowed> = const { Cell::new(Allowed { scenes: false, mutes: false }) };
    static HISTORY: RefCell<Option<History>> = const { RefCell::new(None) };
    static DONE_ALONE: RefCell<Option<History>> = const { RefCell::new(None) };
    /// The recording of scenes that runs, as the app last said ([`recording_is`]), and who wants to know of another.
    static RECORDING: Cell<Option<u64>> = const { Cell::new(None) };
    static RECORDING_WATCHERS: RefCell<Vec<Rc<dyn Fn()>>> = const { RefCell::new(Vec::new()) };
}

/// The app's word on the recording of scenes that runs (None: none): what was proposed in another one goes.
pub fn recording_is(recording: Option<u64>) {
    if RECORDING.with(|r| r.replace(recording)) == recording {
        return;
    }
    let all: Vec<Rc<dyn Fn()>> = RECORDING_WATCHERS.with(|w| w.borrow().clone());
    for f in all {
        f();
    }
}

/// The app's way to the scenes (see [`SceneHooks`]).
pub fn set_scene_hooks(h: SceneHooks) {
    SCENE_HOOKS.with(|s| *s.borrow_mut() = Some(Rc::new(h)));
}

/// The app's way to the clips (see [`ClipHooks`]).
pub fn set_clip_hooks(h: ClipHooks) {
    CLIP_HOOKS.with(|s| *s.borrow_mut() = Some(Rc::new(h)));
}

fn scene_hooks() -> Option<Rc<SceneHooks>> {
    SCENE_HOOKS.with(|s| s.borrow().clone())
}

/// Puts the scene asked for (and approved) on the air, if it is still that one of that recording.
pub fn switch_scene(ask: &SceneAsk) -> Result<(), String> {
    scene_hooks().map_or_else(|| Err(tr("The Studio is not there.").to_string()), |h| (h.switch)(ask))
}

fn clip_hooks() -> Option<Rc<ClipHooks>> {
    CLIP_HOOKS.with(|s| s.borrow().clone())
}

/// The Director's level and the proposals waiting, as its page has them.
pub fn state() -> (Autonomy, usize) {
    STATE.with(|s| s.get())
}

/// `f` runs with the Director's state each time it changes (and once now).
pub fn on_state(f: impl Fn(Autonomy, usize) + 'static) {
    let (level, n) = state();
    f(level, n);
    WATCHERS.with(|w| w.borrow_mut().push(Rc::new(f)));
}

fn tell_state(level: Autonomy, proposals: usize) {
    if STATE.with(|s| s.replace((level, proposals))) == (level, proposals) {
        return;
    }
    let all: Vec<StateWatcher> = WATCHERS.with(|w| w.borrow().clone());
    for f in all {
        f(level, proposals);
    }
}

/// What the Studio's strip says of the Director: "AI Director · proposes · 2 proposals".
pub fn state_line(level: Autonomy, proposals: usize) -> String {
    let what = match level {
        Autonomy::Manual => tr("manual mode"),
        Autonomy::Watches => tr("only watches"),
        Autonomy::Proposes => tr("proposes"),
        Autonomy::Acts => tr("acts within limits"),
    };
    let mut s = trf("AI Director · {level}", &[("level", what.to_string())]);
    match proposals {
        0 => {}
        1 => s.push_str(&format!(" · {}", tr("1 proposal"))),
        n => s.push_str(&format!(" · {}", trf("{n} proposals", &[("n", n.to_string())]))),
    }
    s
}

/// A scene is proposed again only this long after it was last proposed (seconds of the recording).
const SCENE_COOLDOWN_S: f64 = 20.0;

/// Lower case, accents off, only letters, digits and `+` (a word apart): how a line said and a scene's name are compared.
pub(crate) fn words(s: &str) -> Vec<String> {
    let plain: String = s
        .to_lowercase()
        .chars()
        .map(|c| match c {
            'á' | 'à' | 'â' | 'ã' | 'ä' => 'a',
            'é' | 'è' | 'ê' | 'ë' => 'e',
            'í' | 'ì' | 'î' | 'ï' => 'i',
            'ó' | 'ò' | 'ô' | 'õ' | 'ö' => 'o',
            'ú' | 'ù' | 'û' | 'ü' => 'u',
            'ç' => 'c',
            'ñ' => 'n',
            '+' | '&' => '+',
            c if c.is_alphanumeric() => c,
            _ => ' ',
        })
        .collect();
    plain.replace('+', " + ").split_whitespace().map(str::to_string).collect()
}

/// What asks for a scene, said before its name.
const SCENE_CUES: &[&[&str]] = &[
    &["troca", "para"],
    &["troca", "pra"],
    &["trocar", "para"],
    &["trocar", "pra"],
    &["troque", "para"],
    &["troque", "pra"],
    &["muda", "para"],
    &["muda", "pra"],
    &["mudar", "para"],
    &["mude", "para"],
    &["mude", "pra"],
    &["vamos", "para"],
    &["vamos", "pra"],
    &["vai", "para"],
    &["vai", "pra"],
    &["corta", "para"],
    &["corta", "pra"],
    &["corte", "para"],
    &["corte", "pra"],
    &["mostra"],
    &["mostrar"],
    &["mostre"],
    &["switch", "to"],
    &["cut", "to"],
    &["go", "to"],
    &["show"],
];

/// Words that may come between the cue and the name ("troca para a cena …").
const SCENE_FILLERS: &[&str] = &["a", "o", "as", "os", "the", "cena", "scene", "da", "do", "de"];

/// How a name's `+` may be said.
fn same_word(name: &str, said: &str) -> bool {
    name == said || (name == "+" && matches!(said, "mais" | "e" | "com" | "and" | "plus"))
}

/// The scene a line asks for: a cue ("troca para", "vamos pra", "mostra", "switch to"…) followed by the whole name
/// of one of `names` (accents, case and punctuation aside; "+" may be said "mais"/"e"; a part in brackets may be left
/// out when the rest names one scene only). The longest name said wins; two names said alike: none.
pub fn scene_asked(text: &str, names: &[String]) -> Option<usize> {
    let said = words(text);
    // each name's ways of being said: whole, and without its part in brackets
    let mut forms: Vec<(usize, Vec<String>)> = Vec::new();
    for (i, n) in names.iter().enumerate() {
        let whole = words(n);
        if whole.is_empty() {
            continue;
        }
        let mut short = String::new();
        let mut depth = 0;
        for c in n.chars() {
            match c {
                '(' | '[' => depth += 1,
                ')' | ']' => depth = (depth - 1).max(0),
                c if depth == 0 => short.push(c),
                _ => {}
            }
        }
        let short = words(&short);
        if !short.is_empty() && short != whole {
            forms.push((i, short));
        }
        forms.push((i, whole));
    }
    // a short form that two scenes share names neither
    let shared = |f: &Vec<String>| forms.iter().filter(|(_, g)| g == f).map(|(i, _)| *i).collect::<std::collections::BTreeSet<_>>().len() > 1;
    let mut best: Option<(usize, usize)> = None;
    let mut tie = false;
    for start in 0..said.len() {
        for cue in SCENE_CUES {
            if said.len() < start + cue.len() || !said[start..start + cue.len()].iter().zip(cue.iter()).all(|(a, b)| a == b) {
                continue;
            }
            let mut at = start + cue.len();
            loop {
                for (i, f) in &forms {
                    if said.len() >= at + f.len() && f.iter().zip(&said[at..]).all(|(n, s)| same_word(n, s)) && !shared(f) {
                        match best {
                            Some((_, len)) if len > f.len() => {}
                            Some((j, len)) if len == f.len() => tie |= j != *i,
                            _ => {
                                best = Some((*i, f.len()));
                                tie = false;
                            }
                        }
                    }
                }
                // past the words that may come between
                if at < said.len() && SCENE_FILLERS.contains(&said[at].as_str()) {
                    at += 1;
                } else {
                    break;
                }
            }
        }
    }
    best.filter(|_| !tie).map(|(i, _)| i)
}

/// The scene proposals' cooldown: the same scene again only [`SCENE_COOLDOWN_S`] after it was proposed.
#[derive(Default)]
struct SceneAsks {
    last: Option<(usize, f64)>,
}

impl SceneAsks {
    /// Whether scene `i`, asked at `at` (seconds of the recording), is proposed (and then it is the last one).
    fn allow(&mut self, i: usize, at: f64) -> bool {
        if let Some((j, t)) = self.last {
            if j == i && at >= t && at - t < SCENE_COOLDOWN_S {
                return false;
            }
        }
        self.last = Some((i, at));
        true
    }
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
    /// The scenes proposed (their cooldown).
    scene_asks: SceneAsks,
    /// The engine refused this recording's clip (no replay buffer): no other is asked in it.
    clips_refused: bool,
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
            scene_asks: SceneAsks::default(),
            clips_refused: false,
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

/// What the page says while the Director is off.
fn off_note() -> &'static str {
    tr("The Director is off: turn Manual mode off to turn it on, with the choice beside it (Only watches, Proposes or Acts within limits).")
}

/// The person picked `level`: Manual turns the Director off; any other turns it on only when the system's
/// kalango-agente has shown it answers the Director (looked for once, off the GTK thread); otherwise it stays off and
/// the page says why.
/// While it looks (`pending`), what is said is kept; then `after(true)` (it is on: the judging starts) or
/// `after(false)` (it stays off: what was kept is dropped).
fn turn_to(level: Autonomy, select: &Rc<dyn Fn(Autonomy)>, note: &gtk::Label, turning: &Rc<Turning>, after: &After) {
    let me = turning.pick();
    if level == Autonomy::Manual {
        select(Autonomy::Manual);
        note.set_label(off_note());
        return;
    }
    let Some(bin) = crate::captions::transcriber() else {
        select(Autonomy::Manual);
        note.set_label(tr("The local model (kalango-agente) is not installed here: the Director needs it."));
        return;
    };
    let decided = {
        let (select, note, turning, after) = (select.clone(), note.clone(), turning.clone(), after.clone());
        move |yes: bool| {
            if !turning.decides(me) {
                // the person picked another level meanwhile (Manual, another one): theirs stands
                return;
            }
            if yes {
                select(level);
                note.set_label("");
            } else {
                select(Autonomy::Manual);
                note.set_label(no_director());
            }
            let f = after.borrow().clone();
            if let Some(f) = f {
                f(yes);
            }
        }
    };
    // looked at off the GTK thread every time a level is picked (a program that was found without the command and was
    // updated since is seen: its file changed); what is said while it looks is kept (the person turned it on)
    turning.looking(me);
    note.set_label(tr("Looking at the local model (kalango-agente)…"));
    off_thread(move || director_support(&bin), decided);
}

/// The level being turned to: whether its check runs (what is said meanwhile is kept), and which pick is the latest
/// (only its check decides).
#[derive(Default)]
struct Turning {
    pending: Cell<bool>,
    latest: Cell<u64>,
}

impl Turning {
    /// A level is picked: its number. It is the latest pick: a check still running for an earlier one decides nothing,
    /// and what is said is no more kept for it.
    fn pick(&self) -> u64 {
        let me = self.latest.get().wrapping_add(1);
        self.latest.set(me);
        self.pending.set(false);
        me
    }

    /// The check for pick `me` starts: what is said meanwhile is kept (the person turned it on).
    fn looking(&self, me: u64) {
        if self.latest.get() == me {
            self.pending.set(true);
        }
    }

    /// The check for pick `me` answered: whether its answer decides (it is still the latest pick).
    fn decides(&self, me: u64) -> bool {
        let latest = self.latest.get() == me;
        if latest {
            self.pending.set(false);
        }
        latest
    }

    /// Whether a line heard now is kept: the page is still shown (`alive`), and the Director is on (`level`) or being
    /// turned on.
    fn keeps_lines(&self, alive: bool, level: Autonomy) -> bool {
        alive && (level != Autonomy::Manual || self.pending.get())
    }
}

/// What happens once the Director was found on or off.
type After = Rc<RefCell<Option<Rc<dyn Fn(bool)>>>>;

/// How many rows a list has.
fn children(list: &gtk::Box) -> usize {
    std::iter::successors(list.first_child(), |c| c.next_sibling()).count()
}

/// The name of a scene proposal's row.
const SCENE_ROW: &str = "dir-scene-proposal";

/// Takes the scene proposals off the list of proposals (the recording is over, the Director is off, another one came).
fn drop_scene_rows(proposals: &gtk::Box) {
    let mut c = proposals.first_child();
    while let Some(w) = c {
        c = w.next_sibling();
        if w.widget_name() == SCENE_ROW {
            proposals.remove(&w);
        }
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
    // the level in use: set only by `select` below, which also shows it (one source: what is shown is what is used)
    let autonomy = Rc::new(Cell::new(Autonomy::Manual));
    // the header as drawn: "Modo manual" with its switch, then how far the Director goes (three choices). Picking a
    // choice turns it on at that level; the last choice is what turning Manual mode off asks for
    let chosen = Rc::new(Cell::new(Autonomy::Proposes));
    let manual_box = hbox(8);
    manual_box.add_css_class("dir-manual");
    let manual_l = label(tr("Manual mode"), &["t12", "medium", "text2"]);
    manual_box.append(&manual_l);
    let manual = gtk::Switch::builder().valign(gtk::Align::Center).css_classes(["toggle30"]).name("dir-manual").build();
    manual.set_tooltip_text(Some(tr("Manual: the Director only listens, and proposes nothing")));
    manual_box.append(&manual);
    let seg = hbox(2);
    seg.add_css_class("approve-seg");
    seg.add_css_class("seg32");
    let mut opts: Vec<gtk::Button> = Vec::new();
    for (a, t) in [(Autonomy::Watches, tr("Only watches")), (Autonomy::Proposes, tr("Proposes")), (Autonomy::Acts, tr("Acts within limits"))] {
        let b = gtk::Button::builder().label(t).css_classes(["approve-opt"]).build();
        b.set_widget_name(&format!("{}", a as u8));
        seg.append(&b);
        opts.push(b);
    }
    // set while the page itself moves the switch (its handler then decides nothing)
    let syncing = Rc::new(Cell::new(false));
    // the proposals waiting for the person (their count goes to the Studio's strip with the level)
    let proposals = vbox(6);
    let no_proposal = empty_panel(tr("Nothing proposed"), tr("With the captions on and a recording running, each new subject the Director hears becomes a chapter proposal here, at the moment it started."));
    // the level shown and used: Manual turns the switch on (no choice lit); any other turns it off and lights that choice
    let select: Rc<dyn Fn(Autonomy)> = {
        let (all, autonomy, chosen, manual, syncing) = (opts.clone(), autonomy.clone(), chosen.clone(), manual.clone(), syncing.clone());
        let (proposals, no_proposal) = (proposals.clone(), no_proposal.clone());
        Rc::new(move |level: Autonomy| {
            if level != Autonomy::Manual {
                chosen.set(level);
            }
            for x in &all {
                x.set_css_classes(if x.widget_name() == format!("{}", level as u8) { &["approve-opt", "on"][..] } else { &["approve-opt"][..] });
            }
            syncing.set(true);
            manual.set_active(level == Autonomy::Manual);
            syncing.set(false);
            autonomy.set(level);
            // below proposing, no scene waits to be switched to
            if level < Autonomy::Proposes {
                drop_scene_rows(&proposals);
                no_proposal.set_visible(children(&proposals) == 0);
            }
            tell_state(level, children(&proposals));
        })
    };
    // off until the person turns it on
    select(starting_level());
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
    // what the Director says of itself (off, looking at the model, the model not there): shown only when there is one
    let note = wrap(off_note(), &["t11", "muted"]);
    // (apart from the title under it, as the sections are apart; hidden, it takes no room)
    note.set_margin_bottom(12);
    note.connect_label_notify(|l| l.set_visible(!l.label().is_empty()));
    let section = |text: &str, top: i32| {
        let c = caps(text);
        line_height(&c, 12);
        c.set_margin_top(top);
        c
    };
    left.append(&note);
    // turning it on (Manual mode off, or another choice) asks the local model first: on only if it answers
    let (turning, after): (Rc<Turning>, After) = (Rc::default(), Rc::new(RefCell::new(None)));
    for b in &opts {
        let (select, note, turning, after, manual, syncing) =
            (select.clone(), note.clone(), turning.clone(), after.clone(), manual.clone(), syncing.clone());
        b.connect_clicked(move |me| {
            let level = match me.widget_name().as_str() {
                "1" => Autonomy::Watches,
                "3" => Autonomy::Acts,
                _ => Autonomy::Proposes,
            };
            // picking a choice turns Manual mode off at once, as the person sees it: while the model is looked at,
            // turning the switch on again is the person's latest pick and stands (the look then decides nothing)
            syncing.set(true);
            manual.set_active(false);
            syncing.set(false);
            keep_choice(|d| {
                d.on = true;
                d.level = level;
            });
            turn_to(level, &select, &note, &turning, &after);
        });
    }
    {
        let (select, note, turning, after, chosen, syncing) =
            (select.clone(), note.clone(), turning.clone(), after.clone(), chosen.clone(), syncing.clone());
        // the person's word on Manual mode, kept ("state-set" comes once per change, as it is made: a change made inside
        // "notify" restarts that signal's handlers, after `syncing` is down again)
        {
            let syncing = syncing.clone();
            manual.connect_state_set(move |_, manual_on| {
                if !syncing.get() {
                    keep_choice(|d| d.on = !manual_on);
                }
                glib::Propagation::Proceed
            });
        }
        let autonomy = autonomy.clone();
        manual.connect_active_notify(move |m| {
            if syncing.get() {
                return;
            }
            // the switch already says the level in use, and no look is running: nothing changed. (A level that could not
            // be turned on puts the switch back from inside this handler; GTK runs the handler again for that change
            // once `syncing` is down, and it said "turn Manual mode off" over why it stayed off: T41.)
            if m.is_active() == (autonomy.get() == Autonomy::Manual) && !turning.pending.get() {
                return;
            }
            let level = if m.is_active() { Autonomy::Manual } else { chosen.get() };
            turn_to(level, &select, &note, &turning, &after);
        });
    }
    left.append(&section(tr("Proposals now"), 3));
    let prop_area = vbox(0);
    prop_area.set_margin_top(8);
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
    // as drawn: a row per person, their turns over the last 2 minutes; told from the voices, without a model
    let who_rows = vbox(10);
    who.append(&who_rows);
    let who_note = wrap(
        tr("With the captions on, the voices are told apart as people speak (Person 1, Person 2…): an estimate, on this computer."),
        &["t11", "muted"],
    );
    who.append(&who_note);
    // (every text of the middle column wraps: one on a single line held the page wider than a 1000 px window, T19)
    let who_foot = wrap(tr("last 2 min · told from the voices on this computer, without a model: an estimate"), &["t10", "dim"]);
    who_foot.set_xalign(0.0);
    who_foot.set_margin_top(4);
    who_foot.set_visible(false);
    who.append(&who_foot);
    middle.append(&who);
    middle.append(&section(tr("Summary of what happened"), 16));
    let summary_panel = boxed(260);
    let summary = wrap(tr("No summary yet: it comes after a few minutes of speech."), &["t12", "text2"]);
    summary_panel.append(&summary);
    middle.append(&summary_panel);
    middle.append(&section(tr("Captions and translation"), 16));
    let cap_panel = boxed(90);
    // as drawn: the languages (spoken → translated), the model, its delay and the tracks, and the last translated line
    let cap_title = wrap("", &["t12", "semibold"]);
    cap_title.set_xalign(0.0);
    cap_title.set_visible(false);
    cap_panel.append(&cap_title);
    let cap_state = wrap(tr("Captions are off: the Director listens through them. Turn them on on the Captions page."), &["t11", "muted"]);
    cap_panel.append(&cap_state);
    let cap_line = label("", &["t11", "first-chip"]);
    cap_line.set_halign(gtk::Align::Center);
    cap_line.set_ellipsize(gtk::pango::EllipsizeMode::End);
    cap_line.set_max_width_chars(72);
    cap_line.set_visible(false);
    cap_panel.append(&cap_line);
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
    let first = crate::planned::permission_row(
        tr("Mark chapters and highlights"),
        // (the level by the very name its button has: the two can never differ)
        &trf("in “{level}”", &[("level", tr("Acts within limits").to_string())]),
        Some(&allow_marks),
    );
    first.set_margin_top(23);
    right.append(&first);
    // the private windows covered in what is recorded: only where the compositor says which are open
    let hide = crate::privacy::permission();
    hide.set_margin_top(4);
    right.append(&hide);
    // saving the replay buffer as a clip with each chapter it marks alone (as drawn: on)
    let allow_clips = gtk::Switch::builder().active(true).valign(gtk::Align::Center).css_classes(["toggle30"]).name("dir-clips").build();
    let clips = crate::planned::permission_row(
        &trf("Save clips (last {n} s)", &[("n", crate::iso::HIGHLIGHT_S.to_string())]),
        tr("with each chapter it marks alone · replay buffer on"),
        Some(&allow_clips),
    );
    clips.set_margin_top(4);
    right.append(&clips);
    // switching scenes: proposed when a scene is named, always asking (as drawn: off)
    let allow_scenes = gtk::Switch::builder().active(false).valign(gtk::Align::Center).css_classes(["toggle30"]).name("dir-scenes").build();
    let scenes = crate::planned::permission_row(tr("Switch scene"), tr("when you say its name · asks for approval"), Some(&allow_scenes));
    scenes.set_margin_top(4);
    right.append(&scenes);
    let allow_mutes = gtk::Switch::builder().active(false).valign(gtk::Align::Center).css_classes(["toggle30"]).name("dir-mutes").build();
    let mutes = crate::planned::permission_row(tr("Mute and unmute"), tr("when you ask in the search box · asks for approval"), Some(&allow_mutes));
    mutes.set_margin_top(4);
    right.append(&mutes);
    for sw in [&allow_scenes, &allow_mutes] {
        let (s, m) = (allow_scenes.clone(), allow_mutes.clone());
        sw.connect_active_notify(move |_| ALLOWED.with(|a| a.set(Allowed { scenes: s.is_active(), mutes: m.is_active() })));
    }
    ALLOWED.with(|a| a.set(Allowed::default()));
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
    // narrow windows: the permissions go under, then the middle under the proposals (windows' widths: the rail and the
    // paddings counted, the page fits; `no_page_asks_for_more_than_the_window`)
    crate::ui::widgets::reflow(&main, 1330, vec![(right.clone().upcast(), 400)]);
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
    {
        let add = add_history.clone();
        HISTORY.with(|h| *h.borrow_mut() = Some(Rc::new(move |t| add(t))));
    }
    // the proposals waiting, told to the Studio's strip (and the list's "none" line shown again when they are all gone)
    let recount: Rc<dyn Fn()> = {
        let (proposals, no_proposal, autonomy) = (proposals.clone(), no_proposal.clone(), autonomy.clone());
        Rc::new(move || {
            let n = children(&proposals);
            no_proposal.set_visible(n == 0);
            tell_state(autonomy.get(), n);
        })
    };
    // the recording is over (or is another), or scenes are not allowed any more: the scenes proposed go
    {
        let drop_scenes: Rc<dyn Fn()> = {
            let (proposals, recount) = (proposals.clone(), recount.clone());
            Rc::new(move || {
                drop_scene_rows(&proposals);
                recount();
            })
        };
        RECORDING_WATCHERS.with(|w| w.borrow_mut().push(drop_scenes.clone()));
        allow_scenes.connect_active_notify(move |sw| {
            if !sw.is_active() {
                drop_scenes();
            }
        });
    }
    // a screen hidden alone (a private window open on it): in "Done alone" with its time, and in the history
    {
        let (done, no_done, add_history) = (done.clone(), no_done.clone(), add_history.clone());
        DONE_ALONE.with(|h| {
            *h.borrow_mut() = Some(Rc::new(move |text: String| {
                no_done.set_visible(false);
                let row = hbox(8);
                row.add_css_class("perf-panel");
                let t = glib::DateTime::now_local().ok().and_then(|d| d.format("%H:%M").ok()).map(|s| s.to_string()).unwrap_or_default();
                row.append(&wrap(&format!("{t} · {text}"), &["t12", "text2"]));
                done.prepend(&row);
                add_history(text);
            }))
        });
    }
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
        let (proposals, no_proposal, add_history, recount) = (proposals.clone(), no_proposal.clone(), add_history.clone(), recount.clone());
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
            recount();
            {
                let (row, proposals, add_history, title, recount) =
                    (row.clone(), proposals.clone(), add_history.clone(), title.clone(), recount.clone());
                no.connect_clicked(move |_| {
                    proposals.remove(&row);
                    recount();
                    add_history(trf("Ignored: {title}", &[("title", title.clone())]));
                });
            }
            let (row, proposals, add_history, recount) = (row.clone(), proposals.clone(), add_history.clone(), recount.clone());
            yes.connect_clicked(move |b| {
                b.set_sensitive(false);
                let (row, proposals, add_history, t2, title) = (row.clone(), proposals.clone(), add_history.clone(), title.clone(), title.clone());
                let (recording, recount) = (recording.clone(), recount.clone());
                off_thread(
                    move || call_engine("record.mark", for_recording(json!({"label": t2, "at_s": at}), &recording)),
                    move |r| match r {
                        Ok(_) => {
                            proposals.remove(&row);
                            recount();
                            add_history(trf("Chapter marked at {time}: {title}", &[("time", clock(at)), ("title", title)]));
                        }
                        Err(e) => add_history(e),
                    },
                );
            });
        })
    };
    // a clip the Director saved alone: its file once known, with an undo that puts it in the trash
    let clip_row = {
        let (done, no_done, add_history) = (done.clone(), no_done.clone(), add_history.clone());
        Rc::new(move |clip: crate::iso::Clip| {
            no_done.set_visible(false);
            let row = hbox(8);
            row.add_css_class("perf-panel");
            let name = |p: &str| Path::new(p).file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_else(|| p.to_string());
            let l = wrap(&trf("Clip saved: {name}", &[("name", name(&clip.path))]), &["t12", "text2"]);
            row.append(&l);
            let undo = gtk::Button::builder().label(tr("Undo")).css_classes(["after-btn"]).valign(gtk::Align::Center).build();
            row.append(&undo);
            done.prepend(&row);
            add_history(trf("Saved a clip alone: {name}", &[("name", name(&clip.path))]));
            // where it is: now, or once the service has finished it on disk (it may get another name on its way)
            let path: Rc<RefCell<Option<String>>> = Rc::new(RefCell::new((!clip.finishing).then(|| clip.path.clone())));
            if clip.finishing {
                undo.set_sensitive(false);
                l.set_label(&trf("Finishing the clip on disk: {name}…", &[("name", name(&clip.path))]));
                let (id, asked) = (clip.id, clip.path.clone());
                let (l, undo, path) = (l.clone(), undo.clone(), path.clone());
                off_thread(
                    move || crate::iso::wait_clip(id, &asked),
                    move |r| match r {
                        Some((at, Ok(_))) => {
                            l.set_label(&trf("Clip saved: {name}", &[("name", name(&at))]));
                            *path.borrow_mut() = Some(at);
                            undo.set_sensitive(true);
                        }
                        Some((_, Err(why))) => {
                            l.set_label(&trf("Clip not saved: {why}", &[("why", why)]));
                            undo.set_visible(false);
                        }
                        None => {
                            l.set_label(tr("Clip asked, but the service did not say where it went: it cannot be undone here."));
                            undo.set_visible(false);
                        }
                    },
                );
            }
            let (row, add_history) = (row.clone(), add_history.clone());
            undo.connect_clicked(move |b| {
                let Some(p) = path.borrow().clone() else { return };
                b.set_sensitive(false);
                let (row, add_history, b, shown) = (row.clone(), add_history.clone(), b.clone(), name(&p));
                off_thread(
                    move || {
                        // only the clip's own file (never what took its name meanwhile: a link, a folder)
                        match std::fs::symlink_metadata(&p) {
                            Ok(m) if m.is_file() => gtk::gio::File::for_path(&p).trash(gtk::gio::Cancellable::NONE).map_err(|e| e.to_string()),
                            Ok(_) => Err(tr("it is not a file any more").to_string()),
                            Err(e) => Err(cast_core::text::humane(&e.to_string())),
                        }
                    },
                    move |r| match r {
                        Ok(()) => {
                            row.set_sensitive(false);
                            add_history(trf("Undone: the clip {name} went to the trash", &[("name", shown)]));
                        }
                        Err(e) => {
                            b.set_sensitive(true);
                            add_history(trf("The clip could not go to the trash: {why}", &[("why", e)]));
                        }
                    },
                );
            });
        })
    };
    // after a chapter marked alone: the replay buffer saved as a clip, when allowed (asked like the replay card's, and
    // shown there and in the banner as its own); a recording with no buffer is said once, and asked no more
    let save_clip = {
        let (state, allow_clips, add_history, clip_row) = (state.clone(), allow_clips.clone(), add_history.clone(), clip_row.clone());
        Rc::new(move |session: u64| {
            if !allow_clips.is_active() || state.borrow().session != session || state.borrow().clips_refused {
                return;
            }
            let Some(hooks) = clip_hooks() else { return };
            if (hooks.busy)() {
                add_history(tr("A clip was being saved already: no other one with this chapter.").to_string());
                return;
            }
            let (state, add_history, clip_row) = (state.clone(), add_history.clone(), clip_row.clone());
            off_thread(crate::iso::save_highlight, move |r| match r {
                Ok(clip) => {
                    (hooks.answered)(Ok(clip.clone()));
                    clip_row(clip);
                }
                Err((id, why)) => {
                    if id.is_some() {
                        // it was being written and failed: the card and the banner say so too
                        (hooks.answered)(Err((id, why.clone())));
                    } else if state.borrow().session == session {
                        // refused (no replay buffer, nothing in it yet): not asked again in this recording
                        state.borrow_mut().clips_refused = true;
                    }
                    add_history(trf("Clip not saved: {why}", &[("why", why)]));
                }
            });
        })
    };
    // a switch of scene asked aloud, waiting for the person (one at a time: a newer one takes the older one's place)
    let scene_row = {
        let (proposals, add_history, recount) = (proposals.clone(), add_history.clone(), recount.clone());
        Rc::new(move |ask: SceneAsk, said: &str| {
            let scene = ask.name.clone();
            drop_scene_rows(&proposals);
            let row = vbox(6);
            row.add_css_class("perf-panel");
            row.set_widget_name(SCENE_ROW);
            let t = wrap(&trf("Switch to “{scene}”", &[("scene", scene.clone())]), &["t13", "semibold"]);
            row.append(&t);
            let quote: String = said.chars().take(90).collect();
            row.append(&wrap(&trf("You said: “{text}”", &[("text", quote)]), &["t11", "muted"]));
            let buttons = hbox(8);
            buttons.set_halign(gtk::Align::End);
            let no = gtk::Button::builder().label(tr("Not now")).css_classes(["after-btn"]).build();
            let yes = gtk::Button::builder().label(tr("Approve")).css_classes(["after-btn", "primary"]).build();
            buttons.append(&no);
            buttons.append(&yes);
            row.append(&buttons);
            proposals.prepend(&row);
            recount();
            add_history(trf("Proposed: switch to “{scene}”", &[("scene", scene.clone())]));
            {
                let (row, proposals, add_history, recount, scene) =
                    (row.clone(), proposals.clone(), add_history.clone(), recount.clone(), scene.clone());
                no.connect_clicked(move |_| {
                    proposals.remove(&row);
                    recount();
                    add_history(trf("Not now: switch to “{scene}”", &[("scene", scene.clone())]));
                });
            }
            let (row, proposals, add_history, recount) = (row.clone(), proposals.clone(), add_history.clone(), recount.clone());
            yes.connect_clicked(move |_| {
                let r = switch_scene(&ask);
                proposals.remove(&row);
                recount();
                add_history(match r {
                    Ok(()) => trf("Switched to “{scene}” (approved by you)", &[("scene", scene.clone())]),
                    Err(e) => trf("Not switched to “{scene}”: {why}", &[("scene", scene.clone()), ("why", e)]),
                });
            });
        })
    };
    // a line heard: a scene of the recording named after a cue becomes a proposal (never a switch on its own), when
    // the Director proposes and may deal with scenes
    let scene_check = {
        let (autonomy, allow_scenes, state, add_history, scene_row) =
            (autonomy.clone(), allow_scenes.clone(), state.clone(), add_history.clone(), scene_row.clone());
        Rc::new(move |at: f64, text: &str| {
            if autonomy.get() < Autonomy::Proposes || !allow_scenes.is_active() {
                return;
            }
            let Some(SceneList { recording, scenes, on_air }) = scene_hooks().and_then(|h| (h.scenes)()) else { return };
            let names: Vec<String> = scenes.iter().map(|(n, _)| n.clone()).collect();
            let Some(i) = scene_asked(text, &names) else { return };
            if on_air == Some(i) || !state.borrow_mut().scene_asks.allow(i, at) {
                return;
            }
            let (name, can) = scenes[i].clone();
            if can {
                scene_row(SceneAsk { recording, place: i, name }, text);
            } else {
                add_history(trf("Heard “{scene}”, a scene that is not in this recording: not proposed", &[("scene", name)]));
            }
        })
    };
    // the judging: one line at a time, in order, never two at once; after each answer the next line (the summary
    // now and then in between)
    type Pump = Rc<RefCell<Option<Rc<dyn Fn()>>>>;
    let pump: Pump = Rc::new(RefCell::new(None));
    // the page, while it is held somewhere: once gone, its listener, its pump and its timers stop
    let alive = root.downgrade();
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
        let (proposal_row, done_row, add_history, select) = (proposal_row.clone(), done_row.clone(), add_history.clone(), select.clone());
        let (again, alive, save_clip) = (Rc::new(again), alive.clone(), save_clip.clone());
        let f: Rc<dyn Fn()> = Rc::new(move || {
            let level = autonomy.get();
            if level == Autonomy::Manual || alive.upgrade().is_none() {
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
                let (state, summary, again, note, select) = (state.clone(), summary.clone(), again.clone(), note.clone(), select.clone());
                off_thread(
                    move || ask(&bin, &input),
                    move |r| {
                        if !state.borrow_mut().answered(session) {
                            // asked about a recording that is over
                            again();
                            return;
                        }
                        if r.as_ref().is_err_and(|e| e == no_director()) {
                            // it is not (or no more) the command: off
                            select(Autonomy::Manual);
                            note.set_label(no_director());
                            return;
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
            let Some(window) = next_judgement(&s2.lines, &mut s2.judged, s2.last_chapter) else { return };
            let times: Vec<f64> = window.now.iter().filter_map(|v| v["at_s"].as_f64()).collect();
            st.busy = true;
            let (session, recording) = (st.session, st.target());
            drop(st);
            let (state, allow_marks, note, autonomy, again) = (state.clone(), allow_marks.clone(), note.clone(), autonomy.clone(), again.clone());
            let (proposal_row, done_row, add_history, select) = (proposal_row.clone(), done_row.clone(), add_history.clone(), select.clone());
            let save_clip = save_clip.clone();
            off_thread(
                move || ask(&bin, &window.question()),
                move |r| {
                    if !state.borrow_mut().answered(session) {
                        // asked about a recording that is over: its answer is not this one's
                        again();
                        return;
                    }
                    let v = match r {
                        Ok(v) => v,
                        Err(e) if e == no_director() => {
                            // it is not (or no more) the command: off
                            select(Autonomy::Manual);
                            note.set_label(&e);
                            return;
                        }
                        Err(e) => {
                            note.set_label(&trf("The local model did not answer: {why}", &[("why", e)]));
                            return;
                        }
                    };
                    note.set_label("");
                    let Some((at, title)) = chapter_of(&v, &times) else {
                        again();
                        return;
                    };
                    state.borrow_mut().last_chapter = at;
                    if autonomy.get() == Autonomy::Acts && allow_marks.is_active() {
                        let (done_row, add_history, t2, title) = (done_row.clone(), add_history.clone(), title.clone(), title.clone());
                        let (r1, r2, save_clip) = (recording.clone(), recording, save_clip.clone());
                        off_thread(
                            move || call_engine("record.mark", for_recording(json!({"label": t2, "at_s": at}), &r1)),
                            move |r| match r {
                                Ok(_) => {
                                    done_row(at, title.clone(), r2);
                                    add_history(trf("Marked alone at {time}: {title}", &[("time", clock(at)), ("title", title)]));
                                    save_clip(session);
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
    {
        let (state, pump) = (state.clone(), pump.clone());
        *after.borrow_mut() = Some(Rc::new(move |on: bool| {
            if on {
                let p = pump.borrow().clone();
                if let Some(p) = p {
                    p();
                }
            } else {
                state.borrow_mut().lines.clear();
            }
        }));
    }
    // what the captions hear during a recording
    {
        let (state, pump, proposals, no_proposal) = (state.clone(), pump.clone(), proposals.clone(), no_proposal.clone());
        let (done, no_done, autonomy, turning, alive) = (done.clone(), no_done.clone(), autonomy.clone(), turning.clone(), alive.clone());
        let (recount, scene_check) = (recount.clone(), scene_check.clone());
        crate::captions::on_line(move |id, recording, at, text| {
            // off (and not being turned on), or the page is gone: what is said is not even kept
            if !turning.keeps_lines(alive.upgrade().is_some(), autonomy.get()) {
                return;
            }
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
                    recount();
                }
                st.lines.push((at, text.to_string()));
            }
            scene_check(at, text);
            let p = pump.borrow().clone();
            if let Some(p) = p {
                p();
            }
        });
    }
    // the captions' state, as it changes
    {
        let (state, proposals, no_proposal) = (state.clone(), proposals.clone(), no_proposal.clone());
        let (done, no_done, autonomy, recount) = (done.clone(), no_done.clone(), autonomy.clone(), recount.clone());
        let (reading, alive) = (Rc::new(Cell::new(false)), alive.clone());
        glib::timeout_add_seconds_local(2, move || {
            if alive.upgrade().is_none() {
                return glib::ControlFlow::Break;
            }
            // only while it is on and the captions listen or proposals wait (otherwise there is nothing to keep up to
            // date)
            if autonomy.get() == Autonomy::Manual || (!crate::captions::listening() && proposals.first_child().is_none()) {
                return glib::ControlFlow::Continue;
            }
            if reading.replace(true) {
                return glib::ControlFlow::Continue;
            }
            let (state, proposals, no_proposal, reading) = (state.clone(), proposals.clone(), no_proposal.clone(), reading.clone());
            let (done, no_done, recount) = (done.clone(), no_done.clone(), recount.clone());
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
                        drop(st);
                        recount();
                    }
                },
            );
            glib::ControlFlow::Continue
        });
    }
    {
        let (cap_state, cap_title, cap_line, alive) = (cap_state.clone(), cap_title.clone(), cap_line.clone(), alive.clone());
        let (who_rows, who_note, who_foot) = (who_rows.clone(), who_note.clone(), who_foot.clone());
        let people: RefCell<Vec<(usize, Turns, gtk::DrawingArea)>> = RefCell::default();
        glib::timeout_add_seconds_local(1, move || {
            if alive.upgrade().is_none() {
                return glib::ControlFlow::Break;
            }
            // who is speaking: a row per person heard surely, their turns redrawn each second
            let now = crate::captions::speakers_now(WHO_WINDOW_S);
            let mut rows = people.borrow_mut();
            for (n, turns) in &now {
                if let Some((_, t, area)) = rows.iter().find(|(m, _, _)| m == n) {
                    *t.borrow_mut() = turns.clone();
                    area.queue_draw();
                    continue;
                }
                let t = Rc::new(RefCell::new(turns.clone()));
                let (row, area) = person_row(*n, t.clone());
                who_rows.append(&row);
                rows.push((*n, t, area));
            }
            if now.is_empty() && !rows.is_empty() {
                // a new session: its people start again
                while let Some(c) = who_rows.first_child() {
                    who_rows.remove(&c);
                }
                rows.clear();
            }
            who_note.set_visible(rows.is_empty());
            who_foot.set_visible(!rows.is_empty());
            drop(rows);
            let st = crate::captions::status();
            let on = crate::captions::listening();
            cap_title.set_visible(on);
            cap_line.set_visible(on && st.last_translation.is_some());
            if !on {
                cap_state.set_label(tr("Captions are off: the Director listens through them. Turn them on on the Captions page."));
                return glib::ControlFlow::Continue;
            }
            cap_title.set_label(&captions_title(&st));
            let mut parts = vec![String::from("LFM3-Audio")];
            if let Some(ms) = st.took_ms {
                parts.push(trf("delay {ms} ms", &[("ms", ms.to_string())]));
            }
            let tracks = 1 + st.translations.len();
            parts.push(if tracks == 1 { tr("1 caption track").to_string() } else { trf("{n} caption tracks", &[("n", tracks.to_string())]) });
            cap_state.set_label(&parts.join(" · "));
            if let Some((_, text)) = &st.last_translation {
                cap_line.set_label(&format!("\u{201c}{text}\u{201d}"));
            }
            glib::ControlFlow::Continue
        });
    }
    // the choices kept in Ajustes come back as the person left them, and each change of theirs is kept: what it may deal
    // with, the level beside the switch, and whether it is on (turned on again as by hand: only once the local model
    // answers; one that does not leaves it off, and the person's choice kept)
    {
        let kept = crate::settings::prefs().director;
        allow_marks.set_active(kept.marks);
        allow_clips.set_active(kept.clips);
        allow_scenes.set_active(kept.scenes);
        allow_mutes.set_active(kept.mutes);
        chosen.set(kept.level);
        if kept.on {
            turn_to(kept.level, &select, &note, &turning, &after);
        }
        allow_marks.connect_active_notify(|s| keep_choice(|d| d.marks = s.is_active()));
        allow_clips.connect_active_notify(|s| keep_choice(|d| d.clips = s.is_active()));
        allow_scenes.connect_active_notify(|s| keep_choice(|d| d.scenes = s.is_active()));
        allow_mutes.connect_active_notify(|s| keep_choice(|d| d.mutes = s.is_active()));
    }
    root
}

/// Keeps a change of the Director's choices in Ajustes.
fn keep_choice(f: impl FnOnce(&mut crate::settings::DirectorPrefs)) {
    crate::settings::change(|p| f(&mut p.director));
}

/// A person's turns, as seconds before now (from, to).
type Turns = Rc<RefCell<Vec<(f64, f64)>>>;

/// The window "Who is speaking" shows (s).
const WHO_WINDOW_S: f64 = 120.0;

/// A person's row in "Who is speaking": their mark and name, and their turns over the last [`WHO_WINDOW_S`] (seconds
/// before now: from, to) drawn in their colour (the theme's, by the row's class).
fn person_row(n: usize, turns: Turns) -> (gtk::Box, gtk::DrawingArea) {
    let row = hbox(10);
    let kind = format!("spk-{}", (n - 1) % 4);
    let dot = label(&n.to_string(), &["t11", "semibold", "spk-dot", &kind]);
    dot.set_valign(gtk::Align::Center);
    row.append(&dot);
    let name = label(&crate::captions::person(n), &["t12", "medium"]);
    name.set_size_request(80, -1);
    name.set_xalign(0.0);
    row.append(&name);
    let area = gtk::DrawingArea::new();
    area.add_css_class(&kind);
    area.set_hexpand(true);
    area.set_content_height(8);
    area.set_valign(gtk::Align::Center);
    area.set_draw_func(move |a, cr, w, h| {
        let c = a.color();
        let (w, h) = (f64::from(w), f64::from(h));
        let x = |ago: f64| (w * (1.0 - ago / WHO_WINDOW_S)).clamp(0.0, w);
        // the track, faint; the turns on it
        cr.set_source_rgba(f64::from(c.red()), f64::from(c.green()), f64::from(c.blue()), 0.12);
        cr.rectangle(0.0, h / 2.0 - 1.0, w, 2.0);
        let _ = cr.fill();
        cr.set_source_rgba(f64::from(c.red()), f64::from(c.green()), f64::from(c.blue()), 1.0);
        for (from, to) in turns.borrow().iter() {
            let (x0, x1) = (x(*from), x(*to));
            if x1 - x0 >= 1.0 {
                let r = (h / 2.0).min((x1 - x0) / 2.0);
                cr.new_sub_path();
                cr.arc(x1 - r, h / 2.0, r, -std::f64::consts::FRAC_PI_2, std::f64::consts::FRAC_PI_2);
                cr.arc(x0 + r, h / 2.0, r, std::f64::consts::FRAC_PI_2, 1.5 * std::f64::consts::PI);
                cr.close_path();
                let _ = cr.fill();
            }
        }
    });
    row.append(&area);
    (row, area)
}

/// "Português → English, Español": the language spoken and the ones it is translated into.
fn captions_title(st: &crate::captions::Status) -> String {
    let spoken = crate::captions::language_name(&st.language);
    if st.translations.is_empty() {
        return spoken.to_string();
    }
    let to: Vec<&str> = st.translations.iter().map(|l| crate::captions::language_name(l)).collect();
    format!("{spoken} \u{2192} {}", to.join(", "))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_captions_title_says_the_languages() {
        let st = crate::captions::Status { language: "pt".into(), translations: vec!["en".into(), "es".into()], ..Default::default() };
        assert_eq!(captions_title(&st), "Português \u{2192} English, Español");
        assert_eq!(captions_title(&crate::captions::Status { language: "en".into(), ..Default::default() }), "English");
    }

    /// A sentence a line.
    fn lines(at: &[f64]) -> Vec<(f64, String)> {
        at.iter().map(|t| (*t, format!("fala {t}."))).collect()
    }

    fn names(n: &[&str]) -> Vec<String> {
        n.iter().map(|s| s.to_string()).collect()
    }

    /// A scene is asked for only by a cue followed by its whole name (accents, case and punctuation aside, "+" said
    /// "mais"/"e", a part in brackets left out when the rest is one scene's only); the longest name said wins; two
    /// scenes said alike, none.
    #[test]
    fn a_scene_named_after_a_cue_is_the_one_asked() {
        let n = names(&["Abertura", "Câmera + tela", "Só tela", "Conversa (2 pessoas)", "Cena 2"]);
        assert_eq!(scene_asked("agora troca para a câmera mais tela, por favor", &n), Some(1));
        assert_eq!(scene_asked("Vamos pra SÓ TELA.", &n), Some(2));
        assert_eq!(scene_asked("muda para conversa", &n), Some(3), "the part in brackets may be left out");
        assert_eq!(scene_asked("muda para conversa 2 pessoas", &n), Some(3));
        assert_eq!(scene_asked("troca para a cena 2", &n), Some(4));
        assert_eq!(scene_asked("mostra a câmera e tela", &n), Some(1));
        assert_eq!(scene_asked("ok, switch to Abertura now", &n), Some(0));
        assert_eq!(scene_asked("a câmera mais tela está ótima", &n), None, "no cue: nothing asked");
        assert_eq!(scene_asked("troca para câmera", &n), None, "part of a name is not the name");
        assert_eq!(scene_asked("vamos para telas", &n), None, "a longer word is another word");
        assert_eq!(scene_asked("troca para", &n), None);
        assert_eq!(scene_asked("", &n), None);
        let long = names(&["Só tela", "Só tela grande"]);
        assert_eq!(scene_asked("vai pra só tela grande", &long), Some(1), "the longest name said");
        assert_eq!(scene_asked("vai pra só tela agora", &long), Some(0));
        assert_eq!(scene_asked("troca para tela", &names(&["Tela", "tela"])), None, "two scenes said alike");
        let pair = names(&["Conversa (2)", "Conversa (3)"]);
        assert_eq!(scene_asked("troca para conversa", &pair), None, "a short form two scenes share");
        assert_eq!(scene_asked("troca para conversa 3", &pair), Some(1));
        assert_eq!(scene_asked("troca para o jogo", &names(&["", "  "])), None, "names of nothing");
    }

    /// Approving a scene is approving that scene of that recording: not what took its place in a collection reordered,
    /// renamed or cut meanwhile, not a scene of the next recording, not one left out, nor anything once none records.
    #[test]
    fn an_approval_is_for_that_scene_of_that_recording_only() {
        let started = names(&["Abertura", "Só tela", "Conversa"]);
        let index = vec![Ok(0), Ok(1), Err("gone".to_string())];
        let list = |recording: u64, now: &[&str]| SceneList { recording, scenes: recorded_scenes(&started, &names(now), &index), on_air: Some(0) };
        let ask = SceneAsk { recording: 3, place: 1, name: "Só tela".into() };
        let same = list(3, &["Abertura", "Só tela", "Conversa"]);
        assert_eq!(same.scenes, vec![("Abertura".to_string(), true), ("Só tela".to_string(), true), ("Conversa".to_string(), false)]);
        assert_eq!(ask.place_in(Some(&same)), Ok(1));
        assert!(ask.place_in(None).is_err(), "nothing records");
        assert!(ask.place_in(Some(&list(4, &["Abertura", "Só tela", "Conversa"]))).is_err(), "another recording, of the same scenes");
        assert!(ask.place_in(Some(&list(3, &["Só tela", "Abertura", "Conversa"]))).is_err(), "reordered");
        assert!(ask.place_in(Some(&list(3, &["Abertura", "Banco", "Conversa"]))).is_err(), "renamed");
        assert!(ask.place_in(Some(&list(3, &["Abertura", "Conversa"]))).is_err(), "removed");
        assert!(ask.place_in(Some(&list(3, &["Abertura"]))).is_err(), "cut short");
        assert!(ask.place_in(Some(&list(3, &["Nova", "Abertura", "Só tela", "Conversa"]))).is_err(), "pushed down");
        let other = SceneAsk { place: 0, ..ask.clone() };
        assert!(other.place_in(Some(&same)).is_err(), "another place than its name's");
        let gone = SceneAsk { place: 2, name: "Conversa".into(), ..ask.clone() };
        assert!(gone.place_in(Some(&same)).is_err(), "left out of the recording");
        assert!(SceneAsk { place: 9, ..ask }.place_in(Some(&same)).is_err());
    }

    /// The same scene is proposed again only [`SCENE_COOLDOWN_S`] after it was; another scene at once; an earlier moment
    /// is another recording.
    #[test]
    fn a_scene_is_not_proposed_again_too_soon() {
        let mut a = SceneAsks::default();
        assert!(a.allow(1, 10.0));
        assert!(!a.allow(1, 15.0), "the same scene again too soon");
        assert!(a.allow(2, 16.0), "another scene");
        assert!(a.allow(1, 17.0), "the first again: it is not the last one asked");
        assert!(!a.allow(1, 30.0));
        assert!(a.allow(1, 37.5), "{} s after it was proposed", 37.5 - 17.0);
        assert!(a.allow(1, 5.0), "an earlier moment: another recording");
    }

    /// The Studio's strip says the level and the proposals waiting, and hears each change once.
    #[test]
    fn the_strip_hears_the_level_and_the_proposals() {
        let line = state_line(Autonomy::Proposes, 0);
        assert!(line.contains(tr("proposes")) && !line.contains(" · 0"), "{line}");
        assert!(state_line(Autonomy::Acts, 1).ends_with(tr("1 proposal")));
        assert!(state_line(Autonomy::Manual, 3).ends_with(&trf("{n} proposals", &[("n", "3".into())])));
        let heard = Rc::new(RefCell::new(Vec::new()));
        let h = heard.clone();
        on_state(move |l, n| h.borrow_mut().push((l, n)));
        tell_state(Autonomy::Proposes, 2);
        tell_state(Autonomy::Proposes, 2);
        tell_state(Autonomy::Proposes, 0);
        assert_eq!(*heard.borrow(), vec![(Autonomy::Manual, 0), (Autonomy::Proposes, 2), (Autonomy::Proposes, 0)]);
        assert_eq!(state(), (Autonomy::Proposes, 0));
    }

    /// A kalango-agente without the `diretor` command (KalangoOS's main one, an older one) answers nothing the Director
    /// can read: the page says what it needs, never a parser's error ("EOF while parsing…"). One that answers like the
    /// command is read.
    #[test]
    fn a_kalango_agente_without_the_director_is_said_plainly() {
        let dir = std::env::temp_dir().join(format!("kalango-cast-director-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let stand_in = |name: &str, body: &str| {
            let p = dir.join(name);
            cast_core::fork::write_program(&p, format!("#!/bin/sh\ncat > /dev/null\n{body}\n")).unwrap();
            p
        };
        let q = json!({"antes": [], "agora": [{"at_s": 1.0, "texto": "oi"}]});
        let questions = dir.join("perguntas");
        for bin in [PathBuf::from("/bin/true"), stand_in("texto", "echo Olá, sou um agente"), stand_in("lista", "echo '[1]'")] {
            assert_eq!(ask_in(&questions, &bin, &std::fs::File::open(&bin).unwrap(), &q), Err(no_director().to_string()), "{}", bin.display());
        }
        // one that failed (an error, killed) failed this time: it is not "no command"
        for bin in [PathBuf::from("/bin/false"), stand_in("morto", "kill -9 $$")] {
            assert_eq!(ask_in(&questions, &bin, &std::fs::File::open(&bin).unwrap(), &q), Err(director_failed().to_string()), "{}", bin.display());
        }
        let real = stand_in("diretor", "echo '{\"novo\": false}'");
        assert_eq!(ask_in(&questions, &real, &std::fs::File::open(&real).unwrap(), &q), Ok(json!({"novo": false})));
        assert_eq!(std::fs::read_dir(&questions).unwrap().count(), 0, "no question left behind");
        assert!(!no_director().contains("EOF"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A stand-in kalango-agente like KalangoOS's published one: every call is logged, and a word it does not know is a
    /// request to the general agent (it says so). `marked`: its file carries the mark of the `diretor` command.
    fn logging_agente(dir: &Path, name: &str, marked: bool) -> (PathBuf, PathBuf) {
        let (bin, log) = (dir.join(name), dir.join(format!("{name}.log")));
        let mark = if marked { "# kalango-agente:comando:diretor\n" } else { "" };
        let answer = if marked { r#"[ "$1" = diretor ] && { cat > /dev/null; echo '{"gerado": true, "novo": false}'; exit 0; }"# } else { "" };
        cast_core::fork::write_program(
            &bin,
            format!("#!/bin/sh\n{mark}echo \"$*\" >> '{}'\n{answer}\necho 'general agent: request \"'\"$*\"'\"'\n", log.display()),
        )
        .unwrap();
        (bin, log)
    }

    /// Whether a kalango-agente has the `diretor` command is read from its file, never found by running it (one without
    /// the command would take the word as a request to the system's general agent, with its tools).
    #[test]
    fn a_kalango_agente_is_never_run_to_find_the_director() {
        let dir = std::env::temp_dir().join(format!("kalango-cast-director-probe-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let (plain, plain_log) = logging_agente(&dir, "publicado", false);
        let (marked, marked_log) = logging_agente(&dir, "integracao", true);
        assert!(!answers_director(&plain), "no mark: it has not");
        assert!(answers_director(&marked), "the mark");
        assert!(!answers_director(Path::new("/bin/true")), "a program without it");
        assert!(!answers_director(&dir.join("nada")), "none there");
        assert!(!plain_log.exists() && !marked_log.exists(), "neither was run");
        // the question the integration's Director asks the model, in its program, is a mark too
        let integration = dir.join("integracao-c4268ab");
        std::fs::write(&integration, b"\x7fELF...Someone is recording a video. Does B start a NEW main subject, different from A's?...").unwrap();
        assert!(answers_director(&integration));
        assert!(contains(b"abcabd", b"abd") && !contains(b"abcab", b"abd") && contains(b"x", b""));
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The real programs: KalangoOS's published kalango-agente (0.1.2: no `diretor`) is not taken as having it; the
    /// one of the Kalango Cast integration (cast-integracao c4268ab) is.
    #[test]
    #[ignore = "needs both programs: KALANGO_AGENTE_PUBLICADO and KALANGO_AGENTE_INTEGRACAO"]
    fn the_real_kalango_agentes_are_told_apart() {
        let path = |v: &str| PathBuf::from(std::env::var_os(v).expect(v));
        let t0 = Instant::now();
        assert!(!answers_director(&path("KALANGO_AGENTE_PUBLICADO")));
        assert!(answers_director(&path("KALANGO_AGENTE_INTEGRACAO")));
        eprintln!("both read in {:?}", t0.elapsed());
    }

    /// The program changes on disk mid-session (an update, a downgrade): the file at the path is looked at again before
    /// it runs, and one without the command never runs — replaced atomically or rewritten in place. One whose answer is
    /// not the command's is not run again. A mark far into a big program is found.
    #[test]
    fn a_program_changed_on_disk_is_looked_at_again_before_it_runs() {
        let dir = std::env::temp_dir().join(format!("kalango-cast-director-swap-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let questions = dir.join("perguntas");
        let q = json!({"antes": [{"at_s": 0.0, "texto": "a"}], "agora": [{"at_s": 4.0, "texto": "b"}]});
        let calls = |log: &Path| std::fs::read_to_string(log).unwrap_or_default().lines().count();
        // replaced atomically by one without the command (rename over the path)
        let (bin, bin_log) = logging_agente(&dir, "agente", true);
        assert!(director_support(&bin));
        assert_eq!(ask_at(&questions, &bin, &q), Ok(json!({"gerado": true, "novo": false})));
        assert_eq!(calls(&bin_log), 1);
        let (old, old_log) = logging_agente(&dir, "publicado", false);
        std::fs::rename(&old, &bin).unwrap();
        assert_eq!(ask_at(&questions, &bin, &q), Err(no_director().to_string()));
        assert_eq!((calls(&bin_log), calls(&old_log)), (1, 0), "the one without the command never ran");
        assert_eq!(director_known(&bin), Some(false));
        // rewritten in place (the same inode) without the mark
        let (inplace, inplace_log) = logging_agente(&dir, "no-lugar", true);
        assert!(director_support(&inplace));
        let body = std::fs::read_to_string(&inplace).unwrap().replace("# kalango-agente:comando:diretor\n", "");
        std::fs::write(&inplace, body).unwrap();
        assert_eq!(ask_at(&questions, &inplace, &q), Err(no_director().to_string()));
        assert_eq!(calls(&inplace_log), 0, "changed in place: looked at again, not run");
        // a program with the mark whose answer is not the command's: run once, never again
        let (liar, liar_log) = logging_agente(&dir, "mentiroso", true);
        std::fs::write(&liar, format!("#!/bin/sh\n# kalango-agente:comando:diretor\necho \"$*\" >> '{}'\necho texto\n", liar_log.display())).unwrap();
        assert_eq!(ask_at(&questions, &liar, &q), Err(no_director().to_string()));
        assert_eq!(ask_at(&questions, &liar, &q), Err(no_director().to_string()));
        assert_eq!(calls(&liar_log), 1, "not run again");
        // what runs is the very file looked at, by its descriptor: replaced right after the look, the old one runs
        let (looked, looked_log) = logging_agente(&dir, "olhado", true);
        let opened = std::fs::File::open(&looked).unwrap();
        let (other, other_log) = logging_agente(&dir, "outro", false);
        std::fs::rename(&other, &looked).unwrap();
        assert_eq!(ask_in(&questions, &looked, &opened, &q), Ok(json!({"gerado": true, "novo": false})));
        assert_eq!((calls(&looked_log), calls(&other_log)), (1, 0), "the file looked at ran, not the one now at the path");
        // an exec that fails says why, never that the model took too long
        let not_a_program = dir.join("nao-programa");
        std::fs::write(&not_a_program, b"\x00\x01 nada").unwrap();
        let e = ask_in(&questions, &not_a_program, &std::fs::File::open(&not_a_program).unwrap(), &q).unwrap_err();
        assert!(e.starts_with(tr("The local model could not be started: {why}").split('{').next().unwrap()), "{e}");
        // the mark 1 MB into the program
        let big = dir.join("grande");
        let mut data = vec![b'x'; 1 << 20];
        data.extend_from_slice(b"kalango-agente:comando:diretor");
        std::fs::write(&big, data).unwrap();
        assert!(answers_director(&big));
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The bytes that run are the bytes that were checked: a program rewritten in place after it was looked at (to a
    /// version without the command, the same size) runs as it was looked at from the copy already made, and the next
    /// question looks again (its file changed) and runs nothing. (A read during a rewrite can see half of each version;
    /// what matters is that what runs is the copy that was checked, never the file on disk.)
    #[test]
    fn the_bytes_that_run_are_the_bytes_that_were_checked() {
        use std::os::unix::fs::FileExt as _;
        let dir = std::env::temp_dir().join(format!("kalango-cast-director-race-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let (bin, log) = (dir.join("agente"), dir.join("log"));
        let version = |mark: &str, who: &str| {
            format!("#!/bin/sh\nW={who} # {mark}\necho $W >> '{}'\ncat > /dev/null\necho '{{\"novo\": false}}'\n", log.display()).into_bytes()
        };
        let (marked, unmarked) = (version("kalango-agente:comando:diretor", "A"), version("xxxxxxxxxxxxxxxxxxxxxxxxxxxxxx", "B"));
        assert_eq!(marked.len(), unmarked.len());
        cast_core::fork::write_program(&bin, &marked).unwrap();
        let questions = dir.join("perguntas");
        let q = json!({"antes": [{"at_s": 0.0, "texto": "a"}], "agora": [{"at_s": 4.0, "texto": "b"}]});
        let checked = director_program(&bin).expect("it has the command");
        // rewritten in place, after the look
        std::fs::OpenOptions::new().write(true).open(&bin).unwrap().write_all_at(&unmarked, 0).unwrap();
        assert_eq!(ask_in(&questions, &bin, &checked, &q), Ok(json!({"novo": false})));
        assert_eq!(std::fs::read_to_string(&log).unwrap(), "A\n", "the copy that was checked ran");
        assert_eq!(ask_at(&questions, &bin, &q), Err(no_director().to_string()), "the file changed: looked at again");
        assert_eq!(std::fs::read_to_string(&log).unwrap(), "A\n", "the unmarked version never ran");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A failure of a program with the command (it crashed, it was killed) is a failure this time: it is asked again
    /// with the next lines, and the page does not say it has no command.
    #[test]
    fn a_failure_this_time_is_not_a_missing_command() {
        let dir = std::env::temp_dir().join(format!("kalango-cast-director-failed-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let (bin, log) = (dir.join("agente"), dir.join("log"));
        let count = dir.join("n");
        // the first call is killed; the next ones answer as the command does
        cast_core::fork::write_program(&bin,
            format!(
                "#!/bin/sh\n# kalango-agente:comando:diretor\necho x >> '{}'\ncat > /dev/null\nif [ ! -e '{}' ]; then touch '{}'; kill -9 $$; fi\necho '{{\"novo\": false}}'\n",
                log.display(),
                count.display(),
                count.display()
            ),
        ).unwrap();
        let questions = dir.join("perguntas");
        let q = json!({"antes": [{"at_s": 0.0, "texto": "a"}], "agora": [{"at_s": 4.0, "texto": "b"}]});
        assert_eq!(ask_at(&questions, &bin, &q), Err(director_failed().to_string()));
        assert_eq!(director_known(&bin), Some(true), "still known to have the command");
        assert_eq!(ask_at(&questions, &bin, &q), Ok(json!({"novo": false})), "asked again");
        assert_eq!(std::fs::read_to_string(&log).unwrap().lines().count(), 2);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The copy that runs is sealed: it cannot be written, shrunk or grown, nor its seals changed. The very file
    /// `director_program` gives (the one `ask_at` runs) is the one checked.
    #[test]
    fn the_copy_that_runs_is_sealed() {
        use std::os::fd::AsRawFd as _;
        use std::os::unix::fs::FileExt as _;
        let dir = std::env::temp_dir().join(format!("kalango-cast-director-seal-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let bin = dir.join("kalango-agente");
        cast_core::fork::write_program(&bin, "#!/bin/sh\n# kalango-agente:comando:diretor\necho oi\n").unwrap();
        let f = director_program(&bin).expect("it has the command");
        let _ = std::fs::remove_dir_all(&dir);
        // SAFETY: fcntl F_GET_SEALS on our own valid descriptor
        let seals = unsafe { libc::fcntl(f.as_raw_fd(), libc::F_GET_SEALS) };
        let all = libc::F_SEAL_WRITE | libc::F_SEAL_SHRINK | libc::F_SEAL_GROW | libc::F_SEAL_SEAL;
        assert_eq!(seals & all, all, "{seals:#x}");
        assert!(f.write_at(b"X", 0).is_err(), "no write");
        assert!(f.set_len(3).is_err() && f.set_len(100).is_err(), "no shrink, no grow");
        let mut buf = [0u8; 9];
        f.read_at(&mut buf, 0).unwrap();
        assert_eq!(&buf, b"#!/bin/sh");
    }

    /// Asked from several threads at once (two pages, a page and a test), the Director's command runs one at a time:
    /// never two model servers.
    #[test]
    fn the_director_is_asked_one_question_at_a_time() {
        let dir = std::env::temp_dir().join(format!("kalango-cast-director-one-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let (bin, log) = (dir.join("kalango-agente"), dir.join("log"));
        let busy = dir.join("busy");
        std::fs::write(
            &bin,
            format!(
                "#!/bin/sh\n# kalango-agente:comando:diretor\ncat > /dev/null\nmkdir '{b}' 2>/dev/null || echo overlap >> '{l}'\necho in >> '{l}'\nsleep 0.2\nrmdir '{b}' 2>/dev/null\necho '{{\"novo\": false}}'\n",
                b = busy.display(),
                l = log.display()
            ),
        ).unwrap();
        let questions = dir.join("q");
        std::fs::create_dir_all(&questions).unwrap();
        let askers: Vec<_> = (0..4)
            .map(|_| {
                let (q, bin) = (questions.clone(), bin.clone());
                std::thread::spawn(move || ask_at(&q, &bin, &json!({"antes": [], "agora": []})))
            })
            .collect();
        for a in askers {
            assert_eq!(a.join().unwrap(), Ok(json!({"novo": false})));
        }
        let log = std::fs::read_to_string(&log).unwrap();
        assert_eq!(log.lines().filter(|l| *l == "in").count(), 4, "{log}");
        assert!(!log.contains("overlap"), "two at once: {log}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A FIFO or a device at the program's path is never read (nor waited on): the answer is "no", at once.
    #[test]
    fn a_fifo_or_a_device_is_not_a_program() {
        use std::os::unix::fs::OpenOptionsExt as _;
        let dir = std::env::temp_dir().join(format!("kalango-cast-director-fifo-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let fifo = dir.join("kalango-agente");
        let c = std::ffi::CString::new(fifo.as_os_str().as_encoded_bytes()).unwrap();
        // SAFETY: mkfifo with a NUL-terminated path we own
        assert_eq!(unsafe { libc::mkfifo(c.as_ptr(), 0o600) }, 0);
        // nobody writing: opening it never waits (looked at on another thread, given 5 s)
        let look_at = |p: PathBuf| {
            let (tx, rx) = std::sync::mpsc::channel();
            std::thread::spawn(move || tx.send(director_support(&p)));
            rx.recv_timeout(Duration::from_secs(5)).expect("never waits on a FIFO")
        };
        assert!(!look_at(fifo.clone()));
        // someone writing a script with the mark into it: still not a program (only a regular file is read)
        let writer = {
            let fifo = fifo.clone();
            std::thread::spawn(move || {
                use std::io::Write as _;
                let Ok(mut w) = std::fs::OpenOptions::new().write(true).open(&fifo) else { return };
                let _ = w.write_all(b"#!/bin/sh\n# kalango-agente:comando:diretor\necho oi\n");
            })
        };
        std::thread::sleep(Duration::from_millis(100));
        assert!(!look_at(fifo.clone()));
        // (the writer, if nothing opened the FIFO to read, is let go)
        let _ = std::fs::OpenOptions::new().read(true).custom_flags(libc::O_NONBLOCK).open(&fifo);
        writer.join().unwrap();
        // a device: never read
        let t0 = Instant::now();
        assert!(!look_at(PathBuf::from("/dev/zero")));
        assert!(t0.elapsed() < Duration::from_secs(1), "{:?}", t0.elapsed());
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A program (ELF) runs without its copy's descriptor: what it starts (the model's server) never holds it. The mark
    /// is found across the 1 MB pieces the copy is read in.
    /// F19: a program run by its descriptor gets the command's environment, as one run by name does — above all the
    /// app's model sockets ([`crate::model_servers::for_agent`]): std sets the environment only after the steps before
    /// exec, so the Director's and Ctrl+K's kalango-agente got the app's own, started its llama-server at the person's
    /// socket, and the server outlived the app.
    #[test]
    fn a_program_run_by_its_descriptor_gets_the_commands_environment() {
        let env = sealed_copy(&std::fs::read("/usr/bin/env").unwrap()).unwrap();
        let printed = |cmd: Command| -> Vec<String> {
            let mut cmd = by_descriptor(cmd, &env, Path::new("env"), &[]);
            String::from_utf8_lossy(&cast_core::fork::output(&mut cmd).unwrap().stdout).lines().map(str::to_string).collect()
        };
        let mut cmd = Command::new("env");
        cmd.env("KALANGO_TEST_ENV", "chegou").env_remove("HOME");
        let got = printed(cmd);
        assert!(got.iter().any(|l| l == "KALANGO_TEST_ENV=chegou"), "{got:?}");
        assert!(!got.iter().any(|l| l.starts_with("HOME=")), "a variable taken out stays out");
        assert!(got.iter().any(|l| l.starts_with("PATH=")), "the rest is this process's");
        // what the app's agents are given, as the Director's gets it
        let mut given = Command::new("env");
        crate::model_servers::for_agent(&mut given);
        let given: Vec<String> = given.get_envs().filter_map(|(k, v)| Some(format!("{}={}", k.to_str()?, v?.to_str()?))).collect();
        let mut env_of_program = program_command(&env, Path::new("env"), &[]);
        let got: Vec<String> =
            String::from_utf8_lossy(&cast_core::fork::output(&mut env_of_program).unwrap().stdout).lines().map(str::to_string).collect();
        for kv in &given {
            assert!(got.contains(kv), "{kv} did not reach the agent: {got:?}");
        }
        if crate::model_servers::folder().is_some() && std::env::var_os("KALANGO_MODELO_SOCKET").is_none() {
            assert!(given.iter().any(|kv| kv.starts_with("KALANGO_MODELO_SOCKET=")) || shared_text_model_answers(), "{given:?}");
        }
    }

    /// Whether a server answers at the person's text-model socket (then it is used, not one of the app's).
    fn shared_text_model_answers() -> bool {
        std::env::var_os("XDG_RUNTIME_DIR")
            .is_some_and(|r| std::os::unix::net::UnixStream::connect(Path::new(&r).join("kalango/modelo.sock")).is_ok())
    }

    #[test]
    fn what_the_program_starts_never_holds_its_copy() {
        let dir = std::env::temp_dir().join(format!("kalango-cast-director-fd-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        // /bin/sh (an ELF program), copied and sealed like a kalango-agente, lists its descriptors and its child's
        let sh = sealed_copy(&std::fs::read("/bin/sh").unwrap()).unwrap();
        let out = dir.join("fds");
        let script = format!("ls -l /proc/$$/fd > '{0}'; sh -c 'ls -l /proc/$$/fd' >> '{0}'", out.display());
        let status = cast_core::fork::status(&mut program_command(&sh, Path::new("/bin/sh"), &["-c", &script])).unwrap();
        assert!(status.success());
        let fds = std::fs::read_to_string(&out).unwrap();
        assert!(!fds.contains("memfd"), "{fds}");
        // nor anything else this process holds without close-on-exec (the GTK renderer's /dev/udmabuf…): a program
        // starts with 0, 1 and 2; a script with its own copy too (its interpreter reads it by name). Each descriptor is
        // told by what it points to, never by its number (with others open in this process, the planted one can get
        // the number the shell uses for the script)
        {
            use std::os::fd::{AsRawFd as _, FromRawFd as _, OwnedFd};
            let marker = dir.join("descritor-plantado");
            std::fs::write(&marker, b"").unwrap();
            let opened = std::fs::File::open(&marker).unwrap();
            // SAFETY: dup of our own valid descriptor (without close-on-exec, as a library's might be)
            let leaky = unsafe { OwnedFd::from_raw_fd(libc::dup(opened.as_raw_fd())) };
            let marker = marker.display().to_string();
            // (descriptor, what it points to), from `ls -l /proc/<shell>/fd`
            let listed = |mut cmd: Command| -> Vec<(String, String)> {
                let out = cast_core::fork::output(&mut cmd).unwrap();
                String::from_utf8_lossy(&out.stdout)
                    .lines()
                    .filter_map(|l| l.split_once(" -> ").map(|(a, b)| (a.split_whitespace().last().unwrap_or("").to_string(), b.to_string())))
                    .collect()
            };
            let fds = listed(program_command(&sh, Path::new("/bin/sh"), &["-c", "ls -l /proc/$$/fd"]));
            assert_eq!(fds.iter().map(|(n, _)| n.as_str()).collect::<Vec<_>>(), ["0", "1", "2"], "{fds:?}");
            let script = sealed_copy(b"#!/bin/sh\nls -l /proc/$$/fd\n").unwrap();
            let fds = listed(program_command(&script, Path::new("kalango-agente"), &[]));
            assert!(fds.iter().all(|(_, to)| *to != marker), "the planted descriptor reached the script: {fds:?}");
            let own = fds.iter().filter(|(n, _)| !["0", "1", "2"].contains(&n.as_str()));
            assert!(own.clone().all(|(_, to)| to.starts_with("/memfd:kalango-agente")), "only the script's own copy: {fds:?}");
            assert!(own.count() >= 1, "the script's copy is there: {fds:?}");
            drop((leaky, opened));
        }
        // the mark across the boundary between two pieces
        let edge = dir.join("borda");
        let mut data = vec![b'x'; (1 << 20) - 10];
        data.extend_from_slice(b"kalango-agente:comando:diretor");
        std::fs::write(&edge, data).unwrap();
        assert!(answers_director(&edge));
        // a program over the cap is not taken
        let huge = dir.join("enorme");
        std::fs::File::create(&huge).unwrap().set_len(PROBE_MAX + 1).unwrap();
        assert!(!answers_director(&huge));
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// What was found is kept for the session: a program without the command is not looked at again while its file
    /// is the same, and one that answered something else than the command is not asked again.
    #[test]
    fn what_was_found_about_the_director_is_kept() {
        let dir = std::env::temp_dir().join(format!("kalango-cast-director-kept-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let (plain, _) = logging_agente(&dir, "publicado", false);
        assert_eq!(director_known(&plain), None);
        assert!(!director_support(&plain));
        assert_eq!(director_known(&plain), Some(false));
        assert!(!director_support(&plain), "kept while the file is the same");
        let (marked, _) = logging_agente(&dir, "integracao", true);
        assert!(director_support(&marked));
        forget_director(&marked);
        assert_eq!(director_known(&marked), Some(false), "it answered something else: never asked again");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The page with a kalango-agente like KalangoOS's published one (no `diretor`; an unknown word goes to the general
    /// agent): at a first start (nothing kept) it is off and keeps nothing; captions come during a recording; the person
    /// turns it on ("Proposes", then "Acts within limits"): it stays off and says why; more captions come. That
    /// kalango-agente is never called, not even by a page that comes back with the person's choice kept (on, at "Acts
    /// within limits"). With one that has the command, a first start is off too (nothing asked while captions come) and
    /// turning it on asks it; a choice left on comes back on at its level, asking it.
    #[test]
    #[ignore = "needs a display: DISPLAY (the page is built)"]
    fn the_director_never_calls_a_kalango_agente_without_it() {
        on_gtk(move || {
            // (its own choices from a first start, and the kalango-agente put back however it ends)
            let t = crate::gtk_thread::PageTest::new("director-page");
            let dir = t.dir().to_path_buf();
            let ctx = glib::MainContext::default();
            let spin = |secs: f64| {
                let t0 = Instant::now();
                while t0.elapsed().as_secs_f64() < secs {
                    ctx.iteration(false);
                    std::thread::sleep(Duration::from_millis(5));
                }
            };
            let say = |from: usize, n: usize| {
                for i in from..from + n {
                    crate::captions::tell("1-1", Path::new("/v/aula.mp4"), i as f64 * 4.0, &format!("frase número {i} sobre a horta"));
                }
            };
            let page_text = |page: &gtk::Box| {
                let mut all = Vec::new();
                texts(page.upcast_ref(), &mut all);
                all.join(" | ")
            };
            let (plain, log) = logging_agente(&dir, "publicado", false);
            t.use_agente(&plain);
            let page = super::page();
            assert_eq!(picked(&page), vec![tr("Manual").to_string()], "Manual is the level picked at a first start");
            assert!(page_text(&page).contains(off_note()), "off at start");
            say(0, 12);
            spin(3.0);
            assert!(!log.exists(), "off: never called");
            press(&page, tr("Proposes"));
            spin(2.0);
            assert!(page_text(&page).contains(no_director()), "it says why: {}", page_text(&page));
            say(12, 12);
            spin(3.0);
            press(&page, tr("Acts within limits"));
            say(24, 12);
            spin(3.0);
            assert!(!log.exists(), "turned on twice: still never called ({:?})", std::fs::read_to_string(&log));
            // the page goes (nothing of it keeps listening or asking)
            drop(page);
            spin(0.5);
            // the person's choice is kept as left (on, at the last level picked), though the Director could not turn on
            let kept = crate::settings::prefs().director;
            assert!(kept.on && kept.level == Autonomy::Acts, "the choice as left: {kept:?}");
            // a page that comes back with that choice, with the same kalango-agente: off, it says why, never calls it
            let page = super::page();
            spin(2.0);
            assert_eq!(picked(&page), vec![tr("Manual").to_string()], "off: {}", page_text(&page));
            assert!(page_text(&page).contains(no_director()), "it says why: {}", page_text(&page));
            say(36, 12);
            spin(3.0);
            assert!(!log.exists(), "the choice kept never calls it ({:?})", std::fs::read_to_string(&log));
            drop(page);
            spin(0.5);
            // one with the command, at a first start (nothing kept): off (Manual picked, nothing asked while captions
            // come); turning it on asks it
            let (marked, marked_log) = logging_agente(&dir, "integracao", true);
            t.use_agente(&marked);
            t.choices_in("primeira.json");
            let page = super::page();
            assert_eq!(picked(&page), vec![tr("Manual").to_string()], "Manual is the level picked at a first start");
            assert!(page_text(&page).contains(off_note()), "off at start");
            say(48, 12);
            spin(3.0);
            assert!(!marked_log.exists(), "off at start, with a kalango-agente that has the command too: never asked");
            press(&page, tr("Proposes"));
            spin(2.0);
            say(60, 12);
            spin(5.0);
            let calls = std::fs::read_to_string(&marked_log).unwrap_or_default();
            assert!(calls.lines().any(|l| l == "diretor"), "asked: {calls:?}");
            assert!(calls.lines().all(|l| l == "diretor"), "only the command: {calls:?}");
            press(&page, tr("Manual"));
            drop(page);
            spin(1.0);
            assert!(!crate::settings::prefs().director.on, "Manual picked last: kept off");
            // the first choices again (left on, at "Acts within limits"): with this one the page comes back on at that
            // level, once it has shown it answers, and asks it only the command
            std::fs::remove_file(&marked_log).unwrap();
            t.choices_in("ajustes.json");
            let page = super::page();
            spin(2.0);
            assert_eq!(picked(&page), vec![tr("Acts within limits").to_string()], "back on, as left: {}", page_text(&page));
            assert!(!page_text(&page).contains(off_note()), "{}", page_text(&page));
            say(80, 12);
            spin(5.0);
            let calls = std::fs::read_to_string(&marked_log).unwrap_or_default();
            assert!(calls.lines().any(|l| l == "diretor") && calls.lines().all(|l| l == "diretor"), "asked the command: {calls:?}");
            drop(page);
            spin(1.0);
        });
    }

    /// A scene named aloud after a cue, while a recording with scenes runs and the Director proposes with "Switch scene"
    /// allowed: a proposal (never a switch on its own), once for a while; the scene on the air or one left out of the
    /// recording is not proposed; "Approve" switches through the Studio, "Not now" does not; the strip hears the count.
    #[test]
    #[ignore = "needs a display: DISPLAY (the page is built)"]
    fn a_scene_named_aloud_is_proposed_and_switched_once_approved() {
        on_gtk(move || {
            // (its own choices from a first start, and the kalango-agente put back however it ends)
            let t = crate::gtk_thread::PageTest::new("director-scenes");
            let dir = t.dir().to_path_buf();
            let ctx = glib::MainContext::default();
            let spin = |secs: f64| {
                let t0 = Instant::now();
                while t0.elapsed().as_secs_f64() < secs {
                    ctx.iteration(false);
                    std::thread::sleep(Duration::from_millis(5));
                }
            };
            let page_text = |page: &gtk::Box| {
                let mut all = Vec::new();
                texts(page.upcast_ref(), &mut all);
                all.join(" | ")
            };
            let (marked, _log) = logging_agente(&dir, "cenas", true);
            t.use_agente(&marked);
            let switched = Rc::new(RefCell::new(Vec::new()));
            let recording = Rc::new(Cell::new(true));
            {
                let (sw, rec) = (switched.clone(), recording.clone());
                set_scene_hooks(SceneHooks {
                    scenes: Box::new(move || {
                        rec.get().then(|| SceneList {
                            recording: 1,
                            scenes: vec![("Abertura".into(), true), ("Só tela".into(), true), ("Câmera".into(), false), ("Conversa".into(), true)],
                            on_air: Some(0),
                        })
                    }),
                    switch: Box::new(move |ask: &SceneAsk| {
                        sw.borrow_mut().push((ask.recording, ask.place, ask.name.clone()));
                        Ok(())
                    }),
                });
                recording_is(Some(1));
            }
            let page = super::page();
            let allow = {
                fn find(w: &gtk::Widget) -> Option<gtk::Switch> {
                    if let Some(s) = w.downcast_ref::<gtk::Switch>().filter(|s| s.widget_name() == "dir-scenes") {
                        return Some(s.clone());
                    }
                    let mut c = w.first_child();
                    while let Some(x) = c {
                        if let Some(s) = find(&x) {
                            return Some(s);
                        }
                        c = x.next_sibling();
                    }
                    None
                }
                find(page.upcast_ref()).expect("the Switch scene permission")
            };
            let say = |at: f64, text: &str| crate::captions::tell("9-9", Path::new("/v/cenas.mp4"), at, text);
            press(&page, tr("Proposes"));
            spin(2.0);
            assert_eq!(state().0, Autonomy::Proposes);
            say(4.0, "agora troca para só tela");
            spin(0.3);
            assert_eq!(state().1, 0, "not allowed (as drawn): nothing proposed");
            allow.set_active(true);
            say(8.0, "agora troca para só tela");
            spin(0.3);
            assert_eq!(state(), (Autonomy::Proposes, 1));
            let shown = trf("Switch to “{scene}”", &[("scene", "Só tela".into())]);
            assert!(page_text(&page).contains(&shown), "{}", page_text(&page));
            say(12.0, "troca pra só tela de novo");
            say(13.0, "vamos para abertura");
            say(14.0, "mostra a câmera");
            spin(0.3);
            assert_eq!(state().1, 1, "the same again too soon, the one on the air, one not recorded: none more");
            assert!(page_text(&page)
                .contains(&trf("Heard “{scene}”, a scene that is not in this recording: not proposed", &[("scene", "Câmera".into())])));
            assert!(switched.borrow().is_empty(), "never a switch on its own");
            press(&page, tr("Approve"));
            assert_eq!(*switched.borrow(), vec![(1, 1, "Só tela".to_string())]);
            assert_eq!(state().1, 0);
            assert!(page_text(&page).contains(&trf("Switched to “{scene}” (approved by you)", &[("scene", "Só tela".into())])));
            // "Not now" switches nothing; a newer ask takes the older one's place
            say(40.0, "troca para só tela");
            say(41.0, "switch to Abertura");
            spin(0.3);
            assert_eq!(state().1, 1, "on the air: Abertura is not proposed, Só tela stays");
            say(42.0, "vamos pra conversa");
            spin(0.3);
            assert_eq!(state().1, 1, "the newer ask takes the older one's place");
            assert!(page_text(&page).contains(&trf("Switch to “{scene}”", &[("scene", "Conversa".into())])));
            assert!(!page_text(&page).contains(&shown));
            recording.set(false);
            say(70.0, "troca para só tela");
            spin(0.3);
            assert_eq!(state().1, 1, "no recording with scenes: nothing more proposed");
            press(&page, tr("Not now"));
            assert_eq!((switched.borrow().len(), state().1), (1, 0), "not now: nothing switched");
            // a proposal goes with its recording (over, or another started), with the permission, and with the Director
            recording.set(true);
            let propose = |at: f64| {
                say(at, "troca para só tela");
                spin(0.3);
                assert_eq!(state().1, 1, "proposed at {at}");
            };
            propose(100.0);
            recording_is(None);
            assert_eq!(state().1, 0, "the recording is over");
            propose(130.0);
            recording_is(Some(2));
            assert_eq!(state().1, 0, "another recording");
            propose(160.0);
            recording_is(Some(2));
            assert_eq!(state().1, 1, "the same one: it stays");
            allow.set_active(false);
            assert_eq!(state().1, 0, "not allowed any more");
            allow.set_active(true);
            propose(190.0);
            manual_switch(&page).set_active(true);
            assert_eq!(state(), (Autonomy::Manual, 0), "off: no scene waits to be approved");
            assert!(!page_text(&page).contains(&shown));
            assert_eq!(switched.borrow().len(), 1, "none of it switched anything");
            drop(page);
            spin(0.5);
        });
    }

    /// Only the latest pick decides: "Proposes" then "Manual" before the look ends stays off (the model is never asked);
    /// a kalango-agente found without the command and updated in place is seen when a level is picked again.
    #[test]
    #[ignore = "needs a display: DISPLAY (the page is built)"]
    fn a_late_look_never_turns_the_director_on_against_the_person() {
        on_gtk(move || {
            // (its own choices from a first start, and the kalango-agente put back however it ends)
            let t = crate::gtk_thread::PageTest::new("director-latest");
            let dir = t.dir().to_path_buf();
            let ctx = glib::MainContext::default();
            let spin = |secs: f64| {
                let t0 = Instant::now();
                while t0.elapsed().as_secs_f64() < secs {
                    ctx.iteration(false);
                    std::thread::sleep(Duration::from_millis(5));
                }
            };
            let say = |from: usize, n: usize| {
                for i in from..from + n {
                    crate::captions::tell("2-2", Path::new("/v/aula.mp4"), i as f64 * 4.0, &format!("frase {i} sobre a horta"));
                }
            };
            let page_text = |page: &gtk::Box| {
                let mut all = Vec::new();
                texts(page.upcast_ref(), &mut all);
                all.join(" | ")
            };
            let (marked, log) = logging_agente(&dir, "integracao", true);
            t.use_agente(&marked);
            let page = super::page();
            // both clicks before the look's answer can come (it comes through this thread's main loop)
            press(&page, tr("Proposes"));
            press(&page, tr("Manual"));
            spin(2.0);
            say(0, 12);
            spin(4.0);
            assert!(page_text(&page).contains(off_note()), "off, as picked: {}", page_text(&page));
            assert!(!log.exists(), "never asked: {:?}", std::fs::read_to_string(&log));
            drop(page);
            // found without the command, then updated in place: picking a level again sees the new one
            let (plain, _) = logging_agente(&dir, "atualiza", false);
            t.use_agente(&plain);
            let page = super::page();
            press(&page, tr("Proposes"));
            spin(2.0);
            assert!(page_text(&page).contains(no_director()), "{}", page_text(&page));
            let (newer, newer_log) = logging_agente(&dir, "novo", true);
            std::fs::rename(&newer, &plain).unwrap();
            press(&page, tr("Proposes"));
            spin(2.0);
            assert!(!page_text(&page).contains(no_director()), "the update is seen: {}", page_text(&page));
            say(100, 12);
            spin(5.0);
            let calls = std::fs::read_to_string(&newer_log).unwrap_or_default();
            assert!(calls.lines().any(|l| l == "diretor"), "the new one is asked: {calls:?}");
            // a page that is gone (left on, never set to Manual) asks nothing more
            drop(page);
            spin(1.0);
            let asked = std::fs::read_to_string(&newer_log).unwrap_or_default().lines().count();
            say(200, 24);
            spin(4.0);
            let after = std::fs::read_to_string(&newer_log).unwrap_or_default().lines().count();
            assert_eq!(after, asked, "a page that is gone asked again");
        });
    }

    /// T41: without the kalango-agente, turning Manual mode off says why the Director stays off, as "Proposes" does (the
    /// switch came back on and the page said "turn Manual mode off to turn it on").
    #[test]
    #[ignore = "needs a display: DISPLAY (the page is built)"]
    fn turning_manual_off_without_the_model_says_it_is_missing() {
        on_gtk(move || {
            let t = crate::gtk_thread::PageTest::new("director-no-model");
            t.use_agente(&t.dir().join("kalango-agente-que-nao-existe"));
            let ctx = glib::MainContext::default();
            let spin = || {
                let t0 = Instant::now();
                while t0.elapsed() < Duration::from_millis(300) {
                    ctx.iteration(false);
                    std::thread::sleep(Duration::from_millis(5));
                }
            };
            let page_text = |page: &gtk::Box| {
                let mut all = Vec::new();
                texts(page.upcast_ref(), &mut all);
                all.join(" | ")
            };
            let missing = tr("The local model (kalango-agente) is not installed here: the Director needs it.");
            let ways: [fn(&gtk::Box); 2] = [|p| manual_switch(p).set_active(false), |p| press(p, tr("Proposes"))];
            for turn_on in ways {
                let page = super::page();
                spin();
                turn_on(&page);
                spin();
                let text = page_text(&page);
                assert!(text.contains(missing), "why it stays off: {text}");
                assert!(!text.contains(off_note()), "never 'turn Manual mode off' over it: {text}");
                assert!(manual_switch(&page).is_active(), "it stays off");
                assert_eq!(picked(&page), [tr("Manual")]);
                // turned off again: said again, still
                manual_switch(&page).set_active(false);
                spin();
                assert!(page_text(&page).contains(missing) && manual_switch(&page).is_active());
            }
        });
    }

    /// Only the latest pick decides (no display needed): "Proposes" then "Manual" before the look answers stays off and
    /// keeps nothing; a page that is gone keeps nothing.
    #[test]
    fn only_the_latest_pick_decides() {
        let t = Turning::default();
        let proposes = t.pick();
        t.looking(proposes);
        assert!(t.keeps_lines(true, Autonomy::Manual), "being turned on: what is said is kept");
        let manual = t.pick();
        assert!(!t.keeps_lines(true, Autonomy::Manual), "Manual picked: nothing is kept any more");
        assert!(!t.decides(proposes), "the late look of Proposes decides nothing");
        assert!(!t.keeps_lines(true, Autonomy::Manual));
        let _ = manual;
        // a new pick that is the latest decides, and then nothing is pending
        let acts = t.pick();
        t.looking(acts);
        assert!(t.decides(acts));
        assert!(!t.keeps_lines(true, Autonomy::Manual), "decided off: nothing kept");
        assert!(t.keeps_lines(true, Autonomy::Acts));
        assert!(!t.keeps_lines(false, Autonomy::Acts), "the page is gone");
        // a look that starts after a newer pick does not make it pending
        let old = t.pick();
        let _new = t.pick();
        t.looking(old);
        assert!(!t.keeps_lines(true, Autonomy::Manual));
    }

    /// A chapter's moment from the model is one of the lines it was asked about: snapped to the nearest, and nothing
    /// when it is outside them (1e12, a negative, NaN, a minute later).
    #[test]
    fn the_models_moment_is_bounded_by_the_lines_it_was_asked_about() {
        let times = [60.0, 64.0, 68.0];
        assert_eq!(chapter_at(64.0, &times), Some(64.0));
        assert_eq!(chapter_at(65.1, &times), Some(64.0), "the nearest line");
        assert_eq!(chapter_at(71.0, &times), Some(68.0), "within the last line's piece");
        for bad in [1e12, -5.0, f64::NAN, f64::INFINITY, 59.0, 73.0, 120.0] {
            assert_eq!(chapter_at(bad, &times), None, "{bad}");
        }
        assert_eq!(chapter_at(60.0, &[]), None);
        assert_eq!(chapter_at(101.33333333333331, &[101.33333333333333]), Some(101.33333333333333), "one bit short is the sentence");
        // the answer as the page reads it
        assert_eq!(chapter_of(&json!({"novo": true, "at_s": 64.2, "titulo": "Pão"}), &times), Some((64.0, "Pão".to_string())));
        assert_eq!(chapter_of(&json!({"novo": true, "at_s": 1e12, "titulo": "Pão"}), &times), None, "the silencing moment");
        assert_eq!(chapter_of(&json!({"novo": false, "at_s": 64.0, "titulo": "Pão"}), &times), None);
        // and the cooldown never starts from a moment outside the recording
        let lines = lines(&(0..30).map(|i| i as f64 * 4.0).collect::<Vec<_>>());
        let mut judged = -1.0;
        assert!(next_judgement(&lines, &mut judged, chapter_at(1e12, &times).unwrap_or(f64::NEG_INFINITY)).is_some());
    }

    /// Off by default: the Director starts at Manual until the person picks another level.
    #[test]
    fn the_director_starts_off() {
        assert_eq!(starting_level(), Autonomy::Manual);
    }

    #[test]
    fn each_sentence_is_judged_once_with_what_was_said_before() {
        let l = lines(&(0..30).map(|i| i as f64 * 4.0).collect::<Vec<_>>());
        let w = next_window(&l, -1.0).unwrap();
        assert!(w.before.is_empty(), "the first sentence has nothing before it");
        assert_eq!((w.now.len(), w.at), (1, 0.0));
        let w = next_window(&l, 64.0).unwrap();
        assert_eq!(w.at, 68.0, "the next sentence after the one judged");
        assert_eq!(w.now, vec![json!({"at_s": 68.0, "texto": "fala 68."})]);
        assert_eq!(w.before.first().unwrap()["at_s"], 24.0, "the 45 s before");
        assert_eq!(w.before.last().unwrap()["at_s"], 64.0);
        assert_eq!(w.after, vec![json!({"at_s": 72.0, "texto": "fala 72."}), json!({"at_s": 76.0, "texto": "fala 76."})], "the 12 s after");
        assert_eq!(w.question()["depois"], json!(w.after));
        assert_eq!(next_window(&l, 104.0).unwrap().at, 108.0);
        assert!(next_window(&l, 108.0).is_none(), "the last ones wait for what is said 8 s after them");
    }

    /// The sentences of the captions: a subject that starts mid-piece starts there (its moment by how far into the piece
    /// it is), a piece cut mid-sentence ("e...") goes on in the next, and the last waits until it ends.
    #[test]
    fn the_captions_are_read_as_whole_sentences() {
        let l = |v: &[(f64, &str)]| v.iter().map(|(a, t)| (*a, t.to_string())).collect::<Vec<_>>();
        let said = l(&[
            (0.0, "Primeiro a gente escolhe os switches, depois solda tudo na placa e..."),
            (4.0, "final testa cada tecla. É um projeto divertido."),
            (8.0, "Cuporra seu filho da puta. Mudando completamente de assunto,"),
            (12.0, "agora vou ensinar uma receita de bolo de chocolate. Primeiro separo..."),
        ]);
        let s = sentences(&said);
        let texts: Vec<&str> = s.iter().map(|(_, t)| t.as_str()).collect();
        assert_eq!(
            texts,
            [
                "Primeiro a gente escolhe os switches, depois solda tudo na placa e... final testa cada tecla.",
                "É um projeto divertido.",
                "Cuporra seu filho da puta.",
                "Mudando completamente de assunto, agora vou ensinar uma receita de bolo de chocolate.",
            ],
            "the last (\"Primeiro separo...\") has not ended"
        );
        // "Mudando" is the 6th of the 9 words of the piece at 8 s; "É", the 5th of 8 of the one at 4 s
        assert!((s[3].0 - (8.0 + 4.0 * 5.0 / 9.0)).abs() < 1e-9, "{}", s[3].0);
        assert!((s[1].0 - 6.0).abs() < 1e-9, "{}", s[1].0);
        assert_eq!(s[0].0, 0.0);
        // a silence ends one; one with no full stop is cut once it is long
        let s = sentences(&l(&[(0.0, "bom dia"), (10.0, "tudo bem")]));
        assert_eq!(s, vec![(0.0, "bom dia".to_string())]);
        let s = sentences(&l(&[(0.0, "a b"), (4.0, "c d"), (8.0, "e f"), (12.0, "g h"), (16.0, "i j")]));
        assert_eq!(s, vec![(0.0, "a b c d e f g h i".to_string())]);
    }

    // the GTK thread the page tests share (GTK refuses a second thread)
    use crate::gtk_thread::on_gtk;

    /// Clicks the page's button `label`.
    fn press(page: &gtk::Box, label: &str) {
        // "Manual" is the header's switch
        if label == tr("Manual") {
            manual_switch(page).set_active(true);
            return;
        }
        fn find(w: &gtk::Widget, label: &str) -> Option<gtk::Button> {
            if let Some(b) = w.downcast_ref::<gtk::Button>().filter(|b| b.label().as_deref() == Some(label)) {
                return Some(b.clone());
            }
            let mut c = w.first_child();
            while let Some(x) = c {
                if let Some(b) = find(&x, label) {
                    return Some(b);
                }
                c = x.next_sibling();
            }
            None
        }
        find(page.upcast_ref(), label).expect(label).emit_clicked();
    }

    /// The labels of the level buttons shown as picked (the "on" class).
    /// The header's "Manual mode" switch.
    fn manual_switch(page: &gtk::Box) -> gtk::Switch {
        fn find(w: &gtk::Widget) -> Option<gtk::Switch> {
            if let Some(s) = w.downcast_ref::<gtk::Switch>().filter(|s| s.widget_name() == "dir-manual") {
                return Some(s.clone());
            }
            let mut c = w.first_child();
            while let Some(x) = c {
                if let Some(s) = find(&x) {
                    return Some(s);
                }
                c = x.next_sibling();
            }
            None
        }
        find(page.upcast_ref()).expect("the Manual mode switch")
    }

    /// The level shown: the choice lit, or "Manual" while the Manual mode switch is on.
    fn picked(page: &gtk::Box) -> Vec<String> {
        fn walk(w: &gtk::Widget, out: &mut Vec<String>) {
            if let Some(b) = w.downcast_ref::<gtk::Button>().filter(|b| b.has_css_class("approve-opt") && b.has_css_class("on")) {
                out.push(b.label().unwrap_or_default().to_string());
            }
            let mut c = w.first_child();
            while let Some(x) = c {
                walk(&x, out);
                c = x.next_sibling();
            }
        }
        let mut out = Vec::new();
        if manual_switch(page).is_active() {
            out.push(tr("Manual").to_string());
        }
        walk(page.upcast_ref(), &mut out);
        out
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
        on_gtk(move || {
            // its own choices from a first start (none left by a test before it: a level, the permissions); the page
            // tests before it put the person's kalango-agente back however they end
            let _t = crate::gtk_thread::PageTest::new("director-chapter");
            let page = super::page();
            // (off until turned on)
            press(&page, tr("Proposes"));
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
        });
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

    /// F20, a measure with the real model (`KALANGO_AGENTE`, its LFM3 1.7B): the Director over three recordings with
    /// known changes of subject (tests-data/assuntos-diretor.tsv: a vlog and a podcast in Portuguese, a class in
    /// English), as it runs during a recording — each sentence once, the cooldown after a chapter. A change is marked when
    /// a chapter falls on its sentence or the next (at most 8 s after it); any other chapter is a false one. Before: one
    /// of the 8 changes marked (the model said "the same subject" to everything).
    #[test]
    #[ignore = "a measure with the real model (KALANGO_AGENTE)"]
    fn the_director_marks_the_changes_of_subject_with_the_real_model() {
        let bin = crate::captions::transcriber().expect("KALANGO_AGENTE");
        // (name, its lines, its changes of subject)
        type Text = (String, Vec<(f64, String)>, Vec<f64>);
        let mut texts: Vec<Text> = Vec::new();
        for row in include_str!("../tests-data/assuntos-diretor.tsv").lines().filter(|l| !l.starts_with('#') && !l.trim().is_empty()) {
            let f: Vec<&str> = row.splitn(3, '\t').collect();
            if texts.last().is_none_or(|(n, _, _)| n != f[0]) {
                texts.push((f[0].to_string(), Vec::new(), Vec::new()));
            }
            let t = texts.last_mut().unwrap();
            if f[1] == "troca" {
                t.2.push(f[2].parse().unwrap());
            } else {
                t.1.push((f[1].parse().unwrap(), f[2].to_string()));
            }
        }
        let (mut marked, mut changes, mut false_ones) = (0, 0, 0);
        for (name, lines, truth) in &texts {
            let (mut judged, mut last) = (-1.0, f64::NEG_INFINITY);
            let mut chapters = Vec::new();
            while let Some(w) = next_judgement(lines, &mut judged, last) {
                let times: Vec<f64> = w.now.iter().filter_map(|v| v["at_s"].as_f64()).collect();
                let v = ask(&bin, &w.question()).expect("the Director answers");
                if let Some((at, title)) = chapter_of(&v, &times) {
                    last = at;
                    chapters.push((at, title));
                }
            }
            let mut hit = vec![false; truth.len()];
            let mut wrong = Vec::new();
            for (at, title) in &chapters {
                match truth.iter().position(|c| (-0.01..=8.0).contains(&(at - c))) {
                    Some(k) if !hit[k] => hit[k] = true,
                    _ => wrong.push(format!("{} {title}", clock(*at))),
                }
            }
            let n = hit.iter().filter(|h| **h).count();
            eprintln!("{name}: {n} of {} changes marked, {} false {wrong:?}; chapters {chapters:?}", truth.len(), wrong.len());
            (marked, changes, false_ones) = (marked + n, changes + truth.len(), false_ones + wrong.len());
        }
        eprintln!("TOTAL: {marked} of {changes} changes marked, {false_ones} false chapters");
        assert!(marked * 4 >= changes * 3, "at least 3 changes in 4 marked: {marked} of {changes}");
        assert!(false_ones <= 1, "{false_ones} false chapters");
    }

    #[test]
    fn the_model_is_asked_only_about_lines_worth_it() {
        let l: Vec<(f64, String)> = (0..30).map(|i| (i as f64 * 4.0, format!("fala {i}."))).collect();
        let mut judged = -1.0;
        // the first words have nothing (or too little) before them: the first sentence with 10 s said before it is the
        // first asked about
        assert_eq!(next_judgement(&l, &mut judged, f64::NEG_INFINITY).unwrap().at, 12.0);
        // a chapter at 36 s: nothing is asked about until 45 s after it
        let mut judged = 36.0;
        assert_eq!(next_judgement(&l, &mut judged, 36.0).unwrap().at, 84.0, "the first sentence 45 s after the chapter");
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
