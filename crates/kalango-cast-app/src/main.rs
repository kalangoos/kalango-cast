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
mod after_recording;
mod app;
mod audio;
mod client;
mod control;
mod daemon;
mod first_use;
mod iso;
mod model;
mod motion;
mod performance;
mod planned;
mod recovery;
mod studio;
mod style;
mod ui;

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

fn main() -> gtk::glib::ExitCode {
    // other programs of the same user must not be able to read this process (the consent secret lives in its memory)
    // SAFETY: prctl with PR_SET_DUMPABLE and a plain integer argument.
    unsafe { libc::prctl(libc::PR_SET_DUMPABLE, 0, 0, 0, 0) };
    app::run()
}
