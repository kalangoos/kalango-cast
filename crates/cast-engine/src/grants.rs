//! What the person allowed for longer than one request. Sound by what a grant is bound to, never by a list of what is
//! dangerous:
//!
//! - "always for this app": only Kalango Cast's own window, as the service already knows it (the app that started this
//!   service with a secret over a socket pair, or its registered consent handler), and only for a start the person made
//!   by hand in it (the window says so; a start it relays from elsewhere is asked). Kept in a file of the person's,
//!   read when the service starts: a same-user program that writes that file can at most skip a dialog for a click the
//!   person made in the window.
//! - the window's sound meters: "this session" or "always", like the window's, for showing the levels of the microphone
//!   and the computer's sound in the app only (nothing recorded); a grant of theirs never lets anything be recorded,
//!   and one that lets the window record those sounds lets the meters show them too.
//! - "this session": the window, or one other program's very process (its pid and when it started, checked with its
//!   pidfd): it ends when that process ends, or when the service does (memory only, never in the file). Another process
//!   of the same program is asked.

use std::io::{Read, Write};
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use serde::{Deserialize, Serialize};

/// Who a grant is for.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum Who {
    /// Kalango Cast's window: the app that started this service, or its registered consent handler (both known by the
    /// secret the app gave the service). It decides the person's questions already.
    Window,
    /// The window's sound meters: they read the microphone and the computer's sound in the app, only to show their
    /// levels (nothing is recorded, kept or sent).
    Levels,
    /// One process of another program: its pid and its start (clock ticks since boot), as the service checked them with
    /// its pidfd; the executable it runs, to name it.
    Process { pid: u32, start: u64, path: String },
}

/// How long a grant lasts.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Scope {
    /// Until the service ends (and, for a process, until it ends): memory only.
    Session,
    /// Until the person removes it (the window only; kept in the file, read at every start).
    Always,
}

impl Scope {
    /// Its word on the wire.
    pub fn word(self) -> &'static str {
        match self {
            Scope::Session => "session",
            Scope::Always => "always",
        }
    }
}

/// A sound of a recording other than the microphone and the computer's: what one program plays, or a media file's.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase", deny_unknown_fields)]
pub enum OtherSound {
    /// A program, as its streams name it ([`cast_capture::AppSound`]).
    Program { binary: String, name: String },
    /// A media file a scene plays.
    File(PathBuf),
}

impl OtherSound {
    /// What people read: the program's name, the file's path.
    pub fn label(&self) -> String {
        match self {
            OtherSound::Program { binary, name } if name.is_empty() => binary.clone(),
            OtherSound::Program { name, .. } => name.clone(),
            OtherSound::File(path) => path.display().to_string(),
        }
    }
}

/// Every sound a recording captures, or a grant lets it capture: what a recording asks for is let through only when all
/// of it was allowed, each other sound by itself (allowing one program's sound allows neither another's nor the
/// computer's, and allowing the computer's allows no program's: a program may play what never reaches the speakers, a
/// microphone even).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Sounds {
    pub mic: bool,
    /// The computer's sound.
    pub computer: bool,
    pub others: Vec<OtherSound>,
}

impl Sounds {
    /// Whether all of it is in `allowed`.
    pub fn within(&self, allowed: &Sounds) -> bool {
        (allowed.mic || !self.mic) && (allowed.computer || !self.computer) && self.others.iter().all(|o| allowed.others.contains(o))
    }

    /// Adds what `more` has (at most [`MOST_OTHERS`] other sounds: past them, the rest is asked).
    fn add(&mut self, more: &Sounds) {
        self.mic |= more.mic;
        self.computer |= more.computer;
        for o in &more.others {
            if !self.others.contains(o) && self.others.len() < MOST_OTHERS {
                self.others.push(o.clone());
            }
        }
    }
}

/// The most other sounds (programs', files') a grant holds.
const MOST_OTHERS: usize = 32;

/// One grant: recordings without the person being asked, capturing no more than they allowed.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Grant {
    pub who: Who,
    pub scope: Scope,
    /// What it may capture (what the requests the person allowed this way captured).
    pub sounds: Sounds,
    /// When it was given (seconds since the epoch).
    pub since: u64,
}

