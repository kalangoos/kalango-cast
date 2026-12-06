//! A disk that does not finish what was written (its syncs never return): a writer given up after a failure is dropped
//! at once (round 32: the drop waited for the disk, and the person was told only after it); its publisher ends on its
//! own when the disk comes back; past 16 publishers given up and held in a sync by one disk no new file is begun on
//! that disk, so the threads never pile up, while other disks go on (round 33: the count was the process's: one stuck
//! disk stopped recordings anywhere); and a publisher counts only while its disk holds it in a sync (round 33: every
//! one given up counted until it ended; and one that ended as it was given up could stay counted, the M6 mutant). Alone
//! in its own test binary: the counts are the process's.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use cast_core::VideoCodec;
use cast_mux::{avc, publishers_waiting_on, Config, VideoTrack, Writer};

/// This test binary's folder (one per run), removed when the binary ends, pass or fail (round 35: the tests left their
/// files in target/tmp).
static TEST_ROOT: std::sync::OnceLock<std::path::PathBuf> = std::sync::OnceLock::new();

fn test_root() -> &'static std::path::Path {
    TEST_ROOT.get_or_init(|| {
        extern "C" fn clean() {
            if let Some(d) = TEST_ROOT.get() {
                let _ = std::fs::remove_dir_all(d);
            }
        }
        let d = std::path::Path::new(env!("CARGO_TARGET_TMPDIR")).join(format!("{}-{}", env!("CARGO_CRATE_NAME"), std::process::id()));
        let _ = std::fs::create_dir_all(&d);
        // SAFETY: registers a plain function with no arguments, run once at the process's end
        unsafe { libc::atexit(clean) };
        d
    })
}

const PARAMS: &[u8] =
    &[0, 0, 0, 1, 0x67, 0x64, 0x00, 0x28, 0xac, 0xd9, 0x40, 0x78, 0x02, 0x27, 0xe5, 0x84, 0, 0, 0, 1, 0x68, 0xeb, 0xe3, 0xcb, 0x22, 0xc0];

fn wait_until(what: &str, f: impl Fn() -> bool) {
    let end = Instant::now() + Duration::from_secs(20);
    while !f() {
        assert!(Instant::now() < end, "timed out: {what}");
        std::thread::sleep(Duration::from_millis(5));
    }
}

fn config() -> Config {
    Config {
        video: Some(VideoTrack { codec: VideoCodec::H264, width: 640, height: 360, config: avc::avcc(PARAMS).unwrap() }),
        audio: vec![],
        fragment_ns: 2_000_000_000,
        sync: true,
    }
}

/// A fragment for the writer's publisher to sync.
fn a_fragment(w: &mut Writer) {
    let mut sample = Vec::new();
    for (ms, key) in [(0u64, true), (2_100, true)] {
        let au = [&[0u8, 0, 0, 1, if key { 0x65 } else { 0x41 }][..], &[3u8; 40][..]].concat();
        avc::annexb_to_sample(VideoCodec::H264, &au, &mut sample);
        w.write_video(&sample, ms * 1_000_000, key).unwrap();
    }
}

fn dev(p: &Path) -> u64 {
    std::os::unix::fs::MetadataExt::dev(&std::fs::metadata(p).unwrap())
}

/// The folder [`another_disk`] made: removed when the binary ends, pass or fail (round 36: a failing run left it).
static OTHER: std::sync::OnceLock<PathBuf> = std::sync::OnceLock::new();

/// A folder on another disk than `than` (a memory one: /dev/shm, or the runtime folder), for the other recordings.
fn another_disk(than: &Path) -> PathBuf {
    extern "C" fn clean() {
        if let Some(d) = OTHER.get() {
            let _ = std::fs::remove_dir_all(d);
        }
    }
    let mut candidates = vec![PathBuf::from("/dev/shm")];
    candidates.extend(std::env::var_os("XDG_RUNTIME_DIR").map(PathBuf::from));
    for c in candidates {
        let d = c.join(format!("kalango-cast-mux-stuck-{}", std::process::id()));
        if std::fs::create_dir_all(&d).is_ok() && dev(&d) != dev(than) {
            if OTHER.set(d.clone()).is_ok() {
                // SAFETY: registers a plain function with no arguments, run once at the process's end
                unsafe { libc::atexit(clean) };
            }
            return d;
        }
        let _ = std::fs::remove_dir_all(&d);
    }
    panic!("no folder on another disk than {}", than.display());
}

