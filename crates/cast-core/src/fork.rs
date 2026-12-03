//! A new process and a GPU driver starting are never at once in this process.
//!
//! NVIDIA's EGL loads its GLX library, which registers a fork handler before the lock that handler takes exists: a
//! `fork` while another thread is in `eglInitialize`/`eglMakeCurrent` for the first time crashes in that handler
//! (`pthread_mutex_lock(NULL)` in `libnvidia-glcore`, seen in the app's tests: a daemon started while the in-process
//! engine probed NVENC). The GPU's start and end take [`gpu_starting`]; every program this process starts takes
//! [`spawning`] while it is started (only `fork`/`exec`, not while it runs): [`spawn`], [`output`] and [`status`] do it
//! (tests too: a test's `sh` is a fork like any other).

use std::path::Path;
use std::process::{Child, Command, ExitStatus, Output, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{PoisonError, RwLock, RwLockReadGuard, RwLockWriteGuard};
use std::time::Duration;

static LOCK: RwLock<()> = RwLock::new(());

/// Held while a program is started (several at once are fine).
pub fn spawning() -> RwLockReadGuard<'static, ()> {
    LOCK.read().unwrap_or_else(PoisonError::into_inner)
}

/// Held while a GPU context (EGL) starts or ends: no program is started meanwhile.
pub fn gpu_starting() -> RwLockWriteGuard<'static, ()> {
    LOCK.write().unwrap_or_else(PoisonError::into_inner)
}

/// Waits until no program is being started by [`spawn`] (each one has reached its exec, so no child still holds a copy
/// of this process's descriptors) and holds that while the guard lives.
pub fn no_start_in_flight() -> RwLockWriteGuard<'static, ()> {
    LOCK.write().unwrap_or_else(PoisonError::into_inner)
}

/// Starts `cmd` holding [`spawning`]. A program that is busy for a moment ("text file busy": another thread of this
/// process forked while it still had the file open for writing, and that child has not reached its own exec yet) is
/// tried again for up to a second; any other error is returned at once.
pub fn spawn(cmd: &mut Command) -> std::io::Result<Child> {
    let mut tries = 0;
    loop {
        let r = {
            let _starting = spawning();
            cmd.spawn()
        };
        match r {
            Err(e) if e.raw_os_error() == Some(libc::ETXTBSY) && tries < 50 => {
                tries += 1;
                std::thread::sleep(Duration::from_millis(20));
            }
            r => return r,
        }
    }
}

/// [`spawn`], then its output (standard input empty, output and error read), like `Command::output`.
pub fn output(cmd: &mut Command) -> std::io::Result<Output> {
    spawn(cmd.stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped()))?.wait_with_output()
}

/// [`spawn`], then how it ended, like `Command::status`.
pub fn status(cmd: &mut Command) -> std::io::Result<ExitStatus> {
    spawn(cmd)?.wait()
}

/// Writes a program at `path` to be run right away: to a new file next to it (owner-only, executable), synced and
/// closed, then renamed over `path`. Nothing ever runs a half-written program, and no descriptor open for writing is
/// left on the file that runs.
pub fn write_program(path: &Path, bytes: impl AsRef<[u8]>) -> std::io::Result<()> {
    use std::io::Write as _;
    use std::os::unix::fs::OpenOptionsExt as _;
    static N: AtomicU64 = AtomicU64::new(0);
    let name = path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
    let tmp = path.with_file_name(format!(".{name}.{}-{}.new", std::process::id(), N.fetch_add(1, Ordering::Relaxed)));
    {
        let mut f = std::fs::OpenOptions::new().write(true).create_new(true).mode(0o700).open(&tmp)?;
        f.write_all(bytes.as_ref())?;
        f.sync_all()?;
    }
    std::fs::rename(&tmp, path).inspect_err(|_| {
        let _ = std::fs::remove_file(&tmp);
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// While the GPU starts, a program waits to be started; programs started together do not wait for each other.
    #[test]
    fn a_program_waits_while_the_gpu_starts() {
        let a = spawning();
        let b = spawning();
        drop((a, b));
        let gpu = gpu_starting();
        let (tx, rx) = std::sync::mpsc::channel();
        let t = std::thread::spawn(move || {
            let _s = spawning();
            tx.send(()).unwrap();
        });
        assert!(rx.recv_timeout(std::time::Duration::from_millis(200)).is_err(), "it waited");
        drop(gpu);
        rx.recv_timeout(std::time::Duration::from_secs(5)).expect("then it went");
        t.join().unwrap();
    }

    /// A program busy for a moment (open for writing somewhere: "text file busy") is started once it is not: the start
    /// waits, it does not fail.
    #[test]
    fn a_program_busy_for_a_moment_is_started_when_it_is_free() {
        let dir = std::env::temp_dir().join(format!("cast-core-busy-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let p = dir.join("busy");
        write_program(&p, "#!/bin/sh\necho free\n").unwrap();
        // held open for writing (as another thread's fork would, until its exec)
        let writing = std::fs::OpenOptions::new().write(true).open(&p).unwrap();
        assert_eq!(Command::new(&p).spawn().err().and_then(|e| e.raw_os_error()), Some(libc::ETXTBSY), "(busy, as set up)");
        let release = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(200));
            drop(writing);
        });
        let out = output(&mut Command::new(&p)).expect("started once free");
        assert_eq!(String::from_utf8_lossy(&out.stdout).trim(), "free");
        release.join().unwrap();
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A program written with write_program runs at once, from many threads that write and run their own at the same
    /// time (the "text file busy" of a program still open for writing in another thread's fork is waited out).
    #[test]
    fn programs_written_and_run_at_once_from_many_threads() {
        let dir = std::env::temp_dir().join(format!("cast-core-fork-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let runs: Vec<_> = (0..8)
            .map(|i| {
                let dir = dir.clone();
                std::thread::spawn(move || {
                    for j in 0..20 {
                        let p = dir.join(format!("p{i}"));
                        write_program(&p, format!("#!/bin/sh\necho {i}-{j}\n")).unwrap();
                        let out = output(&mut Command::new(&p)).unwrap();
                        assert_eq!(String::from_utf8_lossy(&out.stdout).trim(), format!("{i}-{j}"));
                    }
                })
            })
            .collect();
        for r in runs {
            r.join().unwrap();
        }
        assert!(status(&mut Command::new("true")).unwrap().success());
        let left: Vec<_> = std::fs::read_dir(&dir).unwrap().flatten().filter(|e| e.file_name().to_string_lossy().ends_with(".new")).collect();
        assert!(left.is_empty(), "no half-written file left");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