impl Grant {
    /// Its name in the list (not secret): what removes it.
    pub fn key(&self) -> String {
        match &self.who {
            Who::Window => format!("{}:window", self.scope.word()),
            Who::Levels => format!("{}:levels", self.scope.word()),
            Who::Process { pid, start, .. } => format!("{}:process:{pid}:{start}", self.scope.word()),
        }
    }

    /// Whether it lets `who` capture this without asking: the very window or process, and no sound it was not allowed.
    pub fn covers(&self, who: &Who, sounds: &Sounds) -> bool {
        let same = match (&self.who, who) {
            (Who::Window, Who::Window) | (Who::Levels, Who::Levels) => true,
            (Who::Process { pid, start, .. }, Who::Process { pid: p, start: s, .. }) => (pid, start) == (p, s),
            _ => false,
        };
        same && sounds.within(&self.sounds)
    }
}

/// The largest file of grants read (a bigger one is not the service's: nothing in it is taken).
const MOST_BYTES: u64 = 64 * 1024;

/// The first line of the file: what it is, and its version.
const HEADER: &str = "# kalango-cast grants v2";

/// The grants of one service: the session's and the window's "always" one (`file`: where that is kept; none: in memory
/// only, as in the tests).
#[derive(Default)]
pub struct Grants {
    list: Mutex<Vec<Grant>>,
    file: Option<PathBuf>,
    /// Why the file could not be used when the service started (nothing in it was taken), said once.
    problem: Option<String>,
}

impl Grants {
    /// The person's "always" grant, from `file` (a file that is not safely theirs, or not in this format, is not read:
    /// nothing in it is taken, and why is kept for the service to say).
    pub fn from_file(file: PathBuf) -> Self {
        let (list, problem) = match read_file(&file) {
            Ok(list) => (list, None),
            Err(why) => (Vec::new(), Some(why)),
        };
        Grants { list: Mutex::new(list), file: Some(file), problem }
    }

    /// Where the person's "always" grant is kept: `$XDG_CONFIG_HOME/kalango/cast-grants` (`~/.config/...`).
    pub fn default_file() -> Option<PathBuf> {
        let base = std::env::var_os("XDG_CONFIG_HOME")
            .filter(|v| !v.is_empty())
            .map(PathBuf::from)
            .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".config")))?;
        Some(base.join("kalango").join("cast-grants"))
    }

    /// Why the file could not be read when the service started, if so.
    pub fn problem(&self) -> Option<&str> {
        self.problem.as_deref()
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Vec<Grant>> {
        self.list.lock().unwrap_or_else(|p| p.into_inner())
    }

    /// Drops the grants of processes that ended (`alive`: whether the process of that pid and start still runs).
    pub fn forget_ended(&self, alive: impl Fn(u32, u64) -> bool) {
        self.lock().retain(|g| match g.who {
            Who::Process { pid, start, .. } => alive(pid, start),
            Who::Window | Who::Levels => true,
        });
    }

    /// Whether `who` may start a recording that captures `sounds` without asking, and by which grant.
    pub fn allows(&self, who: &Who, sounds: &Sounds) -> Option<Scope> {
        self.lock().iter().find(|g| g.covers(who, sounds)).map(|g| g.scope)
    }

    /// Every grant, the "always" one first.
    pub fn list(&self) -> Vec<Grant> {
        let mut l = self.lock().clone();
        l.sort_by_key(|g| (g.scope == Scope::Session, g.since));
        l
    }

    /// Gives `who` a grant (what it may capture adds to what an earlier grant of the same scope allowed). "Always" is
    /// for the window (and its meters) only, and written to the file first: if it cannot be, nothing changes and why is
    /// said.
    pub fn grant(&self, g: Grant) -> Result<(), String> {
        if g.scope == Scope::Always && !kept_always(&g.who) {
            return Err(cast_core::tr("only Kalango Cast's own window can be allowed always").to_string());
        }
        let mut list = self.lock();
        let mut next = list.clone();
        match next.iter_mut().find(|o| o.who == g.who && o.scope == g.scope) {
            Some(o) => {
                o.sounds.add(&g.sounds);
                o.since = g.since;
            }
            None => next.push(g.clone()),
        }
        if g.scope == Scope::Always {
            self.persist(&next)?;
        }
        *list = next;
        Ok(())
    }

    /// Removes the grant named `key` (see [`Grant::key`]); whether there was one. The "always" one is removed from the
    /// file first: if it cannot be, nothing changes and why is said.
    pub fn revoke(&self, key: &str) -> Result<bool, String> {
        let mut list = self.lock();
        let Some(i) = list.iter().position(|g| g.key() == key) else { return Ok(false) };
        let mut next = list.clone();
        let gone = next.remove(i);
        if gone.scope == Scope::Always {
            self.persist(&next)?;
        }
        *list = next;
        Ok(true)
    }

    /// Writes the "always" grants of `list` to the file: the window's and its meters' (nothing else is ever kept there).
    fn persist(&self, list: &[Grant]) -> Result<(), String> {
        let Some(file) = &self.file else { return Ok(()) };
        let always: Vec<&Grant> =
            [Who::Window, Who::Levels].iter().filter_map(|who| list.iter().find(|g| g.scope == Scope::Always && g.who == *who)).collect();
        write_file(file, &always).map_err(|e| cast_core::text::humane(&e.to_string()))
    }
}

