//! What may go out of what is said: the one gate between the microphone's words and everyone else.
//!
//! A caption comes seconds after its words (a piece of speech, then the model), so *when it comes* says nothing. Words
//! carry when they were said ([`Spoken`]) with them, and every place that shows or stores them asks about that:
//!
//! | Where words end up | Who asks | Silent for what was said… |
//! |---|---|---|
//! | the captions on the picture (every file and the live), also when a scene starts or is switched to | here, [`SpeechGate::fill`] | before the recording, in a pause, before a pause that is over, before the live, muted, with no microphone in it, after it |
//! | the live's captions track (CEA-608) | here, [`SpeechGate::air`] | the same |
//! | the `.vtt`, a translation's `.vtt`, the Director (chapter titles, the summary) | the app, `captions::to_hear`: the sound is cut to the recording before the model hears it | before the recording, in a pause, muted, with no microphone in it, after it (what was said before a live is in the file) |
//!
//! Closed unless told otherwise: until the recording says it captures the microphone nothing goes out; a captions picture
//! says in its own file when its words were said ([`cast_core::picture::Words`]: read with its pixels, at once, so the
//! answer is always about the words it shows), its place starts clear and is filled only here, and one that says nothing
//! must show nothing. What already shows goes when the gate closes ([`SpeechGate::hush`]): every place the captions have
//! turns clear, whoever put them there, and the live's track forgets what it had not sent.
//!
//! **A mute of the recording's microphone, or the panic key**, is `audio.mute`: the recording's one switch
//! ([`MuteSwitch`]), which silences its sound and which this gate reads (they cannot differ, also while the recording is
//! still starting). The app's ear is closed at one place too, `captions::set_muted`, and what it hears is cut to what
//! this recording heard (`captions::recording_of`, from [`crate::Status::mic_muted_since_ns`]), whoever muted it.

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, Weak};

use cast_core::clock::{monotonic_ns, Pauses, Spoken};
use cast_core::picture::{Picture, Words};
use cast_core::tr;

use crate::recorder::MuteSwitch;
use crate::scene::{PicturePlace, WeakPlace};
use crate::stats::lock;

pub struct SpeechGate {
    pauses: Arc<Pauses>,
    /// When the recording started (CLOCK_MONOTONIC ns).
    origin: u64,
    /// The recording captures the microphone (not known to, until it says so).
    mic: AtomicBool,
    /// The recording is over.
    closed: AtomicBool,
    /// When the live on now began (CLOCK_MONOTONIC ns; 0: none is on).
    live_since: AtomicU64,
    /// What the recording has muted.
    mutes: MuteSwitch,
    /// Every place on the air that shows the captions. Held while words are let out and while they are taken off: neither
    /// happens in the middle of the other.
    places: Mutex<Vec<WeakPlace>>,
}

impl SpeechGate {
    /// The gate of a recording that started at `origin`: closed until [`SpeechGate::set_mic`], and while `mutes` has the
    /// microphone muted.
    pub fn new(pauses: Arc<Pauses>, origin: u64, mutes: MuteSwitch) -> SpeechGate {
        SpeechGate {
            pauses,
            origin,
            mic: AtomicBool::new(false),
            closed: AtomicBool::new(false),
            live_since: AtomicU64::new(0),
            mutes,
            places: Mutex::default(),
        }
    }

    /// Whether the recording captures the microphone.
    pub fn set_mic(&self, captured: bool) {
        self.mic.store(captured, Ordering::Release);
    }

    /// A live begins now (CLOCK_MONOTONIC ns), or the one on ended (None). Beginning, [`SpeechGate::hush`] after it.
    pub fn set_live_since(&self, now: Option<u64>) {
        self.live_since.store(now.unwrap_or(0), Ordering::Release);
    }

    /// The recording is over: nothing goes out any more.
    pub fn close(&self) {
        self.closed.store(true, Ordering::Release);
    }

