//! What the GPU tests share: when one cannot run here, it says so where the person running the tests sees it (the real
//! stderr, which `cargo test` does not capture), and it never passes in silence.
//!
//! An NVIDIA GPU whose memory another program holds (a model server taking 22.7 of the 24 GB, 2026-12-17) opens no
//! NVENC session: the driver answers `NVENCSTATUS 2` (unsupported device) to our GL session and `10` (out of memory) to
//! ffmpeg's, with no session of anyone's open (`nvidia-smi --query-gpu=encoder.stats.sessionCount`: 0). That is no
//! fault of ours and the test is skipped. The same status with the GPU's memory free is ours (a session left open, a
//! leak): the test fails. `KALANGO_CAST_NEED_GPU=1` turns every skip into a failure (a machine that must run them).
#![allow(dead_code)]

use std::io::Write as _;
use std::process::Command;

/// Below this much free memory on the GPU, a session that would not open is the GPU being full, not us.
const FULL_MIB: u64 = 1024;

/// The test cannot run here (`why`): said on the real stderr, and a failure when `KALANGO_CAST_NEED_GPU` is set.
pub fn skip(test: &str, why: &str) {
    if std::env::var_os("KALANGO_CAST_NEED_GPU").is_some_and(|v| !v.is_empty() && v != "0") {
        panic!("{test}: KALANGO_CAST_NEED_GPU is set and the GPU test cannot run: {why}");
    }
    // (straight to the descriptor: eprintln! is captured by the test harness and shown only for a failure)
    let _ = writeln!(std::io::stderr(), "\nSKIPPED {test}: {why}\n");
}

/// The GPU's free memory in MiB, from nvidia-smi (None without it or without an NVIDIA GPU).
pub fn free_mib() -> Option<u64> {
    let out = Command::new("nvidia-smi").args(["--query-gpu=memory.free", "--format=csv,noheader,nounits"]).output().ok()?;
    if !out.status.success() {
        return None;
    }
    String::from_utf8_lossy(&out.stdout).lines().filter_map(|l| l.trim().parse().ok()).max()
}

/// Whether `error` is NVENC refusing a new session (`NVENCSTATUS 2` or `10`).
fn session_status(error: &str) -> bool {
    // (the status as a whole number: "NVENCSTATUS 2" and "NVENCSTATUS 10", never "NVENCSTATUS 21")
    error.match_indices("NVENCSTATUS ").any(|(at, m)| {
        let n: String = error[at + m.len()..].chars().take_while(char::is_ascii_digit).collect();
        n == "2" || n == "10"
    })
}

/// Why `error` is another program's doing and the test is to be skipped: NVENC refused a session while the GPU's
/// memory (`free`, MiB) is nearly all taken. None: it is ours (or no NVENC refusal at all), and the test goes on to fail.
pub fn gpu_taken(error: &str, free: Option<u64>) -> Option<String> {
    let free = free?;
    (session_status(error) && free < FULL_MIB)
        .then(|| format!("NVENC opens no session: the GPU has {free} MiB free (another program holds its memory: see nvidia-smi) — {error}"))
}

/// A GPU test whose recording would not start (`error`): skipped without a GPU or an encoder, or with the GPU full;
/// a failure when NVENC refused a session with the GPU's memory free (ours).
pub fn could_not_start(test: &str, error: &str) {
    match gpu_taken(error, free_mib()) {
        Some(why) => skip(test, &why),
        None if session_status(error) && free_mib().is_some() => {
            panic!("{test}: NVENC refused a session with the GPU's memory free (a session of ours left open?): {error}")
        }
        None => skip(test, &format!("no GPU or no encoder here ({error})")),
    }
}

#[test]
fn a_refused_session_is_skipped_only_while_the_gpu_is_full() {
    let refused = "nvenc: nvEncOpenEncodeSessionEx: NVENCSTATUS 2";
    assert!(gpu_taken(refused, Some(291)).is_some_and(|w| w.contains("291 MiB")));
    assert!(gpu_taken("nvEncInitializeEncoder: NVENCSTATUS 10", Some(100)).is_some());
    // the GPU's memory free: a refused session is ours (a session left open), never skipped
    assert!(gpu_taken(refused, Some(20_000)).is_none());
    // no nvidia-smi: nothing says the GPU is full
    assert!(gpu_taken(refused, None).is_none());
    // other statuses are not a refused session
    assert!(gpu_taken("NVENCSTATUS 21", Some(10)).is_none());
    assert!(gpu_taken("NVENCSTATUS 8", Some(10)).is_none());
}
