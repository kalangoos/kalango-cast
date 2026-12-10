//! Sound levels for the pages: Kalango Cast's own capture of the two sounds it records (the default output's monitor
//! and the default input; PipeWire, 48 kHz stereo, left and right), read only while a page that shows them is on
//! screen, only for the sounds the Studio takes, and only once the person allowed it (see [`Gate`]); and the meters the
//! design draws (the Audio page's tall strips, the Studio mixer's bars).

use std::cell::{Cell, RefCell};
use std::rc::Rc;
use std::time::Duration;

use cast_core::tr;
use gtk::glib;
use gtk::prelude::*;

use crate::ui::widgets::{hbox, label, vbox};

/// The meters' floor, dBFS.
pub(crate) const FLOOR_DB: f64 = -60.0;

/// The peak of float samples, dBFS (`FLOOR_DB` for silence).
pub fn peak_db(pcm: &[f32]) -> f64 {
    let peak = pcm.iter().fold(0f32, |m, v| m.max(v.abs()));
    if peak <= 0.0 {
        return FLOOR_DB;
    }
    (20.0 * f64::from(peak).log10()).clamp(FLOOR_DB, 6.0)
}

/// The meters' sink on Kalango Cast's own sound capture (the engine's PipeWire streams, in Rust): the left and right
/// peaks of every 0,1 s of each stream go to the page. No allocation per buffer; a full channel drops the reading,
/// never blocks.
struct MeterSink {
    /// (stream, left dBFS, right dBFS)
    tx: async_channel::Sender<(usize, f64, f64)>,
    /// Per stream: the left and right peaks so far.
    peak: [[f32; 2]; 2],
    frames: [usize; 2],
}

impl cast_capture::audio::AudioSink for MeterSink {
    fn samples(&mut self, index: usize, pcm: &[f32], frames: usize, _first_ns: i64) {
        let Some(i) = (index < 2).then_some(index) else { return };
        // interleaved left, right (cast_capture::audio::CHANNELS)
        for lr in pcm.as_chunks::<{ cast_capture::audio::CHANNELS }>().0 {
            self.peak[i][0] = self.peak[i][0].max(lr[0].abs());
            self.peak[i][1] = self.peak[i][1].max(lr[1].abs());
        }
        self.frames[i] += frames;
        if self.frames[i] >= 4800 {
            let _ = self.tx.try_send((i, peak_db(&[self.peak[i][0]]), peak_db(&[self.peak[i][1]])));
            self.peak[i] = [0.0; 2];
            self.frames[i] = 0;
        }
    }
}

/// The tall meter's height, px (the design's; the Audio page's fader has it too).
pub(crate) const METER_H: f64 = 220.0;

/// Where a level sits on the Audio strip's scale, px from the top of the meter: the design's labels (+6, 0, −12,
/// −24, −48) are 52 px apart, so the scale is drawn in pieces; the floor is the bottom.
pub(crate) fn meter_y(db: f64) -> f64 {
    const POINTS: [(f64, f64); 6] = [(6.0, 0.0), (0.0, 52.0), (-12.0, 104.0), (-24.0, 156.0), (-48.0, 208.0), (FLOOR_DB, METER_H)];
    let db = db.clamp(FLOOR_DB, 6.0);
    for w in POINTS.windows(2) {
        let ((d0, y0), (d1, y1)) = (w[0], w[1]);
        if db >= d1 {
            return y0 + (d0 - db) / (d0 - d1) * (y1 - y0);
        }
    }
    METER_H
}

/// Where a level sits on the Studio mixer's bars: the share of their length, the floor to +6 dB.
pub(crate) fn bar_x(db: f64) -> f64 {
    (db.clamp(FLOOR_DB, 6.0) - FLOOR_DB) / (6.0 - FLOOR_DB)
}

/// The two meters of the design.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum Look {
    /// The Audio page's strip: two 5 px bars, 220 px tall, 3 apart; teal up to 0 dB, gold above.
    Tall,
    /// The Studio mixer's channel: two 3 px bars across the row, 2 apart; teal up to −12 dB, gold to 0 dB, coral above.
    Bar,
}

impl Look {
    /// Where teal ends and where gold ends, dBFS.
    fn zones(self) -> (f64, f64) {
        match self {
            Look::Tall => (0.0, 6.0),
            Look::Bar => (-12.0, 0.0),
        }
    }
}

