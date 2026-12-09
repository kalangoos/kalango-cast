//! The panic key (Ctrl+Shift+P): the profile's safe scene on the air at once and the microphone and the computer's sound
//! muted. What it does depends on when it is pressed:
//!
//! - nothing records: the next recording starts on the safe scene, with both sounds off;
//! - a recording is starting (or waits for the person's permission): it is held. The mute goes with the start and to the
//!   service meanwhile (which mutes a recording still starting from its first sample), and the scene and the mute are
//!   asked as soon as it runs;
//! - a recording runs, this window's or another program's: both are asked of it now.
//!
//! What it says is what the service answered: never "muted" or "on the air" before it is. It is a key of the window, never
//! an action: a GTK action of the window or the application is on the session bus, where any program could call it.

use std::cell::{Cell, RefCell};
use std::rc::Rc;
use std::time::{Duration, Instant};

use cast_core::{tr, trf};
use gtk::prelude::*;
use gtk::{gdk, glib};

thread_local! {
    /// What the key does (the app sets it).
    static PRESSED: RefCell<Option<Rc<dyn Fn()>>> = const { RefCell::new(None) };
}

/// `f` runs when the key is pressed in any of the app's windows that [`listen`].
pub fn on_press(f: impl Fn() + 'static) {
    PRESSED.with(|p| *p.borrow_mut() = Some(Rc::new(f)));
}

/// Exactly Ctrl+Shift+`key` (whatever the locks say).
pub fn is_combo(key: gdk::Key, wanted: gdk::Key, state: gdk::ModifierType) -> bool {
    use gdk::ModifierType as M;
    let held = state & (M::SHIFT_MASK | M::CONTROL_MASK | M::ALT_MASK | M::SUPER_MASK | M::HYPER_MASK | M::META_MASK);
    key.to_lower() == wanted && held == M::SHIFT_MASK | M::CONTROL_MASK
}

/// A key held down repeats: whether this press, at `now`, comes at least `apart` after the one that last counted.
pub fn counts(last: &Cell<Option<Instant>>, now: Instant, apart: Duration) -> bool {
    let counts = last.get().is_none_or(|t| now.saturating_duration_since(t) >= apart);
    if counts {
        last.set(Some(now));
    }
    counts
}

/// The key works in `window` (the app's, and its dialogs: the permission asked over a recording must not be in its way).
pub fn listen(window: &impl IsA<gtk::Widget>) {
    let keys = gtk::EventControllerKey::builder().propagation_phase(gtk::PropagationPhase::Capture).build();
    let last = Cell::new(None);
    keys.connect_key_pressed(move |_, k, _, state| {
        if !is_combo(k, gdk::Key::p, state) {
            return glib::Propagation::Proceed;
        }
        if counts(&last, Instant::now(), Duration::from_millis(300)) {
            let f = PRESSED.with(|p| p.borrow().clone());
            if let Some(f) = f {
                f();
            }
        }
        glib::Propagation::Stop
    });
    window.add_controller(keys);
}

/// What records when the key is pressed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Stage {
    Nothing,
    /// This window's start is under way, or waits for the person's permission.
    Starting,
    /// A recording the service says runs, not (or not yet) known to be this window's: it has no scenes of this window's.
    Other,
    /// This window's recording.
    Own,
}

impl Stage {
    pub fn records(self) -> bool {
        matches!(self, Stage::Other | Stage::Own)
    }
}

/// The safe scene of a recording that runs: (its place in the collection, its place in the recording), or why it cannot go
/// on the air. `scenes_on`: it is a recording of scenes; `safe`: the profile's safe scene, by name; `names`: the
/// collection's scenes; `scene_index`: each one's place in the recording, or why it was left out.
pub fn scene_for(scenes_on: bool, safe: Option<&str>, names: &[String], scene_index: &[Result<usize, String>]) -> Result<(usize, usize), String> {
    let Some(name) = safe else { return Err(tr("no safe scene is chosen (Settings)").to_string()) };
    let Some(i) = names.iter().position(|n| n == name) else {
        return Err(trf("the safe scene “{name}” is not in this profile any more", &[("name", name.to_string())]));
    };
    if !scenes_on {
        return Err(tr("this recording has no scenes to switch").to_string());
    }
    match scene_index.get(i) {
        Some(Ok(idx)) => Ok((i, *idx)),
        _ => Err(trf("“{name}” was left out of this recording", &[("name", name.to_string())])),
    }
}