/// Who may be allowed always: the window and its meters (kept in the file, one grant each).
fn kept_always(who: &Who) -> bool {
    matches!(who, Who::Window | Who::Levels)
}

/// A kept grant's word in the file.
fn kept_word(who: &Who) -> Option<&'static str> {
    match who {
        Who::Window => Some("window"),
        Who::Levels => Some("levels"),
        Who::Process { .. } => None,
    }
}

/// The file's grant. Only a regular file of ours that nobody else may read or write (0600, or less), not a link, not
/// too big, in this format; only the window's "always" grant, in its exact form (any other line grants nothing).
fn read_file(file: &Path) -> Result<Vec<Grant>, String> {
    let f = match std::fs::OpenOptions::new().read(true).custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC | libc::O_NONBLOCK).open(file) {
        Ok(f) => f,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => return Err(cast_core::text::humane(&e.to_string())),
    };
    let meta = f.metadata().map_err(|e| cast_core::text::humane(&e.to_string()))?;
    // SAFETY: geteuid has no arguments and cannot fail.
    let me = unsafe { libc::geteuid() };
    if !meta.is_file() || meta.uid() != me || meta.mode() & 0o077 != 0 || meta.len() > MOST_BYTES {
        return Err(
            cast_core::tr("the file of permissions is not only the person's (another owner, open to others, or not a plain file)").to_string()
        );
    }
    let mut text = String::new();
    f.take(MOST_BYTES).read_to_string(&mut text).map_err(|e| cast_core::text::humane(&e.to_string()))?;
    let mut lines = text.lines();
    if lines.next() != Some(HEADER) {
        return Err(cast_core::tr("the file of permissions is not in a format this service knows").to_string());
    }
    // (one grant at most for each: the window's and its meters')
    let mut list: Vec<Grant> = Vec::new();
    for g in lines.filter_map(parse_line) {
        if !list.iter().any(|o| o.who == g.who) {
            list.push(g);
        }
    }
    Ok(list)
}

/// The window's (or its meters') "always" grant from its line: exactly `{"who":"window","mic":…,"sound":…,"since":…}`
/// (`"levels"` for the meters), with the programs' and files' sounds it allows in `"others"` when there are any, nothing
/// more.
fn parse_line(line: &str) -> Option<Grant> {
    let v: serde_json::Value = serde_json::from_str(line).ok()?;
    let o = v.as_object()?;
    let known = ["who", "mic", "sound", "since"];
    let others: Vec<OtherSound> = match o.get("others") {
        Some(v) => serde_json::from_value(v.clone()).ok()?,
        None => Vec::new(),
    };
    if o.len() != known.len() + usize::from(o.contains_key("others")) || !known.iter().all(|k| o.contains_key(*k)) {
        return None;
    }
    let who = match o["who"].as_str()? {
        "window" => Who::Window,
        "levels" => Who::Levels,
        _ => return None,
    };
    if others.len() > MOST_OTHERS {
        return None;
    }
    let sounds = Sounds { mic: o["mic"].as_bool()?, computer: o["sound"].as_bool()?, others };
    Some(Grant { who, scope: Scope::Always, sounds, since: o["since"].as_u64()? })
}

