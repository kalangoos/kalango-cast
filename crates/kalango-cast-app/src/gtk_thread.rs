//! The one thread GTK runs on in the tests (it is initialized once per process, on one thread): every page test hands
//! its work to it, one at a time.

/// Runs `f` on the tests' GTK thread and waits for it; a panic there is a panic here.
pub(crate) fn on_gtk(f: impl FnOnce() + Send + 'static) {
    type Job = Box<dyn FnOnce() + Send>;
    static GTK: std::sync::OnceLock<std::sync::Mutex<std::sync::mpsc::Sender<Job>>> = std::sync::OnceLock::new();
    let tx = GTK
        .get_or_init(|| {
            let (tx, rx) = std::sync::mpsc::channel::<Job>();
            std::thread::spawn(move || {
                gtk::init().expect("a display");
                for job in rx {
                    job();
                }
            });
            std::sync::Mutex::new(tx)
        })
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .clone();
    let (done_tx, done_rx) = std::sync::mpsc::channel();
    tx.send(Box::new(move || {
        let _ = done_tx.send(std::panic::catch_unwind(std::panic::AssertUnwindSafe(f)));
    }))
    .unwrap();
    if let Err(p) = done_rx.recv().unwrap() {
        std::panic::resume_unwind(p);
    }
}
