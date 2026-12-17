//! Test seam (round 36, docs/GRAVADOR-TEMPO.md item 6): no thread touches the filesystem while it holds the daemon's
//! lock. A seccomp filter on a test's thread (and on every thread it starts afterwards) hands each filesystem syscall
//! to a supervisor thread, which notes it when its thread holds the lock, holds it while the "disk" is stuck, then lets
//! it run. The daemon's lock says who holds it ([`holding`], [`released`]: only in the tests).

use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

/// The threads (tids) holding a daemon's lock now (each test has its own daemon: the threads tell them apart).
static HOLDERS: Mutex<Vec<i32>> = Mutex::new(Vec::new());

fn tid() -> i32 {
    // SAFETY: gettid has no preconditions.
    unsafe { libc::gettid() }
}

fn holders() -> std::sync::MutexGuard<'static, Vec<i32>> {
    HOLDERS.lock().unwrap_or_else(|e| e.into_inner())
}

/// This thread took the daemon's lock.
pub fn holding() {
    holders().push(tid());
}

/// This thread let the daemon's lock go.
pub fn released() {
    let t = tid();
    let mut h = holders();
    if let Some(i) = h.iter().position(|x| *x == t) {
        h.swap_remove(i);
    }
}

/// What a watch saw, and the switch of its stuck disk.
#[derive(Default)]
pub struct Watch {
    /// The filesystem syscalls made with the daemon's lock held: (syscall number, thread).
    pub under_lock: Mutex<Vec<(i32, i32)>>,
    /// How many it saw in all (the watch works).
    pub seen: std::sync::atomic::AtomicUsize,
    /// While set, every filesystem syscall of the watched threads waits (a disk that does not answer).
    pub stuck: AtomicBool,
}

/// The filesystem's syscalls (x86-64): by path, and on an open file (a stuck disk holds both).
const WATCHED: &[libc::c_long] = &[
    libc::SYS_open,
    libc::SYS_openat,
    libc::SYS_openat2,
    libc::SYS_creat,
    libc::SYS_close,
    libc::SYS_stat,
    libc::SYS_lstat,
    libc::SYS_fstat,
    libc::SYS_newfstatat,
    libc::SYS_statx,
    libc::SYS_statfs,
    libc::SYS_fstatfs,
    libc::SYS_access,
    libc::SYS_faccessat,
    libc::SYS_faccessat2,
    libc::SYS_readlink,
    libc::SYS_readlinkat,
    libc::SYS_mkdir,
    libc::SYS_mkdirat,
    libc::SYS_rmdir,
    libc::SYS_rename,
    libc::SYS_renameat,
    libc::SYS_renameat2,
    libc::SYS_link,
    libc::SYS_linkat,
    libc::SYS_unlink,
    libc::SYS_unlinkat,
    libc::SYS_symlink,
    libc::SYS_symlinkat,
    libc::SYS_truncate,
    libc::SYS_ftruncate,
    libc::SYS_fallocate,
    libc::SYS_fsync,
    libc::SYS_fdatasync,
    libc::SYS_sync,
    libc::SYS_syncfs,
    libc::SYS_sync_file_range,
    libc::SYS_flock,
    libc::SYS_getdents64,
    libc::SYS_chmod,
    libc::SYS_fchmod,
    libc::SYS_fchmodat,
    libc::SYS_chown,
    libc::SYS_fchown,
    libc::SYS_fchownat,
    libc::SYS_lchown,
    libc::SYS_utimensat,
    libc::SYS_pread64,
    libc::SYS_pwrite64,
    libc::SYS_preadv,
    libc::SYS_pwritev,
    libc::SYS_copy_file_range,
];

const AUDIT_ARCH_X86_64: u32 = 0xc000_003e;