/// Writes the window's and its meters' "always" grants (or none) to `file`, all at once: a new file of ours (0600) beside it, synced,
/// then put in its place (a crash leaves the old file or the new, never half of one). The folder is made (0700).
fn write_file(file: &Path, always: &[&Grant]) -> std::io::Result<()> {
    let dir = file.parent().ok_or_else(|| std::io::Error::other("no folder"))?;
    if !dir.exists() {
        std::os::unix::fs::DirBuilderExt::mode(std::fs::DirBuilder::new().recursive(true), 0o700).create(dir)?;
    }
    let mut text = format!("{HEADER}\n");
    for g in always {
        let Some(who) = kept_word(&g.who) else { continue };
        let mut line = serde_json::json!({"who": who, "mic": g.sounds.mic, "sound": g.sounds.computer, "since": g.since});
        if !g.sounds.others.is_empty() {
            line["others"] = serde_json::to_value(&g.sounds.others).map_err(std::io::Error::other)?;
        }
        text.push_str(&line.to_string());
        text.push('\n');
    }
    // (one longer than is read back would be a permission that is never taken: not given, and said)
    if text.len() as u64 > MOST_BYTES {
        return Err(std::io::Error::other(cast_core::tr("too many programs and files are allowed already")));
    }
    let name = file.file_name().ok_or_else(|| std::io::Error::other("no name"))?.to_string_lossy().into_owned();
    let tmp = dir.join(format!(".{name}.{}.tmp", std::process::id()));
    let _ = std::fs::remove_file(&tmp);
    let written = (|| {
        let mut f =
            std::fs::OpenOptions::new().write(true).create_new(true).mode(0o600).custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC).open(&tmp)?;
        f.write_all(text.as_bytes())?;
        f.sync_all()?;
        std::fs::rename(&tmp, file)?;
        // (the rename, on disk)
        std::fs::File::open(dir)?.sync_all()
    })();
    if written.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    written
}

/// Whether the executable at `path` runs other programs' code (a shell, an interpreter, a text tool that runs programs,
/// an editor, a debugger, the dynamic loader run by hand, a launcher). A session grant is bound to one process, and this
/// is only a defence in depth on top of it: such a process takes its code from outside, so it is allowed only once.
pub fn runs_scripts(path: &str) -> bool {
    let name = path.rsplit('/').next().unwrap_or(path);
    const EXACT: [&str; 46] = [
        "sh",
        "bash",
        "dash",
        "zsh",
        "fish",
        "ksh",
        "mksh",
        "tcsh",
        "csh",
        "env",
        "busybox",
        "toybox",
        "sudo",
        "doas",
        "pkexec",
        "xargs",
        "awk",
        "gawk",
        "mawk",
        "nawk",
        "gdb",
        "lldb",
        "strace",
        "ltrace",
        "valgrind",
        "vi",
        "vim",
        "nvim",
        "emacs",
        "ex",
        "R",
        "Rscript",
        "flatpak",
        "snap",
        "systemd-run",
        "nohup",
        "setsid",
        "unshare",
        "gjs",
        "guile",
        "mono",
        "dotnet",
        "pwsh",
        "expect",
        "make",
        "cmake",
    ];
    const PREFIX: [&str; 22] = [
        "python",
        "pypy",
        "perl",
        "ruby",
        "node",
        "nodejs",
        "deno",
        "bun",
        "php",
        "lua",
        "tclsh",
        "wish",
        "java",
        "ld-",
        "ld.so",
        "qemu-",
        "electron",
        "julia",
        "wine",
        "gst-launch",
        "guile",
        "osascript",
    ];
    EXACT.contains(&name) || PREFIX.iter().any(|p| name.starts_with(p))
}

/// Whether the executable at `path` is an app built on Electron or Chromium (its runtime's files beside it): such an app
/// takes code from its command line and environment (a debugging port, "run as Node"); allowed only once (a defence
/// in depth on top of the session grant's binding to one process).
pub fn chromium_based(path: &str) -> bool {
    let name = path.rsplit('/').next().unwrap_or(path);
    let Some(dir) = Path::new(path).parent() else { return false };
    let beside = ["resources/app.asar", "resources/electron.asar", "v8_context_snapshot.bin", "snapshot_blob.bin", "chrome_100_percent.pak"];
    ["chrome", "chromium", "electron"].iter().any(|p| name.starts_with(p)) || beside.iter().any(|f| dir.join(f).exists())
}

