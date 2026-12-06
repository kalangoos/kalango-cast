//! What the person allowed for longer than one request: "this session" (until the service ends, in memory only) or
//! "always for this app" (kept in a file of the person's, read when the service starts). Always for one program, as the
//! service tells programs apart (the executable the kernel says the connected process runs, checked with its pidfd, and
//! what is in that file), never by a name a program gives itself; never for "any program".

use std::io::{Read, Write};
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use sha2::{Digest, Sha256};

/// Who a grant is for.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum Who {
    /// The Kalango Cast window: the app that started this service, or its registered consent handler (both known by the
    /// secret the app gave the service). It decides the person's questions already: allowing its own recordings adds
    /// nothing another program could use.
    Window,
    /// A program, by its executable: where it is, and what is in it (the SHA-256 of the file the process runs). Another
    /// file at that path (an update, a replacement) is another program.
    Program { path: String, sha256: String },
}

/// How long a grant lasts.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Scope {
    /// Until the service ends (in memory only).
    Session,
    /// Until the person removes it (kept in the file, read at every start).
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

/// One grant: a program may start recordings without the person being asked, capturing no more than they allowed.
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
            Who::Program { path, sha256 } => format!("{}:{}:{}", self.scope.word(), &sha256[..16.min(sha256.len())], path),
        }
    }

    /// Whether it lets `who` capture this without asking: the very program, and no sound it was not allowed.
    pub fn covers(&self, who: &Who, mic: bool, sound: bool) -> bool {
        self.who == *who && (self.mic || !mic) && (self.sound || !sound)
    }
}

/// The largest file of grants read (a bigger one is not the service's: nothing in it is taken).
const MOST_BYTES: u64 = 256 * 1024;

/// The first line of the file: what it is, and its version.
const HEADER: &str = "# kalango-cast grants v1";

/// The grants of one service: the session's and the person's "always" ones (`file`: where those are kept; none: in
/// memory only, as in the tests).
#[derive(Default)]
pub struct Grants {
    list: Mutex<Vec<Grant>>,
    file: Option<PathBuf>,
    /// Why the file could not be used when the service started (nothing in it was taken), said once.
    problem: Option<String>,
}

impl Grants {
    /// The person's grants, from `file` ("always" ones; a file that is not safely theirs is not read: nothing in it is
    /// taken, and why is kept for the service to say).
    pub fn from_file(file: PathBuf) -> Self {
        let (list, problem) = match read_file(&file) {
            Ok(list) => (list, None),
            Err(why) => (Vec::new(), Some(why)),
        };
        Grants { list: Mutex::new(list), file: Some(file), problem }
    }

    /// Where the person's grants are kept: `$XDG_CONFIG_HOME/kalango/cast-grants` (`~/.config/...`).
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

    /// Whether `who` may start a recording that captures this (`mic`, `sound`) without asking, and by which grant.
    pub fn allows(&self, who: &Who, mic: bool, sound: bool) -> Option<Scope> {
        self.lock().iter().find(|g| g.covers(who, mic, sound)).map(|g| g.scope)
    }

    /// Every grant, the "always" ones first.
    pub fn list(&self) -> Vec<Grant> {
        let mut l = self.lock().clone();
        l.sort_by_key(|g| (g.scope == Scope::Session, g.since));
        l
    }

    /// Gives `who` a grant (what it may capture adds to what an earlier grant of the same scope allowed). An "always"
    /// one is written to the file first: if it cannot be, nothing changes and why is said.
    pub fn grant(&self, g: Grant) -> Result<(), String> {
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

    /// Removes the grant named `key` (see [`Grant::key`]); whether there was one. An "always" one is removed from the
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

    /// Writes the "always" grants of `list` to the file (none kept in memory only).
    fn persist(&self, list: &[Grant]) -> Result<(), String> {
        let Some(file) = &self.file else { return Ok(()) };
        write_file(file, list.iter().filter(|g| g.scope == Scope::Always)).map_err(|e| cast_core::text::humane(&e.to_string()))
    }
}

/// The file's grants. Only a regular file of ours that nobody else may read or write (0600, or less), not a link, not
/// too big; a line that is not a well-formed grant grants nothing.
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
    Ok(lines.filter_map(parse_line).collect())
}