/// The length of each colour of one side for a level: (teal, gold, coral), px; `pos` places a level along the bar.
pub(crate) fn parts(look: Look, db: f64, pos: impl Fn(f64) -> f64) -> (f64, f64, f64) {
    if db <= FLOOR_DB {
        return (0.0, 0.0, 0.0);
    }
    let (t1, t2) = look.zones();
    let teal = pos(db.min(t1)) - pos(FLOOR_DB);
    let gold = (pos(db.min(t2)) - pos(t1)).max(0.0);
    let coral = (pos(db) - pos(t2)).max(0.0);
    (teal, gold, coral)
}

/// A channel's level meter as the design draws it: the left and right bars and a line at the peak of the last 1,5 s.
pub(crate) struct Meter {
    pub(crate) root: gtk::Overlay,
    look: Look,
    /// Per side: teal, gold, coral.
    bars: [[gtk::Box; 3]; 2],
    peak: gtk::Box,
    /// (the peak held, until when, monotonic ns)
    hold: Cell<(f64, u64)>,
}

impl Meter {
    pub(crate) fn new(look: Look) -> Rc<Self> {
        let tall = look == Look::Tall;
        let pair = if tall { hbox(3) } else { vbox(2) };
        let mk = || {
            let bar = if tall { vbox(0) } else { hbox(0) };
            bar.add_css_class("mix-bar");
            let parts = [vbox(0), vbox(0), vbox(0)];
            for (p, c) in parts.iter().zip(["mix-teal", "mix-gold", "mix-coral"]) {
                p.add_css_class(c);
            }
            if tall {
                // from the top: the empty part, coral, gold, teal
                bar.set_size_request(5, METER_H as i32);
                let gap = vbox(0);
                gap.set_vexpand(true);
                bar.append(&gap);
                for p in parts.iter().rev() {
                    bar.append(p);
                }
            } else {
                bar.set_size_request(-1, 3);
                bar.set_hexpand(true);
                for p in &parts {
                    bar.append(p);
                }
            }
            pair.append(&bar);
            parts
        };
        let bars = [mk(), mk()];
        pair.set_vexpand(false);
        let root = gtk::Overlay::builder().child(&pair).valign(gtk::Align::Start).vexpand(false).build();
        let peak = vbox(0);
        if tall {
            root.set_halign(gtk::Align::Start);
            peak.add_css_class("mix-peak");
            peak.set_valign(gtk::Align::Start);
        } else {
            root.set_hexpand(true);
            peak.add_css_class("mix-peak-v");
            peak.set_halign(gtk::Align::Start);
        }
        peak.set_can_target(false);
        root.add_overlay(&peak);
        let m = Rc::new(Meter { root, look, bars, peak, hold: Cell::new((FLOOR_DB, 0)) });
        m.set(FLOOR_DB, FLOOR_DB);
        m
    }

    /// Silence, the peak held before forgotten (no more readings come: a sound turned off, a capture stopped).
    pub(crate) fn clear(&self) {
        self.hold.set((FLOOR_DB, 0));
        self.set(FLOOR_DB, FLOOR_DB);
    }

    /// Shows a reading (dBFS, left and right).
    pub(crate) fn set(&self, left: f64, right: f64) {
        let tall = self.look == Look::Tall;
        // the bars' length: fixed when tall, the meter's width across the row (known once it is laid out)
        let len = if tall { METER_H } else { f64::from(self.root.width()) };
        let pos = |db: f64| if tall { METER_H - meter_y(db) } else { bar_x(db) * len };
        for (sides, db) in self.bars.iter().zip([left, right]) {
            let (teal, gold, coral) = parts(self.look, db, pos);
            for (p, l) in sides.iter().zip([teal, gold, coral]) {
                let l = l.round() as i32;
                if tall {
                    p.set_size_request(5, l);
                } else {
                    p.set_size_request(l, 3);
                }
            }
        }
        let now = cast_core::clock::monotonic_ns();
        let loudest = left.max(right);
        let (held, until) = self.hold.get();
        let held = if loudest >= held || now > until {
            self.hold.set((loudest, now + 1_500_000_000));
            loudest
        } else {
            held
        };
        self.peak.set_visible(held > FLOOR_DB);
        if tall {
            self.peak.set_margin_top((meter_y(held).round() as i32).clamp(0, METER_H as i32 - 2));
        } else {
            self.peak.set_margin_start((pos(held).round() as i32).clamp(0, (len as i32 - 2).max(0)));
        }
    }
}

