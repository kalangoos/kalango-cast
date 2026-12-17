//! What a recording is doing, readable from any thread (atomics written by the capture, encode and mux threads),
//! and the process/GPU usage around it.

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Mutex;

use cast_core::monotonic_ns;
use serde::Serialize;

/// Counters of a running recording.
#[derive(Default)]
pub struct Counters {
    pub started_ns: AtomicU64,
    /// Milliseconds of video the replay buffer holds.
    pub replay_ms: AtomicU64,
    /// Why an ISO sound file stopped being written (the recording goes on).
    pub iso_error: std::sync::Mutex<Option<String>>,
    /// The new recording could not take the old one's place (the recording goes on).
    pub replace_warning: std::sync::Mutex<Option<String>>,
    pub frames: AtomicU64,
    /// Frames the compositor sent empty/corrupted, or that failed to encode.
    pub dropped: AtomicU64,
    pub encode_errors: AtomicU64,
    pub video_bytes: AtomicU64,
    pub audio_packets: AtomicU64,
    pub audio_bytes: AtomicU64,
    /// Silence inserted / samples skipped to keep the sound on the clock (gaps, drift).
    pub audio_corrections: AtomicU64,
    /// Sum and max of the encode call (GPU import/blit + encode + bitstream), ns.
    pub encode_ns_sum: AtomicU64,
    pub encode_ns_max: AtomicU64,
    /// Sum and max from the frame's arrival to its packet being written to the file, ns.
    pub disk_ns_sum: AtomicU64,
    pub disk_ns_max: AtomicU64,
    pub disk_samples: AtomicU64,
    /// Media time of the last frame, ns.
    pub last_pts_ns: AtomicU64,
    pub dmabuf: AtomicBool,
    pub fragments: AtomicU64,
    /// The file can no longer be written (full disk, I/O error): capture and encoding stop, the error is in `Status`.
    pub failed: AtomicBool,
    /// Audio packets dropped because the writer's queue was full.
    pub audio_dropped: AtomicU64,
    /// When the microphone last gave anything, and when that last was not pure silence (CLOCK_MONOTONIC ns; 0: never).
    pub mic_any_ns: AtomicU64,
    pub mic_sound_ns: AtomicU64,
    /// Frames in the last full second, and the second it was counted in.
    pub fps_window: Mutex<(u64, u64, f64)>,
    /// When the last frame came (CLOCK_MONOTONIC ns; 0: none yet).
    pub last_frame_ns: AtomicU64,
    /// The one source recorded (not a scene): when its capture last gave anything, a picture or an empty buffer (a
    /// cursor that moved), and how many pictures it gave (CLOCK_MONOTONIC ns; 0: nothing yet). Never written by a
    /// cover or a black picture of ours: what the source itself does ([`StalledSource`]).
    pub source_seen_ns: AtomicU64,
    pub source_pictures: AtomicU64,
}

impl Counters {
    pub fn add_max(sum: &AtomicU64, max: &AtomicU64, v: u64) {
        sum.fetch_add(v, Ordering::Relaxed);
        max.fetch_max(v, Ordering::Relaxed);
    }

    /// Counts a frame for the per-second frame rate (called on the capture thread).
    pub fn tick_frame(&self, now_ns: u64) {
        self.frames.fetch_add(1, Ordering::Relaxed);
        self.last_frame_ns.store(now_ns, Ordering::Relaxed);
        {
            let mut w = lock(&self.fps_window);
            let (count, since, fps) = *w;
            if since == 0 {
                *w = (1, now_ns, fps);
            } else if now_ns - since >= 1_000_000_000 {
                *w = (1, now_ns, count as f64 * 1e9 / (now_ns - since) as f64);
            } else {
                *w = (count + 1, since, fps);
            }
        }
    }