/// One grant from its line, or nothing.
fn parse_line(line: &str) -> Option<Grant> {
    let v: serde_json::Value = serde_json::from_str(line).ok()?;
    let who = match &v["who"] {
        serde_json::Value::String(s) if s == "window" => Who::Window,
        w => {
            let path = w["path"].as_str()?;
            let sha256 = w["sha256"].as_str()?;
            let hex = sha256.len() == 64 && sha256.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b));
            if !path.starts_with('/') || !hex {
                return None;
            }
            Who::Program { path: path.to_string(), sha256: sha256.to_string() }
        }
    };
    Some(Grant { who, scope: Scope::Always, mic: v["mic"].as_bool()?, sound: v["sound"].as_bool()?, since: v["since"].as_u64().unwrap_or(0) })
}

/// Writes `grants` to `file`, all at once: a new file of ours (0600) beside it, synced, then put in its place (a crash
/// leaves the old file or the new, never half of one). The folder is made (0700) when it does not exist.
fn write_file<'a>(file: &Path, grants: impl Iterator<Item = &'a Grant>) -> std::io::Result<()> {
    let dir = file.parent().ok_or_else(|| std::io::Error::other("no folder"))?;
    if !dir.exists() {
        std::fs::DirBuilder::new().recursive(true).mode_0700().create(dir)?;
    }
    let mut text = format!("{HEADER}\n");
    for g in grants {
        let who = match &g.who {
            Who::Window => serde_json::json!("window"),
            Who::Program { path, sha256 } => serde_json::json!({"path": path, "sha256": sha256}),
        };
        text.push_str(&serde_json::json!({"who": who, "mic": g.mic, "sound": g.sound, "since": g.since}).to_string());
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

/// `DirBuilder` with the folder's mode.
trait Mode0700 {
    fn mode_0700(&mut self) -> &mut Self;
}

impl Mode0700 for std::fs::DirBuilder {
    fn mode_0700(&mut self) -> &mut Self {
        std::os::unix::fs::DirBuilderExt::mode(self, 0o700)
    }
}

/// The SHA-256 of an open file's content, in hex.
pub fn sha256_of(f: &mut std::fs::File) -> std::io::Result<String> {
    let mut h = Sha256::new();
    let mut buf = vec![0u8; 1 << 16];
    loop {
        let n = f.read(&mut buf)?;
        if n == 0 {
            break;
        }
        h.update(&buf[..n]);
    }
    Ok(h.finalize().iter().map(|b| format!("{b:02x}")).collect())
}

/// Whether the executable at `path` is one that runs other programs' code (a shell, an interpreter, a text tool that
/// runs programs, an editor, a debugger, the dynamic loader run by hand, a launcher): allowing it for longer would allow
/// every script it runs, so it is only ever allowed once.
pub fn runs_scripts(path: &str) -> bool {
    let name = path.rsplit('/').next().unwrap_or(path);
    const EXACT: [&str; 40] = [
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
        "busybox.static",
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
        "ld.so",
        "flatpak",
        "snap",
        "systemd-run",
        "nohup",
        "setsid",
        "unshare",
    ];
    const PREFIX: [&str; 18] = [
        "python", "pypy", "perl", "ruby", "node", "nodejs", "deno", "bun", "php", "lua", "tclsh", "wish", "java", "ld-linux", "ld-musl", "qemu-",
        "electron", "julia",
    ];
    EXACT.contains(&name) || PREFIX.iter().any(|p| name.starts_with(p))
}

/// Whether the executable at `path` is an app built on Electron or Chromium (its runtime's files beside it): such an app
/// takes code from its command line and its environment (a debugging port, "run as Node"), so it is only ever allowed
/// once.
pub fn chromium_based(path: &str) -> bool {
    let name = path.rsplit('/').next().unwrap_or(path);
    let Some(dir) = Path::new(path).parent() else { return false };
    let beside = ["resources/app.asar", "resources/electron.asar", "v8_context_snapshot.bin", "snapshot_blob.bin", "chrome_100_percent.pak"];
    ["chrome", "chromium", "electron"].iter().any(|p| name.starts_with(p)) || beside.iter().any(|f| dir.join(f).exists())
}

/// Whether an environment variable named `name` makes a program load or run code it was not built with (the dynamic
/// loader's, a C library's, a toolkit's or a runtime's plugins, preloads and options): a process started with one is
/// not the program the person allowed.
pub fn injects_code(name: &str) -> bool {
    const EXACT: [&str; 21] = [
        "GCONV_PATH",
        "GLIBC_TUNABLES",
        "GTK_MODULES",
        "GTK3_MODULES",
        "GTK_PATH",
        "GTK_IM_MODULE_FILE",
        "GIO_MODULE_DIR",
        "GIO_EXTRA_MODULES",
        "GDK_PIXBUF_MODULE_FILE",
        "GDK_PIXBUF_MODULEDIR",
        "LIBGL_DRIVERS_PATH",
        "LIBVA_DRIVERS_PATH",
        "VDPAU_DRIVER_PATH",
        "GBM_BACKENDS_PATH",
        "OPENSSL_CONF",
        "OPENSSL_ENGINES",
        "SPA_PLUGIN_DIR",
        "PIPEWIRE_MODULE_DIR",
        "MALLOC_CHECK_",
        "HOSTALIASES",
        "RESOLV_HOST_CONF",
    ];
    const PREFIX: [&str; 20] = [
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
        "DYLD_",
    ];
    EXACT.contains(&name) || PREFIX.iter().any(|p| name.starts_with(p))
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

    fn program(path: &str, sha: char) -> Who {
        Who::Program { path: path.into(), sha256: sha.to_string().repeat(64) }
    }

    fn grant(who: Who, scope: Scope, mic: bool, sound: bool) -> Grant {
        Grant { who, scope, mic, sound, since: 1 }
    }

    /// A grant lets only its program through, capturing no more than allowed; another file at the same path, the same
    /// file at another path, or a sound it was not allowed is asked again.
    #[test]
    fn a_grant_is_for_its_program_and_what_it_was_allowed() {
        let g = Grants::default();
        let a = program("/usr/bin/a", 'a');
        g.grant(grant(a.clone(), Scope::Session, false, true)).unwrap();
        assert_eq!(g.allows(&a, false, true), Some(Scope::Session));
        assert_eq!(g.allows(&a, false, false), Some(Scope::Session));
        assert_eq!(g.allows(&a, true, true), None, "the microphone was not allowed");
        assert_eq!(g.allows(&program("/usr/bin/a", 'b'), false, false), None, "another file at the path");
        assert_eq!(g.allows(&program("/tmp/a", 'a'), false, false), None, "the same file elsewhere");
        assert_eq!(g.allows(&Who::Window, false, false), None);
        // allowed again with the microphone: both now
        g.grant(grant(a.clone(), Scope::Session, true, false)).unwrap();
        assert_eq!(g.allows(&a, true, true), Some(Scope::Session));
        assert_eq!(g.list().len(), 1);
    }

    /// "Always" grants are kept in the file (0600, our format), read by the next service; "session" ones never are;
    /// removing one takes it out of the file too.
    #[test]
    fn always_grants_are_kept_and_session_ones_are_not() {
        let d = folder("keep");
        let file = d.join("kalango").join("cast-grants");
        let g = Grants::from_file(file.clone());
        assert!(g.problem().is_none() && g.list().is_empty());
        let a = program("/usr/bin/a", 'a');
        g.grant(grant(a.clone(), Scope::Always, true, true)).unwrap();
        g.grant(grant(Who::Window, Scope::Always, false, true)).unwrap();
        g.grant(grant(program("/usr/bin/s", 'f'), Scope::Session, false, false)).unwrap();
        let meta = std::fs::metadata(&file).unwrap();
        assert_eq!(meta.permissions().mode() & 0o777, 0o600);
        assert_eq!(std::fs::metadata(file.parent().unwrap()).unwrap().permissions().mode() & 0o777, 0o700);
        let next = Grants::from_file(file.clone());
        assert!(next.problem().is_none());
        assert_eq!(next.allows(&a, true, true), Some(Scope::Always));
        assert_eq!(next.allows(&Who::Window, false, true), Some(Scope::Always));
        assert_eq!(next.list().len(), 2, "the session's is not kept: {:?}", next.list());
        let key = next.list().iter().find(|g| g.who == a).unwrap().key();
        assert_eq!(next.revoke(&key), Ok(true));
        assert_eq!(next.allows(&a, false, false), None, "at once");
        assert_eq!(Grants::from_file(file.clone()).allows(&a, false, false), None, "and in the file");
        assert_eq!(next.revoke(&key), Ok(false));
        let _ = std::fs::remove_dir_all(&d);
    }

    /// A file that is not safely the person's is not read: another program could have written it to allow itself.
    #[test]
    fn a_file_others_could_write_grants_nothing() {
        let d = folder("unsafe");
        let file = d.join("cast-grants");
        let line =
            format!("{HEADER}\n{{\"who\":{{\"path\":\"/usr/bin/a\",\"sha256\":\"{}\"}},\"mic\":true,\"sound\":true,\"since\":1}}\n", "a".repeat(64));
        std::fs::write(&file, &line).unwrap();
        std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o644)).unwrap();
        let g = Grants::from_file(file.clone());
        assert!(g.problem().is_some() && g.list().is_empty(), "open to others");
        std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o600)).unwrap();
        assert_eq!(Grants::from_file(file.clone()).list().len(), 1, "only the person's");
        // a link to it is not followed
        let link = d.join("link");
        std::os::unix::fs::symlink(&file, &link).unwrap();
        assert!(Grants::from_file(link).problem().is_some());
        // another format, or lines that are not grants: nothing
        std::fs::write(&file, line.replacen("v1", "v9", 1)).unwrap();
        assert!(Grants::from_file(file.clone()).problem().is_some());
        let bad = format!(
            "{HEADER}\n{{\"who\":{{\"path\":\"rel\",\"sha256\":\"{}\"}},\"mic\":true,\"sound\":true}}\n{{\"who\":\"any\"}}\nnot json\n",
            "a".repeat(64)
        );
        std::fs::write(&file, bad).unwrap();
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
        let a = program("/usr/bin/a", 'a');
        assert!(g.grant(grant(a.clone(), Scope::Always, false, false)).is_err());
        assert_eq!(g.allows(&a, false, false), None);
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700)).unwrap();
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn interpreters_and_launchers_run_scripts() {
        let runners = [
            "/usr/bin/python3",
            "/usr/bin/python3.12",
            "/bin/bash",
            "/usr/bin/env",
            "/usr/bin/node",
            "/usr/bin/perl5.38",
            "/bin/sh",
            "/usr/bin/gawk",
            "/usr/bin/mawk",
            "/usr/bin/gdb",
            "/usr/bin/nvim",
            "/usr/bin/Rscript",
            "/lib64/ld-linux-x86-64.so.2",
            "/usr/lib/electron/electron",
        ];
        for p in runners {
            assert!(runs_scripts(p), "{p}");
        }
        for v in ["LD_PRELOAD", "LD_AUDIT", "LD_LIBRARY_PATH", "GCONV_PATH", "NODE_OPTIONS", "ELECTRON_RUN_AS_NODE", "PYTHONPATH", "GTK_MODULES"] {
            assert!(injects_code(v), "{v}");
        }
        for v in ["HOME", "LANG", "PATH", "XDG_RUNTIME_DIR", "DISPLAY", "WAYLAND_DISPLAY"] {
            assert!(!injects_code(v), "{v}");
        }
        assert!(chromium_based("/opt/google/chrome/chrome") && !chromium_based("/usr/bin/sleep"));
        for p in ["/usr/bin/kalango-cast", "/usr/local/bin/obs", "/usr/bin/shotwell", "/usr/bin/envsubst-not"] {
            assert!(!runs_scripts(p), "{p}");
        }
    }
}