/// A level as the pages write it: "−9 dB", "−∞ dB".
pub(crate) fn db_text(db: f64) -> String {
    if db <= FLOOR_DB {
        "−∞ dB".to_string()
    } else {
        format!("{} dB", db.round() as i64).replace('-', "−")
    }
}

/// What lets the meters read the sounds: the window's word (the model's [`crate::model::Model::levels_allowed`]: a
/// grant, the person's yes to "Show levels", or a recording they allowed; never a preview, which has no sound), and where
/// the meters' asks go (the window's messages). A meter never opens a sound it does not allow.
#[derive(Default)]
struct Gate {
    /// The sounds the meters may read now: the microphone, the computer's.
    allowed: Cell<(bool, bool)>,
    /// The window's messages.
    tx: RefCell<Option<async_channel::Sender<crate::model::Msg>>>,
    /// Each page's meters, told when that changes (or the service is back).
    pages: RefCell<Vec<PageMeters>>,
}

/// A page's meters: told whether they may read the sounds now.
type PageMeters = Rc<dyn Fn(bool)>;

thread_local! {
    static GATE: Gate = Gate::default();
}

/// Where the meters' asks go: the window's messages.
pub(crate) fn connect(tx: async_channel::Sender<crate::model::Msg>) {
    GATE.with(|g| *g.tx.borrow_mut() = Some(tx));
}

/// The sounds the meters may read now (the window says it after every change).
pub(crate) fn set_allowed(now: (bool, bool)) {
    let changed = GATE.with(|g| g.allowed.replace(now) != now);
    if changed {
        for page in GATE.with(|g| g.pages.borrow().clone()) {
            page(false);
        }
    }
}

/// The service is there (again): the meters on screen look again for what lets them read the sounds.
pub(crate) fn recheck() {
    for page in GATE.with(|g| g.pages.borrow().clone()) {
        page(true);
    }
}

fn allowed() -> (bool, bool) {
    GATE.with(|g| g.allowed.get())
}

fn tell(msg: crate::model::Msg) {
    if let Some(tx) = GATE.with(|g| g.tx.borrow().clone()) {
        let _ = tx.try_send(msg);
    }
}