/// How one of the two things the key asks goes.
#[derive(Clone, Debug, PartialEq)]
enum Step {
    Asked,
    Done,
    /// It did not happen: why.
    Not(String),
}

#[derive(Clone, Debug, PartialEq)]
enum Press {
    /// Pressed while a recording was starting: until it runs, or does not. `sound`: the mute of the one starting.
    Held { sound: Step },
    /// Asked of the recording that runs (known as this window's, or not): the safe scene (its name) and the mute.
    Asked { own: bool, scene_name: String, scene: Step, sound: Step },
}

/// What is to be done now with a press that was held.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Next {
    /// The recording runs: the scene and the mute are asked of it.
    Ask,
    /// It did not start: the next one is made safe.
    Prepare,
    /// Still starting, and the mute was not taken: it is asked again in a moment.
    MuteAgain,
}

/// The last press of the key and what came of it.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct PanicKey {
    press: Option<Press>,
}

impl PanicKey {
    /// Pressed while a recording is starting; `sent`: the mute went out to the service.
    pub fn hold(&mut self, sent: Result<(), String>) {
        self.press = Some(Press::Held { sound: sent.map_or_else(Step::Not, |()| Step::Asked) });
    }

    /// Asked of a recording that runs, this window's `own` or not known as such: the safe scene (its name), or why not, and
    /// the mute, sent or why not.
    pub fn ask(&mut self, own: bool, scene: Result<String, String>, mute: Result<(), String>) {
        let (scene_name, scene) = match scene {
            Ok(name) => (name, Step::Asked),
            Err(why) => (String::new(), Step::Not(why)),
        };
        self.press = Some(Press::Asked { own, scene_name, scene, sound: mute.map_or_else(Step::Not, |()| Step::Asked) });
    }

    /// Held until a recording that is starting runs.
    pub fn is_held(&self) -> bool {
        matches!(self.press, Some(Press::Held { .. }))
    }

    /// The service's answer to a switch of scene.
    pub fn scene_answered(&mut self, r: &Result<(), String>) {
        if let Some(Press::Asked { scene: scene @ Step::Asked, .. }) = &mut self.press {
            *scene = r.clone().map_or_else(Step::Not, |()| Step::Done);
        }
    }

    /// The service's answer to a mute: what is muted now (the computer's sound, the microphone), or why not. An answer to
    /// something else (one sound alone, from the Mixer) settles nothing.
    pub fn sound_answered(&mut self, r: &Result<(bool, bool), String>) {
        let Some(Press::Held { sound } | Press::Asked { sound, .. }) = &mut self.press else { return };
        match r {
            Ok((true, true)) => *sound = Step::Done,
            Ok(_) => {}
            Err(why) if *sound == Step::Asked => *sound = Step::Not(why.clone()),
            Err(_) => {}
        }
    }

    /// The mute is being asked again for the recording that is starting.
    pub fn mute_asked_again(&mut self) {
        if let Some(Press::Held { sound }) = &mut self.press {
            *sound = Step::Asked;
        }
    }

    /// What to do now that `stage` is what records; a press whose recording is over is forgotten.
    pub fn next(&mut self, stage: Stage) -> Option<Next> {
        match (&self.press, stage) {
            (Some(Press::Held { .. }), Stage::Own | Stage::Other) => Some(Next::Ask),
            // the service said a recording ran before it answered this window that it was its own: its scene is asked now
            (Some(Press::Asked { own: false, .. }), Stage::Own) => Some(Next::Ask),
            (Some(Press::Held { .. }), Stage::Nothing) => {
                self.press = None;
                Some(Next::Prepare)
            }
            (Some(Press::Held { sound: Step::Not(_) }), Stage::Starting) => Some(Next::MuteAgain),
            (Some(Press::Asked { .. }), Stage::Nothing) => {
                self.press = None;
                None
            }
            _ => None,
        }
    }

    /// The person asked for silence and the service has not said it is there: nothing said now is captioned either.
    pub fn waits_for_silence(&self) -> bool {
        matches!(self.press, Some(Press::Held { .. } | Press::Asked { sound: Step::Asked, .. }))
    }