    /// Since when (CLOCK_MONOTONIC ns) what is said may go out; why nothing may, now.
    pub fn since(&self) -> Result<u64, String> {
        if self.closed.load(Ordering::Acquire) {
            return Err(outside());
        }
        if !self.mic.load(Ordering::Acquire) {
            return Err(tr("This recording does not capture the microphone: what is said does not go out").into());
        }
        if self.mutes.mic_muted_since().is_some() {
            return Err(tr("The microphone is muted: what is said does not go out").into());
        }
        let running =
            self.pauses.running_since(self.origin).ok_or_else(|| tr("The recording is paused: what is said does not go out").to_string())?;
        Ok(running.max(self.live_since.load(Ordering::Acquire)).max(self.mutes.mic_back()))
    }

    /// Whether words said then may go out `now`.
    fn check(&self, spoken: Spoken, now: u64) -> Result<(), String> {
        let since = self.since()?;
        if spoken.from_ns < since || spoken.to_ns < spoken.from_ns || spoken.to_ns > now {
            return Err(outside());
        }
        Ok(())
    }

    /// Runs `f` (it puts the words said then on the air: in memory, no wait) if they may go out; why not.
    pub fn air<T>(&self, spoken: Spoken, f: impl FnOnce() -> T) -> Result<T, String> {
        self.air_at(spoken, monotonic_ns(), f)
    }

    fn air_at<T>(&self, spoken: Spoken, now: u64, f: impl FnOnce() -> T) -> Result<T, String> {
        let _held = lock(&self.places);
        self.check(spoken, now)?;
        Ok(f())
    }

    /// Fills a place of the captions with `picture`, read from their file: its words if they may go out, else nothing
    /// (clear, and why). The place is known from now on: a hush clears it.
    pub(crate) fn fill(&self, place: &PicturePlace, picture: Picture) -> Result<(), String> {
        self.fill_at(place, picture, monotonic_ns())
    }

    fn fill_at(&self, place: &PicturePlace, picture: Picture, now: u64) -> Result<(), String> {
        let mut places = lock(&self.places);
        places.retain(|w| Weak::strong_count(w) > 0);
        if !places.iter().any(|w| place.is(w)) {
            places.push(place.downgrade());
        }
        let may = match picture.words {
            Words::Captions(None) => Ok(()),
            Words::Captions(Some(spoken)) => self.check(spoken, now),
            Words::None => Err(outside()),
        };
        place.set(if may.is_ok() { picture } else { picture.cleared() });
        may
    }