/// Whether an environment variable named `name` makes a program load or run code it was not built with (the dynamic
/// loader's, a C library's, a toolkit's or a runtime's plugins, preloads and options). A defence in depth (no list can
/// be complete): a process started with one is allowed only once.
pub fn injects_code(name: &str) -> bool {
    const EXACT: [&str; 22] = [
        "GCONV_PATH",
        "GLIBC_TUNABLES",
        "GTK_MODULES",
        "GTK3_MODULES",
        "GTK_PATH",
        "GTK_IM_MODULE_FILE",
        "GIO_MODULE_DIR",
        "GIO_EXTRA_MODULES",
        "GI_TYPELIB_PATH",
        "GDK_PIXBUF_MODULE_FILE",
        "GDK_PIXBUF_MODULEDIR",
        "LIBGL_DRIVERS_PATH",
        "LIBVA_DRIVERS_PATH",
        "VDPAU_DRIVER_PATH",
        "GBM_BACKENDS_PATH",
        "OPENSSL_CONF",
        "OPENSSL_ENGINES",
        "OPENSSL_MODULES",
        "SPA_PLUGIN_DIR",
        "LADSPA_PATH",
        "LV2_PATH",
        "FREI0R_PATH",
    ];
    const PREFIX: [&str; 22] = [
        "LD_",
        "GST_PLUGIN",
        "GST_REGISTRY",
        "QT_PLUGIN",
        "QT_QPA_PLATFORM_PLUGIN",
        "QML_IMPORT",
        "QML2_IMPORT",
        "NODE_",
        "ELECTRON_",
        "PYTHON",
        "PERL5",
        "RUBY",
        "JAVA_TOOL",
        "_JAVA",
        "JDK_JAVA",
        "LUA_",
        "VK_",
        "__EGL_",
        "__GLX_",
        "ALSA_",
        "PIPEWIRE_",
        "DYLD_",
    ];
    EXACT.contains(&name) || PREFIX.iter().any(|p| name.starts_with(p))
}