    /// Frames per second as of `now_ns` (CLOCK_MONOTONIC), for the status: the last full second's, or, when the second
    /// that is open now has already lasted longer (few frames or none came: a still screen, a pause, a capture that
    /// stopped giving), what came in it over its length, and never more than one frame over the time since the last
    /// one (no frame for 4 s is at most 0.25 a second, whatever came before it). The window only closes on a frame, so
    /// without this a recording whose frames stopped kept saying its last rate, and one with a single frame said 0.0 for
    /// ever.
    pub fn fps_now(&self, now_ns: u64) -> f64 {
        let (count, since, fps) = *lock(&self.fps_window);
        match now_ns.checked_sub(since) {
            Some(open) if since != 0 && open >= 1_000_000_000 => {
                let average = count as f64 * 1e9 / open as f64;
                let still = now_ns.saturating_sub(self.last_frame_ns.load(Ordering::Relaxed)).max(1);
                average.min(1e9 / still as f64)
            }
            _ => fps,
        }
    }
}

/// Counters of one of a recording's files of another format (9:16, 1:1): written by its encoder (on the compositor's
/// thread) and by the writer's thread.
#[derive(Default)]
pub struct OutputCounters {
    pub frames: AtomicU64,
    /// Frames that failed to encode or that the writer had no room for.
    pub dropped: AtomicU64,
    pub video_bytes: AtomicU64,
    pub encode_ns_sum: AtomicU64,
    /// Its encoder's name and its size, once the encoder opened.
    pub opened: Mutex<Option<(String, u32, u32)>>,
    /// Why it is not, or no longer, recorded (its encoder could not open, its file could not be written): the main
    /// recording goes on.
    pub error: Mutex<Option<String>>,
    /// Something to say that does not stop it (it is encoded by another encoder than the main one's).
    pub warning: Mutex<Option<String>>,
}

/// One of a recording's files, as `record.status` tells it: the main one first, then each other format's.
#[derive(Clone, Debug, Serialize)]
pub struct OutputStatus {
    pub format: cast_core::Format,
    pub path: String,
    pub width: u32,
    pub height: u32,
    pub encoder: String,
    /// It is being written now.
    pub recording: bool,
    pub frames: u64,
    pub dropped: u64,
    /// Its picture and its sound, over the recording's length.
    pub bitrate_kbps: f64,
    pub encode_ms_avg: f64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub warning: Option<String>,
    /// A source recorded alone (video ISO): its name ("tela DP-1"); its file has no sound.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub source: Option<String>,
}