#[test]
fn a_stuck_disk_holds_no_one_and_no_other_disk_and_never_piles_up_threads() {
    let d = test_root().join("cast-mux-stuck-disk");
    let _ = std::fs::remove_dir_all(&d);
    std::fs::create_dir_all(&d).unwrap();
    let other = another_disk(&d);
    let config = config();
    // (a drop that waits for the disk would wait forever here: a watchdog lets the disk come back after 5 s, so such a
    // drop fails the test below instead of hanging it)
    let all: Arc<Mutex<Vec<Arc<AtomicBool>>>> = Default::default();
    {
        let all = all.clone();
        std::thread::spawn(move || loop {
            std::thread::sleep(Duration::from_secs(5));
            for f in all.lock().unwrap().iter() {
                f.store(false, Ordering::Release);
            }
        });
    }

    // given up on a healthy disk, after their syncs came back (a recording where no frame came: its header only; one
    // with fragments): none counts, however many, and new files are begun
    for k in 0..40 {
        let mut w = Writer::create(&d.join(format!("ok-{k}.mp4")), &config, true).unwrap();
        if k % 2 == 1 {
            a_fragment(&mut w);
        }
        assert!(w.wait_published(Duration::from_secs(20)));
        let watch = w.publisher_watch().unwrap();
        drop(w);
        wait_until("the publisher ended", || watch.ended());
        assert_eq!(publishers_waiting_on(&d), 0, "a publisher whose sync came back counts");
    }

    // a publisher given up while held in a sync counts until the sync comes back; then it ends and counts no more
    let mut w = Writer::create(&d.join("one.mp4"), &config, true).unwrap();
    let stuck = w.stuck_disk();
    stuck.store(true, Ordering::Release);
    all.lock().unwrap().push(stuck.clone());
    a_fragment(&mut w);
    let watch = w.publisher_watch().unwrap();
    drop(w);
    wait_until("one held", || publishers_waiting_on(&d) == 1);
    assert!(watch.given_up() && !watch.ended());
    stuck.store(false, Ordering::Release);
    wait_until("it ended", || watch.ended());
    assert_eq!(publishers_waiting_on(&d), 0, "one that ended counts");

    // a recording held in a sync while it still records does not count; once it is stopped (released: its file is
    // being finished on a thread of its own) it does, at once, though its publisher's sync began before (round 34)
    let mut w = Writer::create(&d.join("released.mp4"), &config, true).unwrap();
    let stuck = w.stuck_disk();
    stuck.store(true, Ordering::Release);
    all.lock().unwrap().push(stuck.clone());
    let released = Arc::new(AtomicBool::new(false));
    w.released_by(released.clone());
    a_fragment(&mut w);
    let watch = w.publisher_watch().unwrap();
    std::thread::sleep(Duration::from_millis(100));
    assert_eq!(publishers_waiting_on(&d), 0, "a recording that goes on counts");
    released.store(true, Ordering::SeqCst);
    assert_eq!(publishers_waiting_on(&d), 1, "a stopped recording held by its disk does not count");
    stuck.store(false, Ordering::Release);
    wait_until("its sync came back", || publishers_waiting_on(&d) == 0);
    w.finish().unwrap();
    assert!(watch.ended());

    // a clip (written at once, no sync on the way: a replay's) is released from the start: held in its last sync by
    // the disk, it counts too (round 35: they did not, and each clip asked on a stuck disk left a thread)
    let clip_config = Config { sync: false, ..config.clone() };
    let mut clip = Writer::create(&d.join("clip.mp4"), &clip_config, true).unwrap();
    clip.released_by(Arc::new(AtomicBool::new(true)));
    let stuck = clip.stuck_disk();
    stuck.store(true, Ordering::Release);
    all.lock().unwrap().push(stuck.clone());
    a_fragment(&mut clip);
    let finishing = std::thread::spawn(move || clip.finish());
    wait_until("the clip held in its last sync", || publishers_waiting_on(&d) == 1);
    stuck.store(false, Ordering::Release);
    assert!(finishing.join().unwrap().is_ok());
    assert_eq!(publishers_waiting_on(&d), 0);

    // 16 held by this disk: no file is begun on it (not even an empty one), while another disk goes on
    let mut flags = Vec::new();
    for k in 0..16 {
        let mut w = Writer::create(&d.join(format!("{k}.mp4")), &config, true).unwrap();
        let stuck = w.stuck_disk();
        stuck.store(true, Ordering::Release);
        all.lock().unwrap().push(stuck.clone());
        a_fragment(&mut w);
        let t = Instant::now();
        drop(w);
        assert!(t.elapsed() < Duration::from_millis(100), "the drop waited {:?} for the disk", t.elapsed());
        flags.push(stuck);
    }
    wait_until("16 publishers given up and held", || publishers_waiting_on(&d) == 16);
    assert_eq!(publishers_waiting_on(&other), 0, "another disk holds none");
    let Err(e) = Writer::create(&d.join("17.mp4"), &config, true) else { panic!("a 17th file begun on a stuck disk") };
    assert!(!e.to_string().is_empty());
    assert!(!d.join("17.mp4").exists(), "an empty file left on the stuck disk");
    // (a clip neither, made here or opened by its caller)
    assert!(Writer::create(&d.join("17-clip.mp4"), &Config { sync: false, ..config.clone() }, true).is_err(), "a clip begun on a stuck disk");
    let opened = std::fs::File::create(d.join("17-clip-opened.mp4")).unwrap();
    assert!(Writer::from_file(opened, &Config { sync: false, ..config.clone() }).is_err(), "a clip opened on a stuck disk begun");
    // (nor on a file opened there by the caller: a replacement's)
    let opened = std::fs::File::create(d.join("17-opened.mp4")).unwrap();
    assert!(Writer::from_file(opened, &config).is_err(), "a file opened on a stuck disk begun");
    let elsewhere = other.join("elsewhere.mp4");
    let mut w = Writer::create(&elsewhere, &config, true).expect("another disk is not held by this one");
    a_fragment(&mut w);
    w.finish().unwrap();
    // the disk comes back: each ends on its own, and new files are begun again
    for f in &flags {
        f.store(false, Ordering::Release);
    }
    wait_until("the publishers ended", || publishers_waiting_on(&d) == 0);
    Writer::create(&d.join("18.mp4"), &config, true).unwrap().finish().unwrap();
    let _ = std::fs::remove_dir_all(&d);
    let _ = std::fs::remove_dir_all(&other);
}
