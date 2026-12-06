//! The one gate between what the microphone heard and what others read of it: the live's captions track
//! (`live.caption`) and the captions burned into the picture (`scene.picture` with the words' times). A caption comes
//! seconds after its words (a piece of speech, then the model): when it comes says nothing of when it was said, so each
//! one says when ([`Spoken`]) and goes out only if **every** sound of it was heard
//!
//! - by a recording that captures the microphone,
//! - inside the stretch it is recording now (not before it started, not in a pause, not before a pause: what was on the
//!   air then is over),
//! - and since the live began, while one is on (what was said getting ready is in the file, never on the live).
//!
//! What already shows goes too: at a pause and when a live begins ([`SpeechGate::hush`]) the captions on the picture turn
//! clear and the live's captions track forgets what it had not sent yet.
//!
//! **A mute of the recording's microphone, or a panic button, belongs here**: refuse in [`SpeechGate::since`] while it is
//! on (and take the moment it ended as a start, like a resume), and hush when it goes on. Nothing else needs to know.
//! (The app's own ear is closed at one place too: `captions::set_muted`.)

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use cast_core::clock::{Pauses, Spoken};
use cast_core::tr;

use crate::scene::PictureSlot;
use crate::stats::lock;

pub struct SpeechGate {
    pauses: Arc<Pauses>,
    /// The recording captures the microphone.
    mic: bool,
    /// When the live on now began (CLOCK_MONOTONIC ns; 0: none is on).
    live_since: AtomicU64,
    aired: Mutex<Aired>,
}

#[derive(Default)]
struct Aired {
    /// How many times it was hushed: what was let through before is not any more.
    hushes: u64,
    /// The pictures on the air that show words.
    pictures: Vec<PictureSlot>,
}

/// Words let through at a moment, to be put on the air with [`SpeechGate::air`] (which asks again).
#[derive(Clone, Copy, Debug)]
pub struct Ticket {
    spoken: Spoken,
    hushes: u64,
}

impl SpeechGate {
    pub fn new(pauses: Arc<Pauses>, mic: bool) -> SpeechGate {
        SpeechGate { pauses, mic, live_since: AtomicU64::new(0), aired: Mutex::default() }
    }

    /// Since when what is said may go out, for a recording that started at `origin` (CLOCK_MONOTONIC ns); why nothing
    /// may, now.
    pub fn since(&self, origin: u64) -> Result<u64, String> {
        if !self.mic {
            return Err(tr("This recording does not capture the microphone: what is said does not go out").into());
        }
        let running = self.pauses.running_since(origin).ok_or_else(|| tr("The recording is paused: what is said does not go out").to_string())?;
        Ok(running.max(self.live_since.load(Ordering::Acquire)))
    }

    /// Whether words said then may go out `now`.
    fn check(&self, spoken: Spoken, origin: u64, now: u64) -> Result<(), String> {
        let since = self.since(origin)?;
        if spoken.from_ns < since || spoken.to_ns < spoken.from_ns || spoken.to_ns > now {
            return Err(outside());
        }
        Ok(())
    }

    /// Lets words said then through, or says why not.
    pub fn ticket(&self, spoken: Spoken, origin: u64, now: u64) -> Result<Ticket, String> {
        // (the count first: a hush from here on takes the ticket away)
        let hushes = lock(&self.aired).hushes;
        self.check(spoken, origin, now)?;
        Ok(Ticket { spoken, hushes })
    }

    /// Puts words let through on the air with `f` (which hands over the pictures that show them), unless something
    /// hushed them meanwhile. Nothing hushes while `f` runs: `f` only moves what is ready (no file, no wait).
    pub fn air<T>(&self, t: Ticket, origin: u64, now: u64, f: impl FnOnce(&mut Vec<PictureSlot>) -> T) -> Result<T, String> {
        let mut aired = lock(&self.aired);
        if aired.hushes != t.hushes {
            return Err(outside());
        }
        self.check(t.spoken, origin, now)?;
        Ok(f(&mut aired.pictures))
    }

    /// Puts a picture that shows no words on the air with `f`: kept to be cleared at a hush too (its file may have got
    /// words since it was said to have none).
    pub fn put<T>(&self, f: impl FnOnce(&mut Vec<PictureSlot>) -> T) -> T {
        f(&mut lock(&self.aired).pictures)
    }