/// A lock that a panicking thread left poisoned still gives its data: a capture thread's panic must not hide the
/// recording's state (its error, its counters) from the status and the stop.
pub fn lock<T>(m: &std::sync::Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

/// What `record.status` answers.
#[derive(Clone, Debug, Default, Serialize)]
pub struct Status {
    pub recording: bool,
    pub path: String,
    pub encoder: String,
    pub codec: String,
    pub device: String,
    pub zero_copy: bool,
    pub dmabuf: bool,
    pub width: u32,
    pub height: u32,
    pub duration_s: f64,
    pub frames: u64,
    /// Frames per second over the last second.
    pub fps: f64,
    pub dropped: u64,
    pub audio_dropped: u64,
    pub bitrate_kbps: f64,
    pub audio_tracks: u32,
    /// Whether this recording captures the computer's sound and the microphone (asked for, and the capture started).
    pub captures_desktop: bool,
    pub captures_mic: bool,
    /// Whether the computer's sound and the microphone are muted now (`audio.mute`: silence goes in their place, in the
    /// file and on the live, so the tracks keep their length).
    pub muted_desktop: bool,
    pub muted_mic: bool,
    /// Since when this recording's microphone is muted (0: it is not), and when its last mute ended (0: never muted),
    /// CLOCK_MONOTONIC ns: what is said meanwhile is nobody's to hear ([`crate::speech`]), the captions' neither.
    pub mic_muted_since_ns: u64,
    pub mic_back_ns: u64,
    /// Since when (CLOCK_MONOTONIC ns) what is said may go out in captions on the picture and on the live; 0: nothing
    /// may now (paused, muted, the microphone not captured).
    pub speech_since_ns: u64,
    /// What comes from this recording's microphone now (`captures_mic` says only that it was asked for).
    pub mic_signal: MicSignal,
    pub audio_packets: u64,
    pub audio_corrections: u64,
    pub encode_ms_avg: f64,
    pub encode_ms_max: f64,
    /// From the frame's arrival to its packet in the file.
    pub latency_ms_avg: f64,
    pub latency_ms_max: f64,
    pub fragments: u64,
    /// This process's CPU use since the recording started, % of one core.
    pub cpu_percent: f64,
    pub rss_mb: f64,
    /// The whole GPU's use (NVML), when available.
    pub gpu_percent: Option<u32>,
    pub gpu_encoder_percent: Option<u32>,
    pub error: Option<String>,
    /// The sound was asked for but could not start: the recording goes on without it (and says so).
    pub audio_error: Option<String>,
    /// The recording's media clock origin (CLOCK_MONOTONIC ns): media time 0 in the file.
    pub origin_ns: u64,
    /// The moments marked so far (also kept next to the file, `<file>.marcadores.json`).
    pub markers: Vec<cast_core::markers::Marker>,
    /// Paused: nothing is being added to the file until it resumes.
    pub paused: bool,
    /// Since when (CLOCK_MONOTONIC ns) it has recorded without a pause: its start or its last resume (0 while paused).
    /// Who hears the microphone apart (the captions) keeps only what was said after it.
    pub running_since_ns: u64,
    /// The stretch without a pause it is in, or (paused) the one the pause ended: since (its start or a resume) …
    pub stretch_since_ns: u64,
    /// … and since when it is paused (None while it records). The media time at that moment is `duration_s`.
    pub paused_since_ns: Option<u64>,
    /// The replay buffer's window (0: none) and the seconds it holds now.
    pub replay_s: u32,
    pub replay_held_s: f64,
    /// The ISO sound files (one per sound) and why one stopped, if it did.
    pub iso_files: Vec<String>,
    pub iso_error: Option<String>,
    /// Something to say that does not stop the recording (the new one could not take the old one's place).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub warning: Option<String>,
    /// A scene recording's sources whose capture ended (a window closed, a camera unplugged) and that were not captured
    /// again: the recording goes on without them (their layers are not drawn). Empty otherwise.
    pub lost_sources: Vec<crate::scene::LostSource>,
    /// The sources on the air (the one recorded, or a scene's) that send nothing now: the recording keeps their last
    /// picture. Empty otherwise.
    pub stalled_sources: Vec<StalledSource>,
    /// A scene recording's sources whose background a layer on the air blurs, and how their person masks go (how many,
    /// how long one takes, how many a second). Empty otherwise.
    pub background_blur: Vec<crate::scene::BlurStatus>,
    /// Each file the recording writes: the main one, then each other format's (9:16, 1:1) with its own numbers.
    pub outputs: Vec<OutputStatus>,
    /// With ISO on, each source of a scene recording recorded alone in a file of its own (its picture), with its numbers;
    /// and why none is, when the scenes have too many.
    pub iso_video: Vec<OutputStatus>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub iso_video_error: Option<String>,
}

/// What comes from a recording's microphone.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MicSignal {
    /// Sound.
    #[default]
    Sound,
    /// Nothing at all: no microphone, one unplugged, or one that stopped answering.
    Nothing,
    /// Only pure silence: muted in the system (or on the microphone itself).
    Silence,
}

impl MicSignal {
    /// Nothing for this long is said; every sound device gives some samples many times a second.
    pub const NOTHING_NS: u64 = 3_000_000_000;
    /// Pure silence for this long is said (a real microphone always has some noise; a voice filter's pauses are shorter).
    pub const SILENCE_NS: u64 = 20_000_000_000;

    /// At `now`, for a microphone captured since `since` that last gave anything at `any` and other than pure silence at
    /// `sound` (0: never).
    pub fn at(now: u64, since: u64, any: u64, sound: u64) -> MicSignal {
        if now.saturating_sub(any.max(since)) >= Self::NOTHING_NS {
            MicSignal::Nothing
        } else if now.saturating_sub(sound.max(since)) >= Self::SILENCE_NS {
            MicSignal::Silence
        } else {
            MicSignal::Sound
        }
    }
}

/// A source of the picture that sends nothing while the recording goes on (F1, F11: a screen turned off or locked, a
/// window minimised, a capture the system stopped feeding; a 30 min recording kept 4 s of picture and nothing said it).
/// The file keeps its last picture (or a black one when none came), and this is said at once, until pictures come again.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct StalledSource {
    pub source: cast_core::Source,
    /// Seconds without anything from it (since its capture started, when nothing came at all).
    pub still_s: u64,
    /// It gave no picture at all since its capture started.
    #[serde(skip_serializing_if = "is_false")]
    pub never: bool,
}

