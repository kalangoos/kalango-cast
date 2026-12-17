//! What the GPU tests share: when one cannot run here, it says so where the person running the tests sees it (the real
//! stderr, which `cargo test` does not capture), and a skip never hides a fault of ours.
//!
//! An NVIDIA GPU whose memory another program holds (a model server taking 22.7 of the 24 GB, 2026-12-17) opens no
//! NVENC session: the driver answers `NVENCSTATUS 2` (unsupported device) to our GL session and `10` (out of memory) to
//! ffmpeg's, with no session of anyone's open (`nvidia-smi --query-gpu=encoder.stats.sessionCount`: 0). That is no
//! fault of ours and the test is skipped. Only two cases skip ([`decide`]; after the start only the second,
//! [`decide_running`]):
//! - no NVIDIA GPU at all (no `/dev/nvidia0`, no `nvidia-smi`, and no NVENC status in the error): the CI;
//! - NVENC refused a session (`NVENCSTATUS 2` or `10`) while the GPU has less than [`FULL_MIB`] free and other processes
//!   (not this one) hold at least that much of it, both read from `nvidia-smi`.
//!
//! Everything else with an NVIDIA GPU here fails: the memory unreadable, the memory free, another error, or this
//! process holding the memory itself (a leak of ours). `KALANGO_CAST_NEED_GPU=1` turns every skip into a failure.
#![allow(dead_code)]

use std::ffi::OsStr;
use std::io::Write as _;
use std::process::Command;

/// Below this much free memory on the GPU (MiB), a session that would not open is the GPU being full.
pub const FULL_MIB: u64 = 1024;

/// What a GPU test does about an error.
#[derive(Debug, PartialEq, Eq)]
pub enum Decision {
    /// It cannot run here, through no fault of ours: said, and the test ends.
    Skip(String),
    /// A failure.
    Fail(String),
}

/// Whether `KALANGO_CAST_NEED_GPU` (its value) asks every GPU test to run: set, not empty and not "0".
pub fn need_gpu(value: Option<&OsStr>) -> bool {
    value.is_some_and(|v| !v.is_empty() && v != "0")
}

/// Whether `error` is NVENC refusing a new session (`NVENCSTATUS 2` or `10`, as whole numbers: never 21).
pub fn refused_session(error: &str) -> bool {
    error.match_indices("NVENCSTATUS ").any(|(at, m)| {
        let n: String = error[at + m.len()..].chars().take_while(char::is_ascii_digit).collect();
        n == "2" || n == "10"
    })
}

/// The decision about `error` (a recording that would not start, or an encoder of it that failed), from what was read
/// of the GPU: its free memory (`free_mib`, the largest of the GPUs; None: unreadable), what other processes hold of it
/// (`others_mib`; None: unreadable), whether an NVIDIA GPU is here (`gpu_present`), and whether every GPU test must run
/// (`need`).
pub fn decide(error: &str, free_mib: Option<u64>, others_mib: Option<u64>, gpu_present: bool, need: bool) -> Decision {
    // (an NVENC status in the error is the driver answering: the GPU is here whatever else says)
    let present = gpu_present || error.contains("NVENCSTATUS");
    let skip = if !present {
        Some(format!("no NVIDIA GPU here ({error})"))
    } else {
        match (refused_session(error), free_mib, others_mib) {
            (true, Some(free), Some(others)) if free < FULL_MIB && others >= FULL_MIB => Some(format!(
                "NVENC opens no session: the GPU has {free} MiB free and other processes hold {others} MiB of it (see \
                 nvidia-smi) — {error}"
            )),
            _ => None,
        }
    };
    match skip {
        Some(why) if need => Decision::Fail(format!("KALANGO_CAST_NEED_GPU is set and the GPU test cannot run: {why}")),
        Some(why) => Decision::Skip(why),
        None => Decision::Fail(format!("with an NVIDIA GPU here (free {free_mib:?} MiB, other processes {others_mib:?} MiB): {error}")),
    }
}

/// The decision about `error` of an encoder that failed after the recording started: an encoder ran, so "no NVIDIA
/// GPU" never applies (on Intel or AMD the recording starts with VA-API or OpenH264, and a fault of ours there is a
/// failure); only NVENC refusing a session with the GPU full by others is skipped.
pub fn decide_running(error: &str, free_mib: Option<u64>, others_mib: Option<u64>, need: bool) -> Decision {
    decide(error, free_mib, others_mib, true, need)
}

/// The largest number among `nvidia-smi`'s lines (one per GPU): the GPU that has the most free. None when any line is
/// not a number (`[N/A]`): a GPU whose memory cannot be read is never taken for a full one.
pub fn largest(out: &str) -> Option<u64> {
    let mut all = Vec::new();
    for line in out.lines().filter(|l| !l.trim().is_empty()) {
        all.push(line.trim().parse::<u64>().ok()?);
    }
    all.into_iter().max()
}

/// The MiB that processes other than `me` hold on the GPUs, from `--query-compute-apps=pid,used_memory` lines.
pub fn held_by_others(out: &str, me: u32) -> Option<u64> {
    let mut sum = 0;
    for line in out.lines().filter(|l| !l.trim().is_empty()) {
        let (pid, used) = line.split_once(',')?;
        let (pid, used): (u32, u64) = (pid.trim().parse().ok()?, used.trim().parse().ok()?);
        if pid != me {
            sum += used;
        }
    }
    Some(sum)
}

fn smi(query: &str) -> Option<String> {
    let out = Command::new("nvidia-smi").args([query, "--format=csv,noheader,nounits"]).output().ok()?;
    out.status.success().then(|| String::from_utf8_lossy(&out.stdout).into_owned())
}