    /// A live begins now (CLOCK_MONOTONIC ns), or the one on ended (None).
    pub fn set_live_since(&self, now: Option<u64>) {
        self.live_since.store(now.unwrap_or(0), Ordering::Release);
    }

    /// Takes the words on the air off it, and those on their way: the pictures that show them turn clear, and `f` hushes
    /// the live's captions track. In memory only (a pause never waits on a disk or a driver).
    pub fn hush(&self, f: impl FnOnce()) {
        let mut aired = lock(&self.aired);
        aired.hushes += 1;
        for p in aired.pictures.drain(..) {
            p.clear();
        }
        f();
    }
}

fn outside() -> String {
    tr("Said before this stretch of the recording or before the live: it does not go out").into()
}

#[cfg(test)]
mod tests {
    use super::*;

    const S: u64 = 1_000_000_000;

    /// A recording started at second 1, with the microphone.
    fn gate() -> (SpeechGate, Arc<Pauses>) {
        let pauses = Arc::new(Pauses::default());
        (SpeechGate::new(pauses.clone(), true), pauses)
    }

    fn goes_out(g: &SpeechGate, from: f64, to: f64, now: f64) -> bool {
        let ns = |s: f64| (s * S as f64) as u64;
        g.ticket(Spoken { from_ns: ns(from), to_ns: ns(to) }, S, ns(now)).and_then(|t| g.air(t, S, ns(now), |_| ())).is_ok()
    }

    #[test]
    fn what_is_said_in_a_pause_never_goes_out_when_it_resumes() {
        let (g, p) = gate();
        assert!(goes_out(&g, 2.0, 6.0, 7.0), "recording");
        assert!(!goes_out(&g, 0.5, 4.0, 7.0), "from before it started");
        p.pause(10 * S);
        assert!(!goes_out(&g, 7.0, 9.5, 11.0), "paused: nothing goes out, whenever it was said");
        assert!(!goes_out(&g, 11.0, 14.0, 15.0), "said in the pause");
        p.resume(20 * S);
        assert!(!goes_out(&g, 12.0, 16.0, 21.0), "said in the pause, written after it");
        assert!(!goes_out(&g, 18.0, 21.0, 22.0), "said across the resume");
        assert!(goes_out(&g, 20.0, 24.0, 25.0), "said since it resumed");
    }

    #[test]
    fn a_late_transcription_after_a_pause_does_not_go_out() {
        let (g, p) = gate();
        // said while recording (6 to 9.9 s), but written only after a pause (10 to 12 s)
        p.pause(10 * S);
        p.resume(12 * S);
        assert!(!goes_out(&g, 6.0, 9.9, 13.0));
        // let through, then hushed by a pause before it went out
        let t = g.ticket(Spoken { from_ns: 12 * S, to_ns: 13 * S }, S, 14 * S).unwrap();
        g.hush(|| ());
        assert!(g.air(t, S, 14 * S, |_| ()).is_err());
    }

    #[test]
    fn what_is_said_before_going_live_does_not_go_out() {
        let (g, _) = gate();
        assert!(goes_out(&g, 5.0, 9.0, 10.0), "recording, no live: on the recording's picture");
        g.set_live_since(Some(30 * S));
        assert!(!goes_out(&g, 25.0, 29.0, 31.0), "said just before");
        assert!(!goes_out(&g, 28.0, 32.0, 33.0), "said across its start");
        assert!(goes_out(&g, 30.5, 34.0, 35.0), "said since");
        g.set_live_since(None);
        assert!(goes_out(&g, 25.0, 29.0, 36.0), "no live: the recording's stretch again");
    }

    #[test]
    fn a_recording_without_the_microphone_lets_no_word_out_and_times_must_be_real() {
        let g = SpeechGate::new(Arc::new(Pauses::default()), false);
        assert!(!goes_out(&g, 2.0, 6.0, 7.0));
        let (g, _) = gate();
        assert!(!goes_out(&g, 6.0, 2.0, 7.0), "backwards");
        assert!(!goes_out(&g, 6.0, 9.0, 7.0), "not said yet");
    }
}