/// Reads the levels of the sounds the Studio takes (its switches `mic` and `desktop`) while `page` is on screen, into
/// their meters and dB labels, once the person allowed it: until then the meters stay still and `place` shows "Show
/// levels", which asks the person (the same dialog as a recording's). A grant lets them start by themselves (it is
/// looked for when the page shows). A sound switched off shows "off" and is not opened; the capture stops when the page
/// leaves the screen (and what was allowed "only now" with it).
pub(crate) fn watch(
    page: &gtk::Widget,
    mic: &gtk::Switch,
    desktop: &gtk::Switch,
    mic_out: (Rc<Meter>, gtk::Label),
    desk_out: (Rc<Meter>, gtk::Label),
    place: &gtk::Box,
) {
    let capture: Rc<RefCell<Option<cast_capture::audio::AudioCapture>>> = Rc::new(RefCell::new(None));
    // the sounds the capture reads now (none: it does not run)
    let reading: Rc<Cell<Option<(bool, bool)>>> = Rc::default();
    let stop_all = {
        let (capture, reading) = (capture.clone(), reading.clone());
        move || {
            reading.set(None);
            if let Some(c) = capture.borrow_mut().take() {
                c.stop();
            }
        }
    };
    // "Show levels": the meters read nothing until the person allows it
    let ask_row = hbox(8);
    ask_row.set_widget_name("levels-ask");
    ask_row.set_visible(false);
    let why = label(tr("The meters read the sound only with your permission."), &["t11", "muted"]);
    why.set_wrap(true);
    why.set_xalign(0.0);
    why.set_hexpand(true);
    let show = gtk::Button::builder().label(tr("Show levels")).css_classes(["mix-btn"]).valign(gtk::Align::Center).build();
    show.set_widget_name("levels-show");
    ask_row.append(&why);
    ask_row.append(&show);
    place.append(&ask_row);
    {
        let (mic, desktop) = (mic.clone(), desktop.clone());
        show.connect_clicked(move |_| tell(crate::model::Msg::LevelsClicked { mic: mic.is_active(), sound: desktop.is_active() }));
    }
    let start: Rc<dyn Fn(bool)> = {
        let (capture, stop_all, reading) = (capture.clone(), stop_all.clone(), reading.clone());
        let (mic, desktop, page, ask_row) = (mic.clone(), desktop.clone(), page.clone(), ask_row.clone());
        Rc::new(move |look: bool| {
            if !page.is_mapped() {
                return;
            }
            let wanted = (mic.is_active(), desktop.is_active());
            let (m, d) = allowed();
            let may = (m || !wanted.0) && (d || !wanted.1);
            // (a grant is looked for when the page shows, the service comes back, or other sounds are wanted)
            if look && !may {
                tell(crate::model::Msg::LevelsWanted { mic: wanted.0, sound: wanted.1 });
            }
            ask_row.set_visible(!may);
            if may && reading.get() == Some(wanted) {
                return;
            }
            stop_all();
            use cast_capture::audio::AudioTarget;
            let mut targets = Vec::new();
            let mut outs = Vec::new();
            for (on, target, (meter, db)) in
                [(wanted.0, AudioTarget::Mic { source: None }, mic_out.clone()), (wanted.1, AudioTarget::Desktop { sink: None }, desk_out.clone())]
            {
                // (no reading may come after this one: nothing of the last sound is left, its peak neither)
                meter.clear();
                // still until the person allows it ("—"), "off" when the Studio does not take this sound
                db.set_label(if !on {
                    tr("off")
                } else if may {
                    "…"
                } else {
                    "—"
                });
                if on {
                    targets.push(target);
                    outs.push((meter, db));
                }
            }
            if targets.is_empty() || !may {
                return;
            }
            let (tx, rx) = async_channel::bounded::<(usize, f64, f64)>(16);
            match cast_capture::audio::AudioCapture::start(targets, Box::new(MeterSink { tx, peak: [[0.0; 2]; 2], frames: [0; 2] })) {
                Ok(c) => {
                    *capture.borrow_mut() = Some(c);
                    reading.set(Some(wanted));
                }
                Err(_) => {
                    for (_, db) in &outs {
                        db.set_label(tr("no meter"));
                    }
                    return;
                }
            }
            // ends when the capture stops (its sink, and so the sender, goes)
            glib::spawn_future_local(async move {
                while let Ok((i, l, r)) = rx.recv().await {
                    let Some((meter, db)) = outs.get(i) else { continue };
                    meter.set(l, r);
                    db.set_label(&db_text(l.max(r)));
                }
            });
        })
    };
    GATE.with(|g| g.pages.borrow_mut().push(start.clone()));
    {
        let start = start.clone();
        page.connect_map(move |_| start(true));
    }
    {
        let stop_all = stop_all.clone();
        page.connect_unmap(move |_| {
            stop_all();
            tell(crate::model::Msg::LevelsHidden);
        });
    }
    for sw in [mic, desktop] {
        let (start, page) = (start.clone(), page.clone());
        sw.connect_active_notify(move |_| {
            if page.is_mapped() {
                // a short pause so the old meter has gone before the new one opens the device
                let start = start.clone();
                glib::timeout_add_local_once(Duration::from_millis(50), move || start(true));
            }
        });
    }
}

/// The meters' rules.
pub const CSS: &str = r#"
.mix-bar { background: @k_control; }
.mix-teal { background: @k_teal; }
.mix-gold { background: @k_gold; }
.mix-coral { background: @k_coral; }
.mix-peak { min-height: 2px; background: @k_text; }
.mix-peak-v { min-width: 2px; background: @k_text; }
"#;

#[cfg(test)]
mod tests {
    use super::*;

    /// [`a_sound_turned_off_leaves_no_peak_now`] on every run of the tests, on a private display.
    #[test]
    fn a_sound_turned_off_leaves_no_peak() {
        crate::on_private_display("levels::tests::a_sound_turned_off_leaves_no_peak_now");
    }