/// Whether an NVIDIA GPU is here: its device node, or an `nvidia-smi` that runs (even one that fails).
pub fn gpu_present() -> bool {
    std::path::Path::new("/dev/nvidia0").exists() || Command::new("nvidia-smi").arg("-L").output().is_ok()
}

/// A recording that would not start (`error`): [`decide`] on this machine, now.
pub fn could_not_start(test: &str, error: &str) {
    let (free, others, need) = read_gpu();
    act(test, decide(error, free, others, gpu_present(), need));
}

/// An encoder of a started recording that failed (`error`): [`decide_running`] on this machine, now.
pub fn failed_running(test: &str, error: &str) {
    let (free, others, need) = read_gpu();
    act(test, decide_running(error, free, others, need));
}

fn read_gpu() -> (Option<u64>, Option<u64>, bool) {
    let free = smi("--query-gpu=memory.free").and_then(|o| largest(&o));
    let others = smi("--query-compute-apps=pid,used_memory").and_then(|o| held_by_others(&o, std::process::id()));
    (free, others, need_gpu(std::env::var_os("KALANGO_CAST_NEED_GPU").as_deref()))
}

/// A skip is said on the real stderr (eprintln! is captured by the test harness and shown only for a failure), a
/// failure panics.
fn act(test: &str, decision: Decision) {
    match decision {
        Decision::Skip(why) => {
            let _ = writeln!(std::io::stderr(), "\nSKIPPED {test}: {why}\n");
        }
        Decision::Fail(why) => panic!("{test}: {why}"),
    }
}

#[test]
fn the_gpu_decision_skips_only_without_a_gpu_or_with_it_full_by_others() {
    use Decision::*;
    let refused = "nvenc: nvEncOpenEncodeSessionEx: NVENCSTATUS 2";
    let skip = |d: Decision| matches!(d, Skip(_));
    // full by another process: skipped, at the edge too
    assert!(skip(decide(refused, Some(291), Some(22_690), true, false)));
    assert!(skip(decide("nvEncInitializeEncoder: NVENCSTATUS 10", Some(1023), Some(1024), true, false)));
    // 1024 MiB free is not full; other processes holding less than that is not "full by others" (ours, maybe)
    assert!(!skip(decide(refused, Some(1024), Some(22_690), true, false)));
    assert!(!skip(decide(refused, Some(291), Some(1023), true, false)));
    assert!(!skip(decide(refused, Some(20_000), Some(0), true, false)));
    // the memory unreadable: a failure, never a skip (the NVENC status proves the GPU, whatever else says)
    assert!(!skip(decide(refused, None, Some(22_690), true, false)));
    assert!(!skip(decide(refused, Some(291), None, true, false)));
    assert!(!skip(decide(refused, None, None, false, false)));
    // another status, or another error, with a GPU here: a failure even with the GPU full
    assert!(!skip(decide("nvEncEncodePicture: NVENCSTATUS 8", Some(291), Some(22_690), true, false)));
    assert!(!skip(decide("NVENCSTATUS 21", Some(291), Some(22_690), true, false)));
    assert!(!skip(decide("eglMakeCurrent failed", Some(20_000), Some(0), true, false)));
    // no NVIDIA GPU at all: skipped
    assert!(skip(decide("nvenc: libnvidia-encode.so.1 not found; vaapi: no device", None, None, false, false)));
    // KALANGO_CAST_NEED_GPU: every skip a failure
    assert!(!skip(decide(refused, Some(291), Some(22_690), true, true)));
    assert!(!skip(decide("nvenc: libnvidia-encode.so.1 not found", None, None, false, true)));
    assert!(need_gpu(Some(OsStr::new("1"))));
    assert!(!need_gpu(Some(OsStr::new("0"))) && !need_gpu(Some(OsStr::new(""))) && !need_gpu(None));
}

#[test]
fn after_the_start_only_a_gpu_full_by_others_is_skipped() {
    let skip = |d: Decision| matches!(d, Decision::Skip(_));
    // an encoder that ran and failed: never "no NVIDIA GPU", whatever the machine (VA-API, OpenH264)
    assert!(!skip(decide_running("vaapi: vaEndPicture failed", None, None, false)));
    assert!(!skip(decide_running("openh264: encode failed", None, None, false)));
    // the same error at the start on a machine with no NVIDIA GPU is the CI's skip
    assert!(skip(decide("vaapi: vaEndPicture failed", None, None, false, false)));
    // NVENC refusing a session with the GPU full by others: skipped, also after the start
    assert!(skip(decide_running("nvEncOpenEncodeSessionEx: NVENCSTATUS 2", Some(278), Some(23_287), false)));
    assert!(!skip(decide_running("nvEncOpenEncodeSessionEx: NVENCSTATUS 2", Some(278), Some(23_287), true)));
    assert!(!skip(decide_running("nvEncOpenEncodeSessionEx: NVENCSTATUS 2", Some(20_000), Some(0), false)));
}

#[test]
fn what_nvidia_smi_says_is_read_for_every_gpu_and_without_this_process() {
    // two GPUs: the one with the most free counts
    assert_eq!(largest("100\n20000\n"), Some(20_000));
    assert_eq!(largest("  291\n"), Some(291));
    assert_eq!(largest("[N/A]\n"), None);
    // one GPU unreadable: the memory is unreadable, never the other GPU's number alone
    assert_eq!(largest("[N/A]\n270\n"), None);
    assert_eq!(largest("270\n[N/A]\n"), None);
    // this process's own memory is not another's
    assert_eq!(held_by_others("6519, 22690\n144385, 207\n42, 5000\n", 42), Some(22_897));
    assert_eq!(held_by_others("", 42), Some(0));
    assert_eq!(held_by_others("6519, [N/A]\n", 42), None);
}