fn is_false(b: &bool) -> bool {
    !*b
}

impl StalledSource {
    /// No picture at all this long after its capture started is said (a capture's first picture comes within a fraction
    /// of a second).
    pub const NEVER_NS: u64 = 3_000_000_000;
    /// Nothing this long from a source that gave pictures is said. A screen that does not change sends nothing either (a
    /// moved cursor does), so what is said leaves it open: only the person knows whether something should be moving.
    pub const STILL_NS: u64 = 10_000_000_000;

    /// At `now`, for `source`, captured since `since`, which last gave anything at `seen` (0: never) and gave
    /// `pictures` pictures: None while it gives.
    pub fn at(source: &cast_core::Source, now: u64, since: u64, seen: u64, pictures: u64) -> Option<StalledSource> {
        let never = pictures == 0;
        let still = now.saturating_sub(seen.max(since));
        (still >= if never { Self::NEVER_NS } else { Self::STILL_NS }).then(|| StalledSource {
            source: source.clone(),
            still_s: still / 1_000_000_000,
            never,
        })
    }
}

/// This process's CPU time (user + system), ns.
pub fn cpu_time_ns() -> u64 {
    let Ok(stat) = std::fs::read_to_string("/proc/self/stat") else { return 0 };
    // fields after the command name (which may hold spaces): utime is the 14th, stime the 15th
    let Some(rest) = stat.rsplit_once(')').map(|(_, r)| r) else { return 0 };
    let f: Vec<&str> = rest.split_whitespace().collect();
    let ticks: u64 = f.get(11).and_then(|v| v.parse::<u64>().ok()).unwrap_or(0) + f.get(12).and_then(|v| v.parse::<u64>().ok()).unwrap_or(0);
    // SAFETY: sysconf has no preconditions.
    let hz = unsafe { libc::sysconf(libc::_SC_CLK_TCK) }.max(1) as u64;
    ticks * 1_000_000_000 / hz
}

/// This process's resident memory, MB.
pub fn rss_mb() -> f64 {
    let Ok(statm) = std::fs::read_to_string("/proc/self/statm") else { return 0.0 };
    let pages: u64 = statm.split_whitespace().nth(1).and_then(|v| v.parse().ok()).unwrap_or(0);
    // SAFETY: sysconf has no preconditions.
    let page = unsafe { libc::sysconf(libc::_SC_PAGESIZE) }.max(1) as u64;
    (pages * page) as f64 / (1024.0 * 1024.0)
}

pub use cast_encode::nvml::Nvml;