    /// What the banner says of it.
    pub fn text(&self) -> Option<String> {
        let sound_text = |s: &Step| match s {
            Step::Asked => tr("muting the microphone and the computer sound…").to_string(),
            Step::Done => tr("the microphone and the computer sound are muted (Mute in the Mixer brings each back)").to_string(),
            Step::Not(why) => trf("THE SOUND IS NOT MUTED: {why}", &[("why", why.clone())]),
        };
        Some(match self.press.as_ref()? {
            Press::Held { sound } => {
                let held = tr("Panic: a recording is starting; the safe scene goes on the air as soon as it runs").to_string();
                let sound = match sound {
                    Step::Done => tr("it starts muted").to_string(),
                    // (refused only until the service gets to the start: asked again, and again when it runs)
                    Step::Asked | Step::Not(_) => tr("muting the microphone and the computer sound…").to_string(),
                };
                format!("{held} · {sound}")
            }
            Press::Asked { scene_name, scene, sound, .. } => {
                let name = || [("name", scene_name.clone())];
                let scene = match scene {
                    Step::Asked => trf("Panic: putting “{name}” on the air…", &name()),
                    Step::Done => trf("Panic: “{name}” is on the air", &name()),
                    Step::Not(why) => trf("Panic: the scene stays ({why})", &[("why", why.clone())]),
                };
                format!("{scene} · {}", sound_text(sound))
            }
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const MUTED: &str = "the microphone and the computer sound are muted (Mute in the Mixer brings each back)";

    fn says(p: &PanicKey, what: &str) -> bool {
        p.text().is_some_and(|t| t.contains(tr(what)))
    }

    /// The safe scene goes on the air by its place in the recording: never one left out of it, never one of another name
    /// (renamed away, it is not guessed), and not in a recording of no scenes.
    #[test]
    fn the_safe_scene_is_the_one_of_that_name_in_the_recording() {
        let names: Vec<String> = ["Tela", "Câmera", "Intervalo"].map(String::from).to_vec();
        let index = vec![Ok(0), Err("gone".to_string()), Ok(1)];
        assert_eq!(scene_for(true, Some("Intervalo"), &names, &index), Ok((2, 1)), "the left-out one shifts the rest");
        assert_eq!(scene_for(true, Some("Tela"), &names, &index), Ok((0, 0)));
        assert!(scene_for(true, Some("Câmera"), &names, &index).unwrap_err().contains("Câmera"));
        assert!(scene_for(true, Some("Outra"), &names, &index).unwrap_err().contains("Outra"));
        assert!(scene_for(true, None, &names, &index).is_err());
        assert!(scene_for(false, Some("Tela"), &names, &[]).is_err());
        assert!(scene_for(true, Some("Intervalo"), &names, &index[..1]).is_err(), "a place the recording does not know");
    }

    /// "Muted" and "on the air" are said only once the service said so; what did not happen is said as plainly.
    #[test]
    fn it_says_muted_only_when_it_is() {
        let mut p = PanicKey::default();
        assert_eq!((p.text(), p.waits_for_silence()), (None, false));
        p.ask(true, Ok("Intervalo".into()), Ok(()));
        assert!(!says(&p, MUTED) && p.waits_for_silence(), "{:?}", p.text());
        assert!(!p.text().unwrap().contains(&trf("Panic: “{name}” is on the air", &[("name", "Intervalo".into())])));
        // the Mixer's own answer (one sound) is not it
        p.sound_answered(&Ok((true, false)));
        assert!(!says(&p, MUTED) && p.waits_for_silence());
        p.sound_answered(&Ok((true, true)));
        assert!(says(&p, MUTED) && !p.waits_for_silence());
        p.scene_answered(&Ok(()));
        assert!(p.text().unwrap().contains(&trf("Panic: “{name}” is on the air", &[("name", "Intervalo".into())])));
        // a later refusal (another switch, another mute) does not undo what was done
        p.scene_answered(&Err("x".into()));
        p.sound_answered(&Err("x".into()));
        assert!(says(&p, MUTED) && !p.text().unwrap().contains("(x)"));
        // refused, and not even sent
        p.ask(true, Err("no scene".into()), Ok(()));
        p.sound_answered(&Err("old service".into()));
        let t = p.text().unwrap();
        assert!(!t.contains(tr(MUTED)) && t.contains("old service") && t.contains("no scene"), "{t}");
        assert!(!p.waits_for_silence(), "nobody is muting it: the captions are not held back for ever");
        p.ask(true, Ok("Intervalo".into()), Err("not connected".into()));
        assert!(!says(&p, MUTED) && p.text().unwrap().contains("not connected"));
        // muted after all (the key pressed again, the Mixer): said
        p.sound_answered(&Ok((true, true)));
        assert!(says(&p, MUTED));
        // the recording is over: nothing more to say
        assert_eq!(p.next(Stage::Own), None);
        assert_eq!(p.next(Stage::Nothing), None);
        assert_eq!(p.text(), None);
    }

    /// Pressed while a recording starts: held until it runs (then asked of it) or does not (then the next one is made
    /// safe); the mute refused meanwhile (the service is not at the start yet) is asked again, and never said as done.
    #[test]
    fn pressed_while_starting_it_is_held_until_the_recording_runs() {
        let mut p = PanicKey::default();
        p.hold(Ok(()));
        assert!(p.is_held() && p.waits_for_silence() && !says(&p, MUTED) && !says(&p, "it starts muted"));
        assert_eq!(p.next(Stage::Starting), None, "asked: its answer comes");
        p.sound_answered(&Err(tr("No recording is running").into()));
        assert_eq!(p.next(Stage::Starting), Some(Next::MuteAgain));
        assert!(!says(&p, MUTED) && p.waits_for_silence());
        p.mute_asked_again();
        assert_eq!(p.next(Stage::Starting), None);
        p.sound_answered(&Ok((true, true)));
        assert!(says(&p, "it starts muted"));
        assert!(p.waits_for_silence(), "until the recording itself says so");
        assert_eq!(p.next(Stage::Starting), None);
        // it runs: the scene and the mute asked of it, whatever was said before
        assert_eq!(p.next(Stage::Own), Some(Next::Ask));
        assert!(p.is_held(), "until they are");
        p.ask(true, Ok("Intervalo".into()), Ok(()));
        assert_eq!(p.next(Stage::Own), None);
        // the service's word that something records comes before its answer that it is this window's: muted at once, and
        // the scene asked as soon as it is known to be its own (once)
        p.hold(Ok(()));
        assert_eq!(p.next(Stage::Other), Some(Next::Ask));
        p.ask(false, Err("no scenes".into()), Ok(()));
        assert_eq!(p.next(Stage::Other), None);
        assert_eq!(p.next(Stage::Own), Some(Next::Ask));
        p.ask(true, Ok("Intervalo".into()), Ok(()));
        assert_eq!(p.next(Stage::Own), None);
        // it never ran (denied, failed, cancelled)
        let mut p = PanicKey::default();
        p.hold(Err("not connected".into()));
        assert_eq!(p.next(Stage::Starting), Some(Next::MuteAgain));
        assert_eq!(p.next(Stage::Nothing), Some(Next::Prepare));
        assert_eq!((p.next(Stage::Nothing), p.text(), p.waits_for_silence()), (None, None, false));
    }

    /// Only Ctrl+Shift+P, whatever the locks; held down, it does not go off at every repeat.
    #[test]
    fn the_key_is_exactly_its_own() {
        use gdk::{Key, ModifierType as M};
        let cs = M::CONTROL_MASK | M::SHIFT_MASK;
        assert!(is_combo(Key::P, Key::p, cs) && is_combo(Key::p, Key::p, cs | M::LOCK_MASK));
        assert!(!is_combo(Key::P, Key::p, cs | M::ALT_MASK) && !is_combo(Key::P, Key::p, M::SHIFT_MASK) && !is_combo(Key::O, Key::p, cs));
        let (last, t0) = (Cell::new(None), Instant::now());
        let ms = Duration::from_millis;
        let pressed: Vec<bool> = [0, 30, 60, 290, 310, 340].map(|t| counts(&last, t0 + ms(t), ms(300))).to_vec();
        assert_eq!(pressed, [true, false, false, false, true, false]);
    }
}
