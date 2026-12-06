//! What the person allowed for longer than one request. Sound by what a grant is bound to, never by a list of what is
//! dangerous:
//!
//! - "always for this app": only Kalango Cast's own window, as the service already knows it (the app that started this
//!   service with a secret over a socket pair, or its registered consent handler), and only for a start the person made
//!   by hand in it (the window says so; a start it relays from elsewhere is asked). Kept in a file of the person's,
//!   read when the service starts: a same-user program that writes that file can at most skip a dialog for a click the
//!   person made in the window.
//! - "this session": the window, or one other program's very process (its pid and when it started, checked with its
//!   pidfd): it ends when that process ends, or when the service does (memory only, never in the file). Another process
//!   of the same program is asked.

use std::io::{Read, Write};
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::sync::Mutex;

/// Who a grant is for.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum Who {
    /// Kalango Cast's window: the app that started this service, or its registered consent handler (both known by the
    /// secret the app gave the service). It decides the person's questions already.
    Window,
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

/// One grant: recordings without the person being asked, capturing no more than they allowed.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Grant {
    pub who: Who,
    pub scope: Scope,
    /// It may capture the microphone (it did in a request the person allowed this way).
    pub mic: bool,
    /// It may capture the computer's sound (likewise).
    pub sound: bool,
    /// When it was given (seconds since the epoch).
    pub since: u64,
}

impl Grant {
    /// Its name in the list (not secret): what removes it.
    pub fn key(&self) -> String {
        match &self.who {
            Who::Window => format!("{}:window", self.scope.word()),
            Who::Process { pid, start, .. } => format!("{}:process:{pid}:{start}", self.scope.word()),
        }
    }

    /// Whether it lets `who` capture this without asking: the very window or process, and no sound it was not allowed.
    pub fn covers(&self, who: &Who, mic: bool, sound: bool) -> bool {
        let same = match (&self.who, who) {
            (Who::Window, Who::Window) => true,
            (Who::Process { pid, start, .. }, Who::Process { pid: p, start: s, .. }) => (pid, start) == (p, s),
            _ => false,
        };
        same && (self.mic || !mic) && (self.sound || !sound)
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
            Who::Window => true,
        });
    }

    /// Whether `who` may start a recording that captures this (`mic`, `sound`) without asking, and by which grant.
    pub fn allows(&self, who: &Who, mic: bool, sound: bool) -> Option<Scope> {
        self.lock().iter().find(|g| g.covers(who, mic, sound)).map(|g| g.scope)
    }

    /// Every grant, the "always" one first.
    pub fn list(&self) -> Vec<Grant> {
        let mut l = self.lock().clone();
        l.sort_by_key(|g| (g.scope == Scope::Session, g.since));
        l
    }

    /// Gives `who` a grant (what it may capture adds to what an earlier grant of the same scope allowed). "Always" is
    /// for the window only, and written to the file first: if it cannot be, nothing changes and why is said.
    pub fn grant(&self, g: Grant) -> Result<(), String> {
        if g.scope == Scope::Always && g.who != Who::Window {
            return Err(cast_core::tr("only Kalango Cast's own window can be allowed always").to_string());
        }
        let mut list = self.lock();
        let mut next = list.clone();
        match next.iter_mut().find(|o| o.who == g.who && o.scope == g.scope) {
            Some(o) => {
                o.mic |= g.mic;
                o.sound |= g.sound;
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

    /// Writes the "always" grant of `list` to the file (nothing else is ever kept there).
    fn persist(&self, list: &[Grant]) -> Result<(), String> {
        let Some(file) = &self.file else { return Ok(()) };
        let always = list.iter().find(|g| g.scope == Scope::Always && g.who == Who::Window);
        write_file(file, always).map_err(|e| cast_core::text::humane(&e.to_string()))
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
    // (one grant at most: the window's)
    Ok(lines.filter_map(parse_line).take(1).collect())
}

/// The window's "always" grant from its line: exactly `{"who":"window","mic":…,"sound":…,"since":…}`, nothing more.
fn parse_line(line: &str) -> Option<Grant> {
    let v: serde_json::Value = serde_json::from_str(line).ok()?;
    let o = v.as_object()?;
    let known = ["who", "mic", "sound", "since"];
    if o.len() != known.len() || !known.iter().all(|k| o.contains_key(*k)) || o["who"] != "window" {
        return None;
    }
    Some(Grant { who: Who::Window, scope: Scope::Always, mic: o["mic"].as_bool()?, sound: o["sound"].as_bool()?, since: o["since"].as_u64()? })
}

/// Writes the window's "always" grant (or none) to `file`, all at once: a new file of ours (0600) beside it, synced,
/// then put in its place (a crash leaves the old file or the new, never half of one). The folder is made (0700).
fn write_file(file: &Path, always: Option<&Grant>) -> std::io::Result<()> {
    let dir = file.parent().ok_or_else(|| std::io::Error::other("no folder"))?;
    if !dir.exists() {
        std::os::unix::fs::DirBuilderExt::mode(std::fs::DirBuilder::new().recursive(true), 0o700).create(dir)?;
    }
    let mut text = format!("{HEADER}\n");
    if let Some(g) = always {
        text.push_str(&serde_json::json!({"who": "window", "mic": g.mic, "sound": g.sound, "since": g.since}).to_string());
        text.push('\n');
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

    fn grant(who: Who, scope: Scope, mic: bool, sound: bool) -> Grant {
        Grant { who, scope, mic, sound, since: 1 }
    }

    /// A process's grant lets only that very process through (another process of the same program, or the same pid
    /// later, is asked), capturing no more than allowed; it goes when the process ends.
    #[test]
    fn a_session_grant_is_for_its_process_and_what_it_was_allowed() {
        let g = Grants::default();
        let a = process(10, 500);
        g.grant(grant(a.clone(), Scope::Session, false, true)).unwrap();
        assert_eq!(g.allows(&a, false, true), Some(Scope::Session));
        assert_eq!(g.allows(&a, false, false), Some(Scope::Session));
        assert_eq!(g.allows(&a, true, true), None, "the microphone was not allowed");
        assert_eq!(g.allows(&process(11, 500), false, false), None, "another process of the program");
        assert_eq!(g.allows(&process(10, 900), false, false), None, "the same pid, another process");
        assert_eq!(g.allows(&Who::Window, false, false), None);
        g.grant(grant(a.clone(), Scope::Session, true, false)).unwrap();
        assert_eq!(g.allows(&a, true, true), Some(Scope::Session));
        assert_eq!(g.list().len(), 1);
        g.forget_ended(|pid, start| (pid, start) != (10, 500));
        assert_eq!(g.allows(&a, false, false), None, "ended");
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
        assert_eq!(next.allows(&Who::Window, false, false), None, "at once");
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
        assert_eq!(g.allows(&Who::Window, false, false), None);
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