pub fn now_s(since_ns: u64) -> f64 {
    monotonic_ns().saturating_sub(since_ns) as f64 / 1e9
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A source with no picture at all is said after 3 s; one whose pictures stopped, after 10 s (a still screen sends
    /// nothing either: shorter would be said of every pause in a talk); anything from it, even an empty buffer, counts.
    #[test]
    fn a_source_that_sends_nothing_is_said() {
        let src = cast_core::Source::Monitor { connector: "DP-1".into() };
        let s = 1_000_000_000_000u64;
        assert_eq!(StalledSource::at(&src, s + 2_900_000_000, s, 0, 0), None, "its first picture may still come");
        let never = StalledSource::at(&src, s + 3_500_000_000, s, 0, 0).unwrap();
        assert!(never.never && never.still_s == 3, "{never:?}");
        assert_eq!(StalledSource::at(&src, s + 9_000_000_000, s, s + 500_000_000, 40), None);
        let still = StalledSource::at(&src, s + 30_500_000_000, s, s + 4_000_000_000, 120).unwrap();
        assert!(!still.never && still.still_s == 26, "{still:?}");
        // a cursor moved over a still screen a moment ago (an empty buffer): it is there
        assert_eq!(StalledSource::at(&src, s + 30_500_000_000, s, s + 29_000_000_000, 120), None);
        // said as the status says it
        let json = serde_json::to_value(&never).unwrap();
        assert_eq!(json["never"], true);
        assert!(serde_json::to_value(&still).unwrap().get("never").is_none());
    }

    #[test]
    fn a_poisoned_lock_still_gives_the_error() {
        let error = std::sync::Arc::new(std::sync::Mutex::new(Some("disk full".to_string())));
        let e2 = error.clone();
        let _ = std::thread::spawn(move || {
            let _held = e2.lock().unwrap();
            panic!("a capture thread panicked holding the lock");
        })
        .join();
        assert!(error.is_poisoned());
        assert_eq!(lock(&error).as_deref(), Some("disk full"), "the status still says why");
    }

    /// A microphone that gives nothing (none there, unplugged) is said in 3 s, also when it never gave anything; one that
    /// gives only pure silence (muted in the system) in 20 s; a pause between words is neither.
    #[test]
    fn a_microphone_that_gives_nothing_is_said() {
        const S: u64 = 1_000_000_000;
        let at = |now, any, sound| MicSignal::at(now * S, 100 * S, any * S, sound * S);
        assert_eq!(at(102, 0, 0), MicSignal::Sound, "just started: nothing is expected yet");
        assert_eq!(at(103, 0, 0), MicSignal::Nothing, "never gave anything");
        assert_eq!(at(110, 109, 108), MicSignal::Sound);
        assert_eq!(at(160, 157, 157), MicSignal::Nothing, "unplugged");
        assert_eq!(at(120, 119, 0), MicSignal::Silence, "muted since the start");
        assert_eq!(at(119, 119, 0), MicSignal::Sound);
        assert_eq!(at(150, 150, 135), MicSignal::Sound, "a pause between words");
        assert_eq!(at(150, 150, 130), MicSignal::Silence);
        assert_eq!(serde_json::to_value(MicSignal::Nothing).unwrap(), "nothing");
    }

    #[test]
    fn process_usage_is_readable() {
        // the kernel counts CPU in clock ticks (10 ms): spin until at least one has been charged
        let start = std::time::Instant::now();
        let mut x = 0u64;
        while cpu_time_ns() == 0 && start.elapsed() < std::time::Duration::from_secs(5) {
            for i in 0..1_000_000u64 {
                x = std::hint::black_box(x.wrapping_mul(31).wrapping_add(i));
            }
        }
        assert!(x != 1);
        assert!(cpu_time_ns() > 0);
        assert!(rss_mb() > 0.5);
    }

    #[test]
    fn frame_rate_is_counted_per_second() {
        let c = Counters::default();
        for i in 0..=60u64 {
            c.tick_frame(1_000_000_000 + i * 16_666_667);
        }
        // the 61st frame closed the first second: 60 frames in 1.0 s
        let fps = c.fps_window.lock().unwrap().2;
        assert!((fps - 60.0).abs() < 0.1, "{fps}");
        // within the second that is open now, the last full one's
        assert!((c.fps_now(2_000_000_000 + 500_000_000) - 60.0).abs() < 0.1);
    }

    /// The rate is said as of when it is asked: frames that stopped coming (a still screen, a pause) are no frozen 60,
    /// and a recording that had only one frame in 6 s is not 0.0 for ever (the window used to close only on a frame).
    #[test]
    fn frame_rate_is_said_as_of_now() {
        let c = Counters::default();
        assert_eq!(c.fps_now(5_000_000_000), 0.0, "no frame yet");
        // one frame, then nothing for 6 s: 1 frame in 6 s
        c.tick_frame(1_000_000_000);
        let fps = c.fps_now(7_000_000_000);
        assert!((fps - 1.0 / 6.0).abs() < 0.01, "{fps}");
        // 30 frames a second for 3 s, then they stop: 30, then less as the still time grows
        let c = Counters::default();
        for i in 0..=90u64 {
            c.tick_frame(1_000_000_000 + i * 33_333_333);
        }
        let last = 1_000_000_000 + 90 * 33_333_333;
        assert!((c.fps_now(last + 10_000_000) - 30.0).abs() < 0.2, "{}", c.fps_now(last + 10_000_000));
        let later = c.fps_now(last + 4_000_000_000);
        assert!(later < 1.0, "frames stopped 4 s ago: {later}");
    }
}