    /// The peak line holds a loud reading; once the sound is off (no reading comes any more) it is gone at once.
    #[test]
    #[ignore = "needs a display (headless: xvfb-run -a)"]
    fn a_sound_turned_off_leaves_no_peak_now() {
        crate::on_gtk(|| {
            let m = Meter::new(Look::Bar);
            m.set(-8.0, -12.0);
            assert!(m.peak.is_visible(), "a loud reading's peak");
            m.set(FLOOR_DB, FLOOR_DB);
            assert!(m.peak.is_visible(), "held for a moment while readings come");
            m.clear();
            assert!(!m.peak.is_visible(), "off: no peak left");
        });
    }

    #[test]
    fn peaks_are_in_dbfs() {
        assert_eq!(peak_db(&[0.0, 0.0]), FLOOR_DB);
        assert!(peak_db(&[0.0, 1.0]).abs() < 1e-9);
        assert!((peak_db(&[0.5, -0.25]) + 6.02).abs() < 0.05);
        assert!((peak_db(&[-0.5]) + 6.02).abs() < 0.05, "a negative peak counts the same");
        assert_eq!(peak_db(&[1e-9]), FLOOR_DB);
    }

    #[test]
    fn the_meter_sends_a_reading_every_tenth_of_a_second() {
        use cast_capture::audio::AudioSink;
        let (tx, rx) = async_channel::bounded(16);
        let mut m = MeterSink { tx, peak: [[0.0; 2]; 2], frames: [0; 2] };
        // left at half, right at a quarter (interleaved)
        let loud: Vec<f32> = (0..960 * 2).map(|i| if i % 2 == 0 { 0.5 } else { -0.25 }).collect();
        for _ in 0..4 {
            m.samples(1, &loud, 960, 0);
        }
        assert!(rx.try_recv().is_err(), "under 4800 frames: nothing yet");
        m.samples(1, &loud, 960, 0);
        let (i, left, right) = rx.try_recv().unwrap();
        assert_eq!(i, 1);
        assert!((left + 6.02).abs() < 0.05, "left {left}");
        assert!((right + 12.04).abs() < 0.05, "right {right}: each side its own peak");
        m.samples(5, &loud, 960, 0);
        assert!(rx.try_recv().is_err(), "an unknown stream is ignored");
    }

    #[test]
    fn the_scale_follows_the_strip_labels() {
        // the labels +6, 0, −12, −24, −48 are 52 px apart; the floor is the bottom
        for (db, y) in [(6.0, 0.0), (0.0, 52.0), (-12.0, 104.0), (-24.0, 156.0), (-48.0, 208.0), (FLOOR_DB, METER_H)] {
            assert!((meter_y(db) - y).abs() < 1e-9, "{db} dB at {}", meter_y(db));
        }
        assert!((meter_y(-6.0) - 78.0).abs() < 1e-9, "linear between two labels");
        assert_eq!(meter_y(20.0), 0.0, "above the top stays at the top");
        assert_eq!(meter_y(-200.0), METER_H, "below the floor stays at the bottom");
    }

    #[test]
    fn the_colours_split_where_the_design_does() {
        let bar = |db: f64| bar_x(db) * 660.0;
        // the Studio's bar: −20 dB is all teal; −6 dB is teal to −12 then gold; +3 dB reaches coral
        let (t, g, c) = parts(Look::Bar, -20.0, bar);
        assert!((t - bar(-20.0)).abs() < 1e-9 && g == 0.0 && c == 0.0);
        let (t, g, c) = parts(Look::Bar, -6.0, bar);
        assert!((t - bar(-12.0)).abs() < 1e-9 && (g - (bar(-6.0) - bar(-12.0))).abs() < 1e-9 && c == 0.0);
        let (t, g, c) = parts(Look::Bar, 3.0, bar);
        assert!((t + g + c - bar(3.0)).abs() < 1e-9 && c > 0.0, "the three add up to the level");
        // the Audio strip: teal up to 0 dB, gold above, never coral
        let tall = |db: f64| METER_H - meter_y(db);
        let (t, g, c) = parts(Look::Tall, 3.0, tall);
        assert!((t - tall(0.0)).abs() < 1e-9 && g > 0.0 && c == 0.0);
        assert_eq!(parts(Look::Bar, FLOOR_DB, bar), (0.0, 0.0, 0.0), "silence draws nothing");
        assert_eq!(db_text(-9.4), "−9 dB");
        assert_eq!(db_text(FLOOR_DB), "−∞ dB");
    }
}