/// Whether a grant can be bound to one process of another program, by Yama's `ptrace_scope` (the text of
/// `/proc/sys/kernel/yama/ptrace_scope`; none when Yama is absent): only at 2 (only an administrator may attach) or 3
/// (nobody may). At 1 (Ubuntu's default) the program that started the process, or any of its ancestors, may still trace
/// it or write its memory (`/proc/<pid>/mem`), and that program may be the one that wants to record; at 0, or with no
/// Yama, any program of the person may. A process that hides itself (not dumpable) would be safe from that, but the
/// service cannot see its executable either, so it cannot be named to the person: it is allowed only once too.
pub fn binds_to_a_process(ptrace_scope: Option<&str>) -> bool {
    matches!(ptrace_scope.map(str::trim), Some("2" | "3"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    fn folder(name: &str) -> PathBuf {
        let d = cast_core::testing::path(&format!("cast-grants-{name}"));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    fn process(pid: u32, start: u64) -> Who {
        Who::Process { pid, start, path: "/usr/bin/a".into() }
    }

    fn heard(mic: bool, computer: bool) -> Sounds {
        Sounds { mic, computer, others: Vec::new() }
    }

    /// Each sound is allowed by itself: a grant given with one program's sound covers neither another program's, nor the
    /// computer's, nor a file's; one given with the computer's sound covers no program's; and what it allows is added up,
    /// kept in the file and read back exactly (a line with anything else in it grants nothing).
    #[test]
    fn each_other_sound_is_allowed_by_itself() {
        use std::os::unix::fs::PermissionsExt;
        let program = |n: &str| OtherSound::Program { binary: String::new(), name: n.into() };
        let file_sound = || OtherSound::File("/v/a.mkv".into());
        let with = |computer: bool, others: &[OtherSound]| Sounds { mic: false, computer, others: others.to_vec() };
        let dir = cast_core::testing::path("grants-others");
        let _ = std::fs::remove_dir_all(&dir);
        let file = dir.join("cast-grants");
        let g = Grants::from_file(file.clone());
        let give = |s: Sounds| g.grant(Grant { who: Who::Window, scope: Scope::Always, sounds: s, since: 1 }).unwrap();
        let may = |s: Sounds| g.allows(&Who::Window, &s).is_some();
        // no sound, or the computer's: no program's and no file's
        give(with(false, &[]));
        assert!(may(with(false, &[])) && !may(with(false, &[program("Firefox")])) && !may(with(false, &[file_sound()])));
        give(with(true, &[]));
        assert!(
            may(with(true, &[])) && !may(with(true, &[program("Firefox")])) && !may(with(false, &[file_sound()])),
            "the computer's is not a program's"
        );
        assert!(g.revoke("always:window").unwrap());
        // one program's: that one, and never the computer's
        give(with(false, &[program("Firefox")]));
        assert!(may(with(false, &[program("Firefox")])) && may(with(false, &[])));
        assert!(
            !may(with(true, &[program("Firefox")]))
                && !may(with(false, &[program("Zoom")]))
                && !may(with(false, &[program("Firefox"), program("Zoom")]))
        );
        assert!(!may(with(false, &[OtherSound::Program { binary: "firefox".into(), name: "Firefox".into() }])), "exactly as it was allowed");
        give(with(false, &[file_sound()]));
        assert!(may(with(false, &[file_sound(), program("Firefox")])) && !may(with(false, &[OtherSound::File("/v/b.mkv".into())])));
        // kept, and read back
        assert_eq!(Grants::from_file(file.clone()).list(), g.list());
        for bad in [
            r#"{"who":"window","mic":false,"sound":false,"since":1,"others":"all"}"#,
            r#"{"who":"window","mic":false,"sound":false,"since":1,"others":[{"program":{"name":"x"}}]}"#,
            r#"{"who":"window","mic":false,"sound":false,"since":1,"others":[{"any":"x"}]}"#,
            r#"{"who":"window","mic":false,"sound":false,"since":1,"others":[],"more":1}"#,
        ] {
            std::fs::write(&file, format!("{HEADER}\n{bad}\n")).unwrap();
            std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o600)).unwrap();
            assert!(Grants::from_file(file.clone()).list().is_empty(), "{bad}");
        }
        // a permission too long to be read back is not given
        let long: Vec<OtherSound> = (0..MOST_OTHERS).map(|i| OtherSound::File(format!("/{i}/{}", "x".repeat(4000)).into())).collect();
        let h = Grants::from_file(dir.join("other"));
        assert!(h.grant(Grant { who: Who::Window, scope: Scope::Always, sounds: with(false, &long), since: 1 }).is_err());
        assert!(h.list().is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }

    fn grant(who: Who, scope: Scope, mic: bool, sound: bool) -> Grant {
        Grant { who, scope, sounds: heard(mic, sound), since: 1 }
    }

    /// The meters' grant is their own: it lets the meters show the sounds it was given and never lets anything be
    /// recorded; kept "always" beside the window's, each read back as itself, each removed by itself.
    #[test]
    fn the_meters_grant_lets_only_the_meters_show_levels() {
        let dir = folder("levels");
        let file = dir.join("cast-grants");
        let g = Grants::from_file(file.clone());
        g.grant(grant(Who::Levels, Scope::Always, true, true)).unwrap();
        assert_eq!(g.allows(&Who::Levels, &heard(true, true)), Some(Scope::Always));
        assert_eq!(g.allows(&Who::Window, &heard(true, false)), None, "never a recording");
        assert_eq!(g.allows(&process(10, 500), &heard(false, false)), None);
        g.grant(grant(Who::Window, Scope::Always, true, false)).unwrap();
        let back = Grants::from_file(file.clone());
        assert_eq!(back.problem(), None);
        assert_eq!(back.allows(&Who::Levels, &heard(true, true)), Some(Scope::Always));
        assert_eq!(back.allows(&Who::Window, &heard(true, false)), Some(Scope::Always));
        assert_eq!(back.allows(&Who::Window, &heard(true, true)), None, "the window's own, as it was given");
        assert!(back.revoke("always:levels").unwrap());
        let back = Grants::from_file(file);
        assert_eq!(back.allows(&Who::Levels, &heard(false, true)), None);
        assert_eq!(back.allows(&Who::Window, &heard(true, false)), Some(Scope::Always));
        // the meters for this session: memory only
        back.grant(grant(Who::Levels, Scope::Session, false, true)).unwrap();
        assert_eq!(back.allows(&Who::Levels, &heard(false, true)), Some(Scope::Session));
        assert_eq!(back.list().iter().map(Grant::key).collect::<Vec<_>>(), ["always:window", "session:levels"]);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A process's grant lets only that very process through (another process of the same program, or the same pid
    /// later, is asked), capturing no more than allowed; it goes when the process ends.
    #[test]
    fn a_session_grant_is_for_its_process_and_what_it_was_allowed() {
        let g = Grants::default();
        let a = process(10, 500);
        g.grant(grant(a.clone(), Scope::Session, false, true)).unwrap();
        assert_eq!(g.allows(&a, &heard(false, true)), Some(Scope::Session));
        assert_eq!(g.allows(&a, &heard(false, false)), Some(Scope::Session));
        assert_eq!(g.allows(&a, &heard(true, true)), None, "the microphone was not allowed");
        assert_eq!(g.allows(&process(11, 500), &heard(false, false)), None, "another process of the program");
        assert_eq!(g.allows(&process(10, 900), &heard(false, false)), None, "the same pid, another process");
        assert_eq!(g.allows(&Who::Window, &heard(false, false)), None);
        g.grant(grant(a.clone(), Scope::Session, true, false)).unwrap();
        assert_eq!(g.allows(&a, &heard(true, true)), Some(Scope::Session));
        assert_eq!(g.list().len(), 1);
        g.forget_ended(|pid, start| (pid, start) != (10, 500));
        assert_eq!(g.allows(&a, &heard(false, false)), None, "ended");
        assert!(g.list().is_empty());
        // never "always" for another program
        assert!(g.grant(grant(a, Scope::Always, false, false)).is_err());
    }

    /// The window's "always" grant is kept in the file (0600, our format) and read by the next service; session grants
    /// never are; removing it takes it out of the file too.
    #[test]
    fn only_the_windows_always_grant_is_kept() {
        let d = folder("keep");
        let file = d.join("kalango").join("cast-grants");
        let g = Grants::from_file(file.clone());
        assert!(g.problem().is_none() && g.list().is_empty());
        g.grant(grant(Who::Window, Scope::Always, false, true)).unwrap();
        g.grant(grant(process(10, 500), Scope::Session, true, true)).unwrap();
        g.grant(grant(Who::Window, Scope::Session, true, true)).unwrap();
        assert_eq!(std::fs::metadata(&file).unwrap().permissions().mode() & 0o777, 0o600);
        assert_eq!(std::fs::metadata(file.parent().unwrap()).unwrap().permissions().mode() & 0o777, 0o700);
        let next = Grants::from_file(file.clone());
        assert!(next.problem().is_none());
        assert_eq!(next.list(), vec![grant(Who::Window, Scope::Always, false, true)], "the session's are not kept");
        assert_eq!(next.revoke("always:window"), Ok(true));
        assert_eq!(next.allows(&Who::Window, &heard(false, false)), None, "at once");
        assert!(Grants::from_file(file.clone()).list().is_empty(), "and in the file");
        assert_eq!(next.revoke("always:window"), Ok(false));
        let _ = std::fs::remove_dir_all(&d);
    }

    /// What is read is only the window's grant in its exact form, from a file that is only the person's: other kinds
    /// (another program, made-up ones, extra keys), garbage, another format, a file open to others or a link grant
    /// nothing.
    #[test]
    fn a_file_grants_only_the_windows_exact_line() {
        let d = folder("strict");
        let file = d.join("cast-grants");
        let write = |text: &str, mode: u32| {
            let _ = std::fs::remove_file(&file);
            std::fs::write(&file, text).unwrap();
            std::fs::set_permissions(&file, std::fs::Permissions::from_mode(mode)).unwrap();
        };
        let ok = "{\"who\":\"window\",\"mic\":true,\"sound\":true,\"since\":1}";
        write(&format!("{HEADER}\n{ok}\n"), 0o600);
        assert_eq!(Grants::from_file(file.clone()).list().len(), 1);
        write(&format!("{HEADER}\n{ok}\n"), 0o644);
        let g = Grants::from_file(file.clone());
        assert!(g.problem().is_some() && g.list().is_empty(), "open to others");
        let link = d.join("link");
        write(&format!("{HEADER}\n{ok}\n"), 0o600);
        std::os::unix::fs::symlink(&file, &link).unwrap();
        assert!(Grants::from_file(link).problem().is_some(), "a link");
        write(&format!("# kalango-cast grants v1\n{ok}\n"), 0o600);
        assert!(Grants::from_file(file.clone()).problem().is_some(), "another format");
        let garbage = [
            "{\"who\":{\"path\":\"/usr/bin/a\",\"sha256\":\"aa\"},\"mic\":true,\"sound\":true,\"since\":1}",
            "{\"who\":\"process\",\"pid\":1,\"start\":2,\"mic\":true,\"sound\":true,\"since\":1}",
            "{\"who\":\"any\",\"mic\":true,\"sound\":true,\"since\":1}",
            "{\"who\":\"window\",\"mic\":true,\"sound\":true,\"since\":1,\"scope\":\"all\"}",
            "{\"who\":\"window\",\"mic\":\"yes\",\"sound\":true,\"since\":1}",
            "{\"who\":\"window\",\"mic\":true}",
            "not json",
            "[]",
        ];
        write(&format!("{HEADER}\n{}\n", garbage.join("\n")), 0o600);
        let g = Grants::from_file(file.clone());
        assert!(g.problem().is_none() && g.list().is_empty(), "{:?}", g.list());
        let _ = std::fs::remove_dir_all(&d);
    }

    /// A file that cannot be written: the "always" grant is not given (nothing changes), and why is said.
    #[test]
    fn an_always_grant_that_cannot_be_kept_is_not_given() {
        let d = folder("readonly");
        let dir = d.join("kalango");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o500)).unwrap();
        let g = Grants::from_file(dir.join("cast-grants"));
        assert!(g.grant(grant(Who::Window, Scope::Always, false, false)).is_err());
        assert_eq!(g.allows(&Who::Window, &heard(false, false)), None);
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700)).unwrap();
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn interpreters_injection_and_yama() {
        let runners = [
            "/usr/bin/python3",
            "/bin/bash",
            "/usr/bin/env",
            "/usr/bin/gawk",
            "/usr/bin/gdb",
            "/usr/bin/nvim",
            "/usr/bin/Rscript",
            "/lib64/ld-linux-x86-64.so.2",
            "/usr/bin/gjs",
            "/usr/bin/wine64",
            "/usr/bin/gst-launch-1.0",
            "/usr/lib/electron/electron",
        ];
        for p in runners {
            assert!(runs_scripts(p), "{p}");
        }
        for p in ["/usr/bin/kalango-cast", "/usr/local/bin/obs", "/usr/bin/shotwell", "/usr/bin/sleep"] {
            assert!(!runs_scripts(p), "{p}");
        }
        for v in [
            "LD_PRELOAD",
            "LD_AUDIT",
            "GCONV_PATH",
            "NODE_OPTIONS",
            "ELECTRON_RUN_AS_NODE",
            "PYTHONPATH",
            "GTK_MODULES",
            "LADSPA_PATH",
            "ALSA_PLUGIN_DIR",
        ] {
            assert!(injects_code(v), "{v}");
        }
        for v in ["HOME", "LANG", "PATH", "XDG_RUNTIME_DIR", "DISPLAY", "WAYLAND_DISPLAY"] {
            assert!(!injects_code(v), "{v}");
        }
        assert!(chromium_based("/opt/google/chrome/chrome") && !chromium_based("/usr/bin/sleep"));
        for unsound in [None, Some("0\n"), Some("1\n"), Some("1"), Some("x"), Some("")] {
            assert!(!binds_to_a_process(unsound), "{unsound:?}");
        }
        for sound in [Some("2\n"), Some("2"), Some("3")] {
            assert!(binds_to_a_process(sound), "{sound:?}");
        }
    }
}