/// The filter: on x86-64, a watched syscall goes to the supervisor; anything else runs.
fn filter() -> Vec<libc::sock_filter> {
    let stmt = |code: u32, k: u32| libc::sock_filter { code: code as u16, jt: 0, jf: 0, k };
    let jeq = |k: u32, jt: u8, jf: u8| libc::sock_filter { code: (libc::BPF_JMP | libc::BPF_JEQ | libc::BPF_K) as u16, jt, jf, k };
    let n = WATCHED.len() as u8;
    let mut f = vec![
        // seccomp_data.arch
        stmt(libc::BPF_LD | libc::BPF_W | libc::BPF_ABS, 4),
        jeq(AUDIT_ARCH_X86_64, 0, n + 1),
        // seccomp_data.nr
        stmt(libc::BPF_LD | libc::BPF_W | libc::BPF_ABS, 0),
    ];
    for (i, nr) in WATCHED.iter().enumerate() {
        f.push(jeq(*nr as u32, n - i as u8, 0));
    }
    f.push(stmt(libc::BPF_RET | libc::BPF_K, libc::SECCOMP_RET_ALLOW));
    f.push(stmt(libc::BPF_RET | libc::BPF_K, libc::SECCOMP_RET_USER_NOTIF));
    f
}

/// Watches the calling thread and the threads it starts from now on (for good: a filter cannot be taken off; its
/// supervisor stays for the process's life). `None` where seccomp's user notification is not allowed (a sandbox).
pub fn watch_this_thread() -> Option<Arc<Watch>> {
    let w = Arc::new(Watch::default());
    let (tx, rx) = std::sync::mpsc::channel::<OwnedFd>();
    // the supervisor starts first: it is not watched itself
    let w2 = w.clone();
    std::thread::Builder::new()
        .name("lockwatch".into())
        .spawn(move || {
            if let Ok(fd) = rx.recv() {
                supervise(&fd, &w2);
            }
        })
        .ok()?;
    let prog = filter();
    let fprog = libc::sock_fprog { len: prog.len() as u16, filter: prog.as_ptr() as *mut libc::sock_filter };
    // SAFETY: prctl and seccomp get valid arguments; `fprog` points at `prog`, alive across the call; the fd returned is
    // fresh and owned below.
    unsafe {
        if libc::prctl(libc::PR_SET_NO_NEW_PRIVS, 1, 0, 0, 0) != 0 {
            return None;
        }
        let fd = libc::syscall(
            libc::SYS_seccomp,
            libc::SECCOMP_SET_MODE_FILTER,
            libc::SECCOMP_FILTER_FLAG_NEW_LISTENER,
            &fprog as *const libc::sock_fprog,
        );
        if fd < 0 {
            return None;
        }
        tx.send(OwnedFd::from_raw_fd(fd as i32)).ok()?;
    }
    Some(w)
}

fn supervise(fd: &OwnedFd, w: &Watch) {
    loop {
        // SAFETY: plain data, zeroed as the kernel wants it.
        let mut req: libc::seccomp_notif = unsafe { std::mem::zeroed() };
        // SAFETY: the listener fd is valid; the kernel fills `req`.
        let got = unsafe { libc::ioctl(fd.as_raw_fd(), libc::SECCOMP_IOCTL_NOTIF_RECV, &mut req) };
        if got < 0 {
            match std::io::Error::last_os_error().raw_os_error() {
                Some(libc::EINTR) | Some(libc::ENOENT) => continue,
                _ => return,
            }
        }
        let who = req.pid as i32;
        w.seen.fetch_add(1, Ordering::Relaxed);
        if holders().contains(&who) {
            w.under_lock.lock().unwrap_or_else(|e| e.into_inner()).push((req.data.nr, who));
        }
        while w.stuck.load(Ordering::Acquire) {
            std::thread::sleep(Duration::from_millis(2));
        }
        let resp = libc::seccomp_notif_resp { id: req.id, val: 0, error: 0, flags: libc::SECCOMP_USER_NOTIF_FLAG_CONTINUE as u32 };
        // SAFETY: as above (a request that went away meanwhile is ENOENT: nothing to do).
        unsafe { libc::ioctl(fd.as_raw_fd(), libc::SECCOMP_IOCTL_NOTIF_SEND, &resp) };
    }
}
