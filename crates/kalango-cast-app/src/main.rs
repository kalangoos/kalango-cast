//! Kalango Cast's app: the studio window of the recording engine (`kalango-castd`).

/// Writes a line on stderr and ignores a failure: the terminal the app was started from may be gone (EIO), and that
/// must never panic the app (a recording is being finished).
macro_rules! say {
    ($($arg:tt)*) => {{
        use std::io::Write as _;
        // (the system's errors in plain words: never "os error N")
        let _ = writeln!(std::io::stderr(), "{}", cast_core::text::humane(&format!($($arg)*)));
    }};
}
pub(crate) use say;

mod add_source;
mod after_director;
mod after_recording;
mod app;
mod ask;
mod audio;
mod broadcast;
mod caption_layer;
mod captions;
mod client;
mod colour;
mod control;
mod daemon;
mod dialogs;
mod director;
mod files;
mod first_use;
mod groups;
#[cfg(test)]
mod gtk_thread;
mod iso;
mod kept;
mod layer_images;
mod levels;
mod model;
mod model_servers;
mod motion;
mod obsws;
mod otio_export;
mod panic_key;
mod performance;
mod phone;
mod planned;
mod player;
mod privacy;
mod project_export;
mod recap;
mod recovery;
mod scene_editor;
mod scenes;
mod settings;
mod speakers;
mod studio;
mod style;
mod ui;
mod vertical;

/// For the tests that need GTK (a display): GTK belongs to one thread of the process, so each such test runs its body
/// there, one after the other (round 36: two of them, each on a thread of its own, could not both have GTK).
#[cfg(test)]
pub(crate) fn on_gtk(body: impl FnOnce() + Send + 'static) {
    use std::sync::mpsc::{channel, Sender};
    type Job = (Box<dyn FnOnce() + Send>, Sender<std::thread::Result<()>>);
    static GTK: std::sync::OnceLock<std::sync::Mutex<Sender<Job>>> = std::sync::OnceLock::new();
    let jobs = GTK.get_or_init(|| {
        let (tx, rx) = channel::<Job>();
        std::thread::Builder::new()
            .name("gtk-tests".into())
            .spawn(move || {
                let ready = gtk::init().map_err(|e| format!("a display (run it under xvfb-run -a): {e}"));
                for (job, back) in rx {
                    let r = match &ready {
                        Ok(()) => std::panic::catch_unwind(std::panic::AssertUnwindSafe(job)),
                        Err(e) => Err(Box::new(e.clone()) as Box<dyn std::any::Any + Send>),
                    };
                    let _ = back.send(r);
                }
            })
            .expect("a thread for GTK");
        std::sync::Mutex::new(tx)
    });
    let (back, done) = channel();
    jobs.lock().unwrap_or_else(|e| e.into_inner()).send((Box::new(body), back)).expect("the GTK thread");
    if let Err(p) = done.recv().expect("the GTK thread") {
        std::panic::resume_unwind(p);
    }
}

/// What a test puts before a program it starts so that the program dies with the test (SIGKILL when the thread that
/// started it ends, the test's whole process included, killed from outside or not): `setpriv --pdeathsig KILL`, which
/// asks it of the kernel and runs the program in its own place (no fork in the test process, whose forks a test counts).
/// Empty without setpriv. Also for a test's scripts, before the programs they start (`$HOLD sleep 30`): round 40, a
/// stand-in's `sleep 30` outlived its killed stand-in.
#[cfg(test)]
pub(crate) fn hold() -> &'static [&'static str] {
    if std::path::Path::new("/usr/bin/setpriv").exists() {
        &["/usr/bin/setpriv", "--pdeathsig", "KILL", "--"]
    } else {
        &[]
    }
}

/// `program`, started by a test, dying with it ([`hold`]); `$HOLD` in its environment is the same, for what it starts.
#[cfg(test)]
pub(crate) fn dies_with_test(program: impl AsRef<std::ffi::OsStr>) -> std::process::Command {
    let mut cmd = match hold().split_first() {
        Some((first, rest)) => {
            let mut c = std::process::Command::new(first);
            c.args(rest).arg(program);
            c
        }
        None => std::process::Command::new(program),
    };
    cmd.env("HOLD", hold().join(" "));
    cmd
}