    /// Takes what was said off the air, after the gate closed (a pause, a mute) or narrowed (a live beginning): every
    /// place of the captions turns clear, and `f` hushes the live's captions track. In memory only (a pause never waits on
    /// a disk or a driver).
    pub fn hush(&self, f: impl FnOnce()) {
        let places = lock(&self.places);
        for p in places.iter().filter_map(Weak::upgrade) {
            PicturePlace::of(p).clear();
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
    use crate::scene::{put_picture, Speech};

    const S: u64 = 1_000_000_000;

    fn said(from: u64, to: u64) -> Spoken {
        Spoken { from_ns: from * S, to_ns: to * S }
    }

    /// A captions picture whose words were said then.
    fn caption(spoken: Spoken) -> Picture {
        Picture { width: 1, height: 1, rgba: vec![255; 4], words: Words::Captions(Some(spoken)) }
    }

    /// What closes the gate, on a recording that started at 10 s, the words said from 20 to 24 s: what happens before the
    /// words are ready "on time" (25 s), and after that, before they are ready "late" (35 s).
    type Window = (&'static str, fn(&SpeechGate, &Pauses), fn(&SpeechGate, &Pauses));

    const WINDOWS: [Window; 8] = [
        ("in a pause", |_, p| assert!(p.pause(15 * S)), |_, p| assert!(p.resume(30 * S))),
        ("into a pause", |_, p| assert!(p.pause(22 * S)), |_, p| assert!(p.resume(30 * S))),
        ("before a pause", |_, p| assert!(p.pause(24 * S)), |_, p| assert!(p.resume(30 * S))),
        ("before the live", |g, _| g.set_live_since(Some(24 * S)), |_, _| ()),
        ("across the live's start", |g, _| g.set_live_since(Some(22 * S)), |_, _| ()),
        ("muted", |g, _| g.mutes.set_mic(true, || 15 * S), |g, _| g.mutes.set_mic(false, || 30 * S)),
        ("with no microphone in it", |g, _| g.set_mic(false), |_, _| ()),
        ("after the end", |g, _| g.close(), |_, _| ()),
    ];

    /// Every place words go out of the engine × everything that must silence them × on time or late: the live's track; a
    /// captions picture on a place already on the air (the app drew it again); on a new place (a scene starting, or
    /// switched to). And what is said on the air goes out at all of them.
    #[test]
    fn nothing_said_in_a_window_goes_out_anywhere() {
        let words = said(20, 24);
        let out = |g: &Arc<SpeechGate>, shown: &PicturePlace, now: u64| -> [bool; 3] {
            let new = PicturePlace::new();
            [
                g.air_at(words, now, || ()).is_ok(),
                g.fill_at(shown, caption(words), now).is_ok() && shown.shows_anything(),
                g.fill_at(&new, caption(words), now).is_ok() && new.shows_anything(),
            ]
        };
        for (name, close, reopen) in WINDOWS {
            let pauses = Arc::new(Pauses::default());
            let g = Arc::new(SpeechGate::new(pauses.clone(), 10 * S, MuteSwitch::default()));
            let shown = PicturePlace::new();
            assert_eq!(out(&g, &shown, 25 * S), [false; 3], "closed until it says it captures the microphone");
            g.set_mic(true);
            assert_eq!(out(&g, &shown, 25 * S), [true; 3], "said on the air");
            close(&g, &pauses);
            let mut told = 0;
            g.hush(|| told += 1);
            assert!(!shown.shows_anything() && told == 1, "{name}: what showed is gone");
            assert_eq!(out(&g, &shown, 25 * S), [false; 3], "{name}, on time");
            reopen(&g, &pauses);
            assert_eq!(out(&g, &shown, 35 * S), [false; 3], "{name}, late");
            assert!(!shown.shows_anything());
        }
        let g = SpeechGate::new(Arc::default(), 10 * S, MuteSwitch::default());
        g.set_mic(true);
        for (what, s, now) in [("before it started", said(8, 12), 25), ("not said yet", said(20, 30), 25), ("backwards", said(24, 20), 25)] {
            assert!(g.air_at(s, now * S, || ()).is_err(), "{what}");
        }
    }

    /// Every place of the captions goes clear at a hush, whoever put them there and whatever its file says; a picture that
    /// does not say it is the captions' never fills a place of theirs, and one that is shows nowhere until it is said where.
    #[test]
    fn the_captions_places_are_filled_only_through_the_gate() {
        let now = monotonic_ns();
        let spoken = Spoken { from_ns: now - S, to_ns: now - S / 2 };
        let plain = || Picture { words: Words::None, ..caption(spoken) };
        // until it is said where they may show: nowhere
        let p = PicturePlace::new();
        assert!(put_picture(&Speech::Nowhere, &p, caption(spoken)).is_ok() && !p.shows_anything());
        // a preview: the person's own window
        assert!(put_picture(&Speech::Here, &p, caption(spoken)).is_ok() && p.shows_anything());
        // a recording: through its gate (open here: then closed)
        let g = Arc::new(SpeechGate::new(Arc::default(), now - 2 * S, MuteSwitch::default()));
        let gated = Speech::Gated(g.clone());
        assert!(put_picture(&gated, &p, caption(spoken)).is_err() && !p.shows_anything(), "closed at first");
        g.set_mic(true);
        assert!(put_picture(&gated, &p, caption(spoken)).is_ok() && p.shows_anything());
        assert!(put_picture(&gated, &p, plain()).is_err() && !p.shows_anything(), "not the captions' any more: nothing shows");
        // a picture of anything else is not the captions': shown anywhere
        let other = PicturePlace::new();
        assert!(put_picture(&gated, &other, plain()).is_ok() && other.shows_anything());
        // two places (two formats, a scene switched to): all cleared, the other picture stays
        let q = PicturePlace::new();
        for place in [&p, &q] {
            put_picture(&gated, place, caption(spoken)).unwrap();
        }
        g.hush(|| ());
        assert!(!p.shows_anything() && !q.shows_anything() && other.shows_anything());
    }
}
