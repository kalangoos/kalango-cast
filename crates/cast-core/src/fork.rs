//! A new process and a GPU driver starting are never at once in this process.
//!
//! NVIDIA's EGL loads its GLX library, which registers a fork handler before the lock that handler takes exists: a
//! `fork` while another thread is in `eglInitialize`/`eglMakeCurrent` for the first time crashes in that handler
//! (`pthread_mutex_lock(NULL)` in `libnvidia-glcore`, seen in the app's tests: a daemon started while the in-process
//! engine probed NVENC). The GPU's start and end take [`gpu_starting`]; every program this process starts takes
//! [`spawning`] while it is started (only `fork`/`exec`, not while it runs).

use std::sync::{PoisonError, RwLock, RwLockReadGuard, RwLockWriteGuard};

static LOCK: RwLock<()> = RwLock::new(());

/// Held while a program is started (several at once are fine).
pub fn spawning() -> RwLockReadGuard<'static, ()> {
    LOCK.read().unwrap_or_else(PoisonError::into_inner)
}

/// Held while a GPU context (EGL) starts or ends: no program is started meanwhile.
pub fn gpu_starting() -> RwLockWriteGuard<'static, ()> {
    LOCK.write().unwrap_or_else(PoisonError::into_inner)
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
}