/// Runs the ignored test `name` (one that needs a display) on every run of the tests, without the person's display: a
/// private X server (Xvfb, `-displayfd`) and a child process of this test binary on it. Without Xvfb it says so and is
/// skipped.
#[cfg(test)]
pub(crate) fn on_private_display(name: &str) {
    use std::process::Stdio;
    let mut number = String::new();
    let xvfb = dies_with_test("Xvfb")
        .args(["-displayfd", "1", "-nolisten", "tcp", "-screen", "0", "1280x900x24"])
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn();
    let mut xvfb = xvfb.ok();
    // Xvfb says its display number once it is ready (nothing: it is not installed, or it could not start)
    if let Some(out) = xvfb.as_mut().and_then(|x| x.stdout.take()) {
        let _ = std::io::BufRead::read_line(&mut std::io::BufReader::new(out), &mut number);
    }
    let end = |x: &mut Option<std::process::Child>| {
        if let Some(x) = x {
            let _ = (x.kill(), x.wait());
        }
    };
    if number.trim().is_empty() {
        end(&mut xvfb);
        eprintln!("no Xvfb here: {name} is skipped");
        return;
    }
    let scratch = cast_core::testing::path(&format!("kalango-cast-app-gtk-{}", name.replace("::", "-")));
    std::fs::create_dir_all(&scratch).unwrap();
    let out = dies_with_test(std::env::current_exe().unwrap())
        .args(["--exact", name, "--ignored", "--test-threads=1"])
        .env_clear()
        .env("PATH", "/usr/bin:/bin")
        .env("HOME", &scratch)
        .env("XDG_CACHE_HOME", &scratch)
        .env("XDG_RUNTIME_DIR", &scratch)
        .env("DISPLAY", format!(":{}", number.trim()))
        .env("GDK_BACKEND", "x11")
        .env("GSK_RENDERER", "cairo")
        .env("GTK_A11Y", "none")
        .env("LANG", "C.UTF-8")
        .output()
        .unwrap();
    end(&mut xvfb);
    let _ = std::fs::remove_dir_all(&scratch);
    let text = format!("{}{}", String::from_utf8_lossy(&out.stdout), String::from_utf8_lossy(&out.stderr));
    assert!(out.status.success() && text.contains("1 passed"), "{text}");
}

fn main() -> gtk::glib::ExitCode {
    // other programs of the same user must not be able to read this process (the consent secret lives in its memory)
    // SAFETY: prctl with PR_SET_DUMPABLE and a plain integer argument.
    unsafe { libc::prctl(libc::PR_SET_DUMPABLE, 0, 0, 0, 0) };
    // its exports write files: past a `ulimit -f`, told, not killed (F7)
    cast_core::no_death_by_file_size();
    // the guard of the model servers this run's agents start: it ends them when the app ends, however it ends
    let args: Vec<std::ffi::OsString> = std::env::args_os().take(3).collect();
    if args.get(1).is_some_and(|a| a == model_servers::GUARD_ARG) {
        let Some(folder) = args.get(2) else { std::process::exit(2) };
        model_servers::guard_main(std::path::Path::new(folder));
    }
    let code = app::run();
    model_servers::closing();
    code
}

/// Counts the allocations each thread makes, for the tests that prove a hot path makes none per piece.
#[cfg(test)]
mod counting {
    use std::alloc::{GlobalAlloc, Layout, System};
    use std::cell::Cell;

    thread_local! {
        static COUNT: Cell<u64> = const { Cell::new(0) };
    }

    struct Counting;

    fn count() {
        // a thread being torn down may not reach its counter: not counted, never a panic in the allocator
        let _ = COUNT.try_with(|c| c.set(c.get() + 1));
    }

    // SAFETY: every call is passed on to the system allocator unchanged; counting touches only a thread-local Cell that
    // needs no allocation (const-initialised, no destructor).
    unsafe impl GlobalAlloc for Counting {
        unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
            count();
            // SAFETY: the caller's layout, as GlobalAlloc::alloc requires.
            unsafe { System.alloc(layout) }
        }
        unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
            count();
            // SAFETY: as above.
            unsafe { System.alloc_zeroed(layout) }
        }
        unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
            count();
            // SAFETY: ptr and layout come from this allocator (which is the system's), as GlobalAlloc::realloc requires.
            unsafe { System.realloc(ptr, layout, new_size) }
        }
        unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
            // SAFETY: ptr and layout come from this allocator, as GlobalAlloc::dealloc requires.
            unsafe { System.dealloc(ptr, layout) }
        }
    }

    #[global_allocator]
    static ALLOCATOR: Counting = Counting;

    /// The allocations this thread made so far.
    pub fn allocations() -> u64 {
        COUNT.with(Cell::get)
    }
}
